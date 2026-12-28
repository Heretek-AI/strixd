//! Issue #264: `ConfigStore` dir/file modes under ambient umask 000.
#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use strixd_core::StrixdConfig;
use strixd_core::config_store::ConfigStore;

static COUNTER: AtomicU64 = AtomicU64::new(0);

fn unique_temp_dir(label: &str) -> PathBuf {
    let nonce = COUNTER.fetch_add(1, Ordering::SeqCst);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_nanos());
    let dir = std::env::temp_dir().join(format!(
        "strixd-core-config-perms-{label}-{}-{nonce}-{nanos}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

fn mode_of(path: &Path) -> u32 {
    fs::metadata(path).expect("stat path").permissions().mode() & 0o7777
}

#[test]
fn writer_creates_private_modes_under_umask_000() {
    if std::env::var_os("P2_UMASK_CHILD").is_none() {
        // `umask` is process-global; re-exec this exact test in a
        // child shell with umask 000.
        let exe = std::env::current_exe().expect("current test exe");
        let status = Command::new("sh")
            .arg("-c")
            .arg("umask 000; exec \"$0\" --exact \"$1\" --nocapture")
            .arg(&exe)
            .arg("writer_creates_private_modes_under_umask_000")
            .env("P2_UMASK_CHILD", "1")
            .status()
            .expect("spawn umask child");
        assert!(status.success(), "child under umask 000 failed: {status}");
        return;
    }
    let dir = unique_temp_dir("umask-000");
    let parent = dir.join("strixd");
    let path = parent.join("config.toml");
    let store = ConfigStore::new(&path);
    let default = StrixdConfig::default();
    let after = StrixdConfig {
        bind_addr: "127.0.0.1:9090".to_string(),
        ..default.clone()
    };
    store
        .write_if_unchanged(&default, &after)
        .expect("first write");
    assert_eq!(mode_of(&parent), 0o750, "config dir must not be 0777");
    assert_eq!(mode_of(&path), 0o640, "config file must not be 0666");
    assert_eq!(store.load().expect("reload").bind_addr, "127.0.0.1:9090");
    let _ = fs::remove_dir_all(&dir);
}
