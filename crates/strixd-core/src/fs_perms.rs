//! Explicit fail-closed modes for state/config paths (issue #264).
//!
//! Directory and file creation must not inherit ambient `umask`
//! permissiveness. The constants here mirror the managed-path rows in
//! `strixd-sysfs::PERMISSION_TABLE` (system service) and the
//! user-mode privacy contract: directories `0750`, config file
//! `0640`, database and sidecars `0600`.

use std::io;
use std::path::{Path, PathBuf};

/// Config/state/models directory mode (matches `PERMISSION_TABLE`
/// `config_dir`, `state_dir`, `models_dir`).
pub const STATE_DIR_MODE: u32 = 0o750;
/// Config file mode (matches `PERMISSION_TABLE` `config_file`).
pub const CONFIG_FILE_MODE: u32 = 0o640;
/// Lock sidecar mode.
pub const LOCK_FILE_MODE: u32 = 0o600;
/// Database (`strixd.db`, `-wal`, `-shm`) mode.
pub const STORE_DB_MODE: u32 = 0o600;

#[cfg(unix)]
const O_NOFOLLOW: i32 = 0o400_000;

#[cfg(unix)]
fn apply_exact_dir_mode(path: &Path, mode: u32) -> io::Result<()> {
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    // Open the just-created directory without following a symlink
    // swapped in at the path, then `fchmod` the opened fd: the
    // process umask cannot mask the explicit mode.
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(O_NOFOLLOW)
        .open(path)?;
    if !file.metadata()?.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::NotADirectory,
            format!("{} is not a directory", path.display()),
        ));
    }
    file.set_permissions(std::fs::Permissions::from_mode(mode))
}

#[cfg(not(unix))]
fn apply_exact_dir_mode(_path: &Path, _mode: u32) -> io::Result<()> {
    Ok(())
}

fn create_one_dir(path: &Path, mode: u32) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new().mode(mode).create(path)?;
    }
    #[cfg(not(unix))]
    {
        let _ = mode;
        std::fs::create_dir(path)?;
    }
    if let Err(error) = apply_exact_dir_mode(path, mode) {
        let _ = std::fs::remove_dir(path);
        return Err(error);
    }
    Ok(())
}

/// Creates one missing directory with `mode` independent of the
/// ambient umask. Fails with `AlreadyExists` when `path` already
/// exists (the caller decides whether an existing entry is valid).
///
/// # Errors
///
/// Returns the filesystem error from create or chmod.
pub fn create_dir_with_mode(path: &Path, mode: u32) -> io::Result<()> {
    create_one_dir(path, mode)
}

/// Creates `path` and any missing parents with `mode` independent of
/// the ambient umask. Existing directories are left untouched; any
/// existing non-directory component is an error.
///
/// # Errors
///
/// Returns the first filesystem error creating or chmodding a missing
/// component, or `AlreadyExists` when an existing path component is
/// not a directory.
pub fn create_dir_all_with_mode(path: &Path, mode: u32) -> io::Result<()> {
    if path.as_os_str().is_empty() {
        return Ok(());
    }
    let mut missing: Vec<PathBuf> = Vec::new();
    let mut cursor = path;
    loop {
        match std::fs::metadata(cursor) {
            Ok(metadata) => {
                if !metadata.is_dir() {
                    return Err(io::Error::new(
                        io::ErrorKind::AlreadyExists,
                        format!("{} exists and is not a directory", cursor.display()),
                    ));
                }
                break;
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                missing.push(cursor.to_path_buf());
                match cursor.parent() {
                    Some(parent) if !parent.as_os_str().is_empty() && parent != cursor => {
                        cursor = parent;
                    }
                    _ => break,
                }
            }
            Err(error) => return Err(error),
        }
    }
    for dir in missing.into_iter().rev() {
        match create_one_dir(&dir, mode) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                if !std::fs::metadata(&dir).is_ok_and(|metadata| metadata.is_dir()) {
                    return Err(io::Error::new(
                        io::ErrorKind::AlreadyExists,
                        format!("{} exists and is not a directory", dir.display()),
                    ));
                }
            }
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    fn unique_temp_dir(label: &str) -> PathBuf {
        let nonce = COUNTER.fetch_add(1, Ordering::SeqCst);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |duration| duration.as_nanos());
        let dir = std::env::temp_dir().join(format!(
            "strixd-core-fs-perms-{label}-{}-{nonce}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    #[test]
    fn create_dir_all_rejects_existing_file_component() {
        let root = unique_temp_dir("file-component");
        let blocker = root.join("blocker");
        std::fs::write(&blocker, b"file").expect("write blocker");
        let error = create_dir_all_with_mode(&blocker.join("child"), STATE_DIR_MODE)
            .expect_err("file component must be refused");
        assert!(
            matches!(
                error.kind(),
                std::io::ErrorKind::AlreadyExists | std::io::ErrorKind::NotADirectory
            ),
            "unexpected error kind: {error}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn create_dir_all_sets_exact_mode_under_umask_000() {
        use std::os::unix::fs::PermissionsExt;
        if std::env::var_os("P2_UMASK_CHILD").is_none() {
            // Re-exec this test in a child with umask 000; umask is
            // process-global so it cannot be changed safely in-process.
            use std::process::Command;
            let exe = std::env::current_exe().expect("current test exe");
            let status = Command::new("sh")
                .arg("-c")
                .arg("umask 000; exec \"$0\" --exact \"$1\" --nocapture")
                .arg(&exe)
                .arg("fs_perms::tests::create_dir_all_sets_exact_mode_under_umask_000")
                .env("P2_UMASK_CHILD", "1")
                .status()
                .expect("spawn umask child");
            assert!(status.success(), "child under umask 000 failed: {status}");
            return;
        }
        let root = unique_temp_dir("umask-000");
        let nested = root.join("state").join("strixd");
        create_dir_all_with_mode(&nested, STATE_DIR_MODE).expect("create nested state dir");
        assert_eq!(
            std::fs::metadata(&nested)
                .expect("stat state dir")
                .permissions()
                .mode()
                & 0o7777,
            0o750
        );
        let _ = std::fs::remove_dir_all(&root);
    }
}
