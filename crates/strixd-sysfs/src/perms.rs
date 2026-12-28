//! S-68 ownership/permissions table, drift audit, and explicit fix.
//!
//! The table is the single declaration of what ownership and mode
//! each installed/state path managed by strixd must have. Doctor
//! audits present rows read-only (absent rows are skipped so
//! user-mode/dev hosts are not flagged); `doctor --fix` (root-gated
//! by the CLI) converges drift by walking from the opened audit root
//! with `O_NOFOLLOW` and mutating only the opened fd (`fchown`/`fchmod`)
//! after `fstat` kind/device/inode checks. Under the S-17 `DynamicUser` service
//! the `strixd` UID exists only while the service is active, so
//! ownership is resolved from `/etc/passwd` or systemd's
//! `/run/systemd/dynamic-uid/`; when neither resolves the service
//! account, ownership is skipped honestly (mode is still audited).
//!
//! Table (relative to `/`):
//!
//! | id | path | kind | owner:group | mode |
//! | --- | --- | --- | --- | --- |
//! | `config_dir` | `/etc/strixd` | dir | strixd:strixd | 0750 |
//! | `config_file` | `/etc/strixd/config.toml` | file | strixd:strixd | 0640 |
//! | `state_dir` | `/var/lib/strixd` | dir | strixd:strixd | 0750 |
//! | `models_dir` | `/var/lib/strixd/models` | dir | strixd:strixd | 0750 |
//! | `store_db` | `/var/lib/strixd/strixd.db` | file | strixd:strixd | 0644 |
//! | `binary` | `/usr/bin/strixd` | file | root:root | 0755 |
//! | `unit_file` | `/usr/lib/systemd/system/strixd.service` | file | root:root | 0644 |

use std::ffi::OsStr;
use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt, fchown};
use std::path::{Component, Path, PathBuf};

use crate::{DoctorCheck, DoctorConfidence, DoctorStatus, diagnosed, fix_step};

/// Kind of filesystem entry a table row expects.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PermKind {
    /// Directory.
    Directory,
    /// Regular file.
    File,
}

/// Symbolic owner/group role of a table row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PermOwner {
    /// System root account (`uid`/`gid` 0).
    Root,
    /// The strixd service account (`strixd`, static or `DynamicUser`).
    Service,
}

/// One row of the ownership/permissions table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PermEntry {
    /// Stable row id (used in drift evidence and fix output).
    pub id: &'static str,
    /// Path relative to the audit root.
    pub path: &'static str,
    /// Expected entry kind.
    pub kind: PermKind,
    /// Expected owner role.
    pub owner: PermOwner,
    /// Expected group role.
    pub group: PermOwner,
    /// Expected permission bits (`mode & 0o7777`).
    pub mode: u32,
}

/// The ownership/permissions table every managed path is audited
/// against. Keep in sync with `packaging/strixd.service`
/// (`StateDirectoryMode`/`ConfigurationDirectoryMode`).
pub const PERMISSION_TABLE: &[PermEntry] = &[
    PermEntry {
        id: "config_dir",
        path: "etc/strixd",
        kind: PermKind::Directory,
        owner: PermOwner::Service,
        group: PermOwner::Service,
        mode: 0o750,
    },
    PermEntry {
        id: "config_file",
        path: "etc/strixd/config.toml",
        kind: PermKind::File,
        owner: PermOwner::Service,
        group: PermOwner::Service,
        mode: 0o640,
    },
    PermEntry {
        id: "state_dir",
        path: "var/lib/strixd",
        kind: PermKind::Directory,
        owner: PermOwner::Service,
        group: PermOwner::Service,
        mode: 0o750,
    },
    PermEntry {
        id: "models_dir",
        path: "var/lib/strixd/models",
        kind: PermKind::Directory,
        owner: PermOwner::Service,
        group: PermOwner::Service,
        mode: 0o750,
    },
    PermEntry {
        id: "store_db",
        path: "var/lib/strixd/strixd.db",
        kind: PermKind::File,
        owner: PermOwner::Service,
        group: PermOwner::Service,
        mode: 0o644,
    },
    PermEntry {
        id: "binary",
        path: "usr/bin/strixd",
        kind: PermKind::File,
        owner: PermOwner::Root,
        group: PermOwner::Root,
        mode: 0o755,
    },
    PermEntry {
        id: "unit_file",
        path: "usr/lib/systemd/system/strixd.service",
        kind: PermKind::File,
        owner: PermOwner::Root,
        group: PermOwner::Root,
        mode: 0o644,
    },
];

/// Resolved numeric identities for the table's symbolic owners.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PermIdentity {
    /// uid of `root` (normally 0).
    pub root_uid: u32,
    /// gid of `root` (normally 0).
    pub root_gid: u32,
    /// uid of the `strixd` service account, if resolvable.
    pub service_uid: Option<u32>,
    /// gid of the `strixd` service account, if resolvable.
    pub service_gid: Option<u32>,
}

impl PermIdentity {
    /// Resolves root (always 0:0) and the `strixd` service account
    /// from a `passwd` file first, then from systemd's dynamic-user
    /// directory (`<dynamic_uid_dir>/<uid>` containing `strixd`).
    /// The service `uid`/`gid` are `None` when the account is not
    /// resolvable (e.g. `DynamicUser` service stopped).
    #[must_use]
    pub fn resolve(passwd_path: &Path, dynamic_uid_dir: &Path) -> Self {
        let service =
            static_service_ids(passwd_path).or_else(|| dynamic_service_ids(dynamic_uid_dir));
        Self {
            root_uid: 0,
            root_gid: 0,
            service_uid: service.map(|(uid, _)| uid),
            service_gid: service.map(|(_, gid)| gid),
        }
    }

    /// Expected `(uid, gid)` for a role, or `None` when a service
    /// path's account identity could not be resolved.
    fn ids_for(self, owner: PermOwner, group: PermOwner) -> (Option<u32>, Option<u32>) {
        let uid = match owner {
            PermOwner::Root => Some(self.root_uid),
            PermOwner::Service => self.service_uid,
        };
        let gid = match group {
            PermOwner::Root => Some(self.root_gid),
            PermOwner::Service => self.service_gid,
        };
        (uid, gid)
    }
}

fn static_service_ids(passwd_path: &Path) -> Option<(u32, u32)> {
    let content = fs::read_to_string(passwd_path).ok()?;
    content.lines().find_map(|line| {
        let mut fields = line.split(':');
        let name = fields.next()?;
        if name != "strixd" {
            return None;
        }
        let _password = fields.next()?;
        let uid = fields.next()?.parse::<u32>().ok()?;
        let gid = fields.next()?.parse::<u32>().ok()?;
        Some((uid, gid))
    })
}

fn dynamic_service_ids(dynamic_uid_dir: &Path) -> Option<(u32, u32)> {
    let entries = fs::read_dir(dynamic_uid_dir).ok()?;
    for entry in entries.flatten() {
        let Ok(uid) = entry.file_name().to_string_lossy().parse::<u32>() else {
            continue;
        };
        let Ok(name) = fs::read_to_string(entry.path()) else {
            continue;
        };
        if name.trim() == "strixd" {
            // systemd DynamicUser allocates one numeric id used for
            // both the dynamic user and its dynamic group.
            return Some((uid, uid));
        }
    }
    None
}

/// One audited table row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PermAuditEntry {
    /// The table row audited.
    pub entry: &'static PermEntry,
    /// Full path under the audit root.
    pub path: PathBuf,
    /// Whether the path exists (absent rows are skipped).
    pub present: bool,
    /// Observed permission bits (`mode & 0o7777`).
    pub actual_mode: Option<u32>,
    /// Observed owner uid.
    pub actual_uid: Option<u32>,
    /// Observed group gid.
    pub actual_gid: Option<u32>,
    /// Observed device id (`st_dev`), when present.
    pub actual_dev: Option<u64>,
    /// Observed inode number (`st_ino`), when present.
    pub actual_ino: Option<u64>,
    /// Expected owner uid (`None` when a service row's account is
    /// unresolvable and ownership is skipped).
    pub expected_uid: Option<u32>,
    /// Expected group gid.
    pub expected_gid: Option<u32>,
    /// Human-readable drift description (`None` when clean/absent).
    pub problem: Option<String>,
    /// Whether `fix_permissions` can safely converge this row.
    pub fixable: bool,
}

impl PermAuditEntry {
    /// Whether this present row drifted from the table.
    #[must_use]
    pub fn is_drifted(&self) -> bool {
        self.problem.is_some()
    }
}

/// Result of auditing the ownership/permissions table.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PermAudit {
    /// One entry per table row, in table order.
    pub entries: Vec<PermAuditEntry>,
    /// Whether the service account identity was resolved.
    pub service_identity_resolved: bool,
}

impl PermAudit {
    /// Number of table rows whose path exists.
    #[must_use]
    pub fn present_count(&self) -> usize {
        self.entries.iter().filter(|entry| entry.present).count()
    }

    /// Number of present rows that drifted.
    #[must_use]
    pub fn drifted_count(&self) -> usize {
        self.entries
            .iter()
            .filter(|entry| entry.is_drifted())
            .count()
    }
}

/// Audits `PERMISSION_TABLE` under `root` against `identity`.
/// Read-only; absent rows are skipped (present=false, no drift).
#[must_use]
pub fn audit_permissions(root: &Path, identity: &PermIdentity) -> PermAudit {
    let entries = PERMISSION_TABLE
        .iter()
        .map(|entry| audit_entry(root, identity, entry))
        .collect();
    PermAudit {
        entries,
        service_identity_resolved: identity.service_uid.is_some() && identity.service_gid.is_some(),
    }
}

fn absent_entry(
    entry: &'static PermEntry,
    path: PathBuf,
    wanted: (Option<u32>, Option<u32>),
    present: bool,
    problem: Option<String>,
) -> PermAuditEntry {
    PermAuditEntry {
        entry,
        path,
        present,
        actual_mode: None,
        actual_uid: None,
        actual_gid: None,
        actual_dev: None,
        actual_ino: None,
        expected_uid: wanted.0,
        expected_gid: wanted.1,
        problem,
        fixable: false,
    }
}

const STATE_DIR_PATH: &str = "var/lib/strixd";
const STATE_DIR_CANONICAL_PATH: &str = "var/lib/private/strixd";

/// Returns true when a `state_dir` symlink targets the systemd
/// `DynamicUser=yes` `StateDirectory` so the audit follows it:
/// `<root>/var/lib/strixd -> private/strixd` (relative exact) or
/// the absolute `<root>/var/lib/private/strixd` path. Unrelated
/// prefixes, incremental traversal, and other symlinks stay
/// non-fixable drift (never chowned/chmodded through by `--fix`).
fn is_systemd_state_dir_target(root: &Path, link_path: &Path, target: &Path) -> bool {
    let expected = root.join("var/lib/private/strixd");
    if target.is_absolute() {
        return target == expected;
    }
    let mut components = target.components();
    let exact_relative = matches!(
        (components.next(), components.next(), components.next()),
        (
            Some(std::path::Component::Normal(first)),
            Some(std::path::Component::Normal(second)),
            None
        ) if first == "private" && second == "strixd"
    );
    exact_relative
        && link_path
            .parent()
            .is_some_and(|parent| parent.join(target) == expected)
}

fn present_entry(
    entry: &'static PermEntry,
    path: PathBuf,
    metadata: &fs::Metadata,
    wanted: (Option<u32>, Option<u32>),
    problem: Option<String>,
    fixable: bool,
) -> PermAuditEntry {
    PermAuditEntry {
        entry,
        path,
        present: true,
        actual_mode: Some(metadata.mode() & 0o7777),
        actual_uid: Some(metadata.uid()),
        actual_gid: Some(metadata.gid()),
        actual_dev: Some(metadata.dev()),
        actual_ino: Some(metadata.ino()),
        expected_uid: wanted.0,
        expected_gid: wanted.1,
        problem,
        fixable,
    }
}

fn audit_entry(root: &Path, identity: &PermIdentity, entry: &'static PermEntry) -> PermAuditEntry {
    let path = root.join(entry.path);
    let wanted = identity.ids_for(entry.owner, entry.group);
    let metadata = match fs::symlink_metadata(&path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return absent_entry(entry, path, wanted, false, None);
        }
        Err(error) => {
            return absent_entry(
                entry,
                path,
                wanted,
                true,
                Some(format!("cannot stat: {error}")),
            );
        }
    };
    // Systemd DynamicUser=yes + StateDirectory=strixd materializes
    // /var/lib/strixd as a symlink to private/strixd (or /var/lib/private/strixd).
    // Follow only that well-known systemd state_dir symlink; arbitrary symlinks
    // remain non-fixable drift.
    let metadata = if entry.id == "state_dir"
        && metadata.file_type().is_symlink()
        && fs::read_link(&path)
            .is_ok_and(|target| is_systemd_state_dir_target(root, &path, &target))
    {
        match fs::metadata(&path) {
            Ok(target_meta) => target_meta,
            Err(_) => metadata,
        }
    } else {
        metadata
    };
    let mode = metadata.mode() & 0o7777;
    let owner = metadata.uid();
    let group = metadata.gid();
    let file_type = metadata.file_type();
    let kind_ok = match entry.kind {
        PermKind::Directory => file_type.is_dir(),
        PermKind::File => file_type.is_file(),
    };
    if !kind_ok {
        let found = if file_type.is_symlink() {
            "symlink"
        } else if file_type.is_dir() {
            "directory"
        } else {
            "non-regular file"
        };
        let expected = match entry.kind {
            PermKind::Directory => "directory",
            PermKind::File => "regular file",
        };
        return present_entry(
            entry,
            path,
            &metadata,
            wanted,
            Some(format!("expected {expected}, found {found}")),
            false,
        );
    }
    let mut problems = Vec::new();
    if mode != entry.mode {
        problems.push(format!("mode {mode:04o}, expected {:04o}", entry.mode));
    }
    if let Some(expected) = wanted.0
        && owner != expected
    {
        problems.push(format!(
            "owner uid {owner}, expected {expected} ({})",
            owner_label(entry.owner)
        ));
    }
    if let Some(expected) = wanted.1
        && group != expected
    {
        problems.push(format!(
            "group gid {group}, expected {expected} ({})",
            owner_label(entry.group)
        ));
    }
    let fixable = !problems.is_empty();
    let problem = (!problems.is_empty()).then(|| problems.join("; "));
    present_entry(entry, path, &metadata, wanted, problem, fixable)
}

const fn owner_label(owner: PermOwner) -> &'static str {
    match owner {
        PermOwner::Root => "root",
        PermOwner::Service => "strixd",
    }
}

/// Builds the CLI-side `permissions` doctor check (S-68) from an
/// audit: Pass when every present row matches (or nothing is
/// installed), Warn with drift evidence + the root-gated
/// `strixd doctor --fix` step when rows drifted.
#[must_use]
pub fn permission_check(audit: &PermAudit) -> DoctorCheck {
    let present = audit.present_count();
    if present == 0 {
        return diagnosed(
            "permissions",
            DoctorStatus::Pass,
            DoctorConfidence::Low,
            "no managed system paths present; ownership/permissions table not audited".to_string(),
            vec![format!(
                "checked {} table paths; none present (user mode or package not installed)",
                PERMISSION_TABLE.len()
            )],
            Vec::new(),
        );
    }
    let drifted: Vec<&PermAuditEntry> = audit
        .entries
        .iter()
        .filter(|entry| entry.is_drifted())
        .collect();
    if drifted.is_empty() {
        let mut evidence: Vec<String> = audit
            .entries
            .iter()
            .filter(|entry| entry.present)
            .map(|entry| {
                format!(
                    "{} ({}) matches owner {}:{} and mode {:04o}",
                    entry.path.display(),
                    entry.entry.id,
                    entry.actual_uid.unwrap_or(0),
                    entry.actual_gid.unwrap_or(0),
                    entry.entry.mode
                )
            })
            .collect();
        let unchecked_owner = !audit.service_identity_resolved
            && audit
                .entries
                .iter()
                .any(|entry| entry.present && entry.expected_uid.is_none());
        if unchecked_owner {
            evidence.push(
                "owner check skipped for strixd-owned rows: service account not resolvable \
                 (not in /etc/passwd and no active /run/systemd/dynamic-uid entry)"
                    .to_string(),
            );
        }
        let confidence = if unchecked_owner {
            DoctorConfidence::Medium
        } else {
            DoctorConfidence::High
        };
        return diagnosed(
            "permissions",
            DoctorStatus::Pass,
            confidence,
            format!("managed paths match the ownership/permissions table ({present} checked)"),
            evidence,
            Vec::new(),
        );
    }
    let evidence: Vec<String> = drifted
        .iter()
        .map(|entry| {
            format!(
                "{} ({}): {}",
                entry.path.display(),
                entry.entry.id,
                entry.problem.as_deref().unwrap_or("drift")
            )
        })
        .collect();
    let any_fixable = drifted.iter().any(|entry| entry.fixable);
    let step = if any_fixable {
        fix_step(
            "fix-permissions",
            "Run `strixd doctor --fix` as root to converge managed path ownership and modes",
            Some("strixd doctor --fix".to_string()),
        )
    } else {
        fix_step(
            "fix-permissions",
            "Resolve the non-fixable path-kind drift manually (symlink or wrong entry kind), then re-run doctor",
            None,
        )
    };
    diagnosed(
        "permissions",
        DoctorStatus::Warn,
        DoctorConfidence::High,
        format!(
            "{} of {present} managed path(s) drift from the ownership/permissions table",
            drifted.len()
        ),
        evidence,
        vec![step],
    )
}

/// Outcome of one [`fix_permissions`] pass.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PermFixOutcome {
    /// Paths converged (and verified by `fstat` on the same fd).
    pub fixed: Vec<String>,
    /// Paths that could not be converged, with the reason.
    pub failed: Vec<String>,
}

/// Applies chown/chmod for every fixable drifted row in
/// [`PERMISSION_TABLE`] and verifies each row on the opened fd.
/// Ownership changes and system-path writes require root; the CLI
/// gates `doctor --fix` on effective uid 0 before calling this.
///
/// Every managed path is walked component-by-component from the
/// opened root directory with `O_NOFOLLOW`/`O_DIRECTORY` (using
/// `/proc/self/fd/<parent>/<component>`), the leaf is `fstat`-checked
/// against the audited device/inode, and ownership/mode are mutated
/// only through that fd (`fchown`/`fchmod`). Symlinks, swapped
/// ancestors, and swapped leaves are reported as failures and never
/// followed.
#[must_use]
pub fn fix_permissions(root: &Path, identity: &PermIdentity) -> PermFixOutcome {
    let audit = audit_permissions(root, identity);
    let mut outcome = PermFixOutcome::default();
    for entry in audit.entries.iter().filter(|entry| entry.is_drifted()) {
        if !entry.fixable {
            outcome.failed.push(format!(
                "{}: {}",
                entry.path.display(),
                entry.problem.as_deref().unwrap_or("not fixable")
            ));
            continue;
        }
        match fix_entry_via_fd(root, entry) {
            Ok(()) => outcome.fixed.push(entry.path.display().to_string()),
            Err(error) => outcome
                .failed
                .push(format!("{}: {error}", entry.path.display())),
        }
    }
    outcome
}

/// Maps a managed table path under `var/lib/strixd` to the canonical
/// systemd `StateDirectory` target when the well-known symlink is
/// present. The returned relative path never contains a symlink that
/// `fix_permissions` would follow; it is walked with `O_NOFOLLOW`.
fn resolve_fix_relative_path(root: &Path, entry: &PermEntry) -> Result<PathBuf, String> {
    let suffix = if entry.path == STATE_DIR_PATH {
        Some("")
    } else {
        entry
            .path
            .strip_prefix(STATE_DIR_PATH)
            .and_then(|rest| rest.strip_prefix('/'))
    };
    let Some(suffix) = suffix else {
        return Ok(PathBuf::from(entry.path));
    };
    let state_link = root.join(STATE_DIR_PATH);
    match fs::symlink_metadata(&state_link) {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            let target = fs::read_link(&state_link)
                .map_err(|error| format!("cannot read state_dir symlink: {error}"))?;
            if !is_systemd_state_dir_target(root, &state_link, &target) {
                return Err(format!(
                    "refusing symlink at {} (not the systemd StateDirectory target)",
                    state_link.display()
                ));
            }
            let canonical = if suffix.is_empty() {
                STATE_DIR_CANONICAL_PATH.to_string()
            } else {
                format!("{STATE_DIR_CANONICAL_PATH}/{suffix}")
            };
            Ok(PathBuf::from(canonical))
        }
        Ok(_) => Ok(PathBuf::from(entry.path)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(PathBuf::from(entry.path)),
        Err(error) => Err(format!(
            "cannot stat state_dir {}: {error}",
            state_link.display()
        )),
    }
}

fn open_root_dir(root: &Path) -> Result<File, String> {
    let mut options = OpenOptions::new();
    options
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY | libc::O_CLOEXEC);
    options
        .open(root)
        .map_err(|error| match error.raw_os_error() {
            Some(code) if code == libc::ELOOP => format!("root {} is a symlink", root.display()),
            Some(code) if code == libc::ENOTDIR => {
                format!("root {} is not a directory", root.display())
            }
            _ => format!("open root {}: {error}", root.display()),
        })
}

fn open_component_nofollow(parent: &File, component: &OsStr, flags: i32) -> Result<File, String> {
    let path = PathBuf::from(format!("/proc/self/fd/{}", parent.as_raw_fd())).join(component);
    let mut options = OpenOptions::new();
    options.read(true).custom_flags(flags);
    options
        .open(&path)
        .map_err(|error| describe_component_error(component, &error))
}

fn describe_component_error(component: &OsStr, error: &io::Error) -> String {
    let name = component.to_string_lossy();
    match error.raw_os_error() {
        Some(code) if code == libc::ELOOP => {
            format!("refusing symlink at path component `{name}`")
        }
        Some(code) if code == libc::ENOTDIR => {
            format!("path component `{name}` is not a directory (symlinks are not followed)")
        }
        Some(code) if code == libc::ENOENT => format!("path component `{name}` is missing"),
        _ => format!("open path component `{name}`: {error}"),
    }
}

/// Opens `relative` below the already-open `root` directory without
/// following symlinks: each parent component is opened with
/// `O_NOFOLLOW | O_DIRECTORY` through `/proc/self/fd/<parent_fd>` and
/// `fstat`-checked as a directory, then the leaf is opened with
/// `O_NOFOLLOW` and flags matching `kind`.
fn open_relative_nofollow(root: &Path, relative: &Path, kind: PermKind) -> Result<File, String> {
    let mut components = Vec::new();
    for component in relative.components() {
        match component {
            Component::Normal(name) => components.push(name),
            _ => {
                return Err(format!(
                    "managed path {} is not a plain relative path",
                    relative.display()
                ));
            }
        }
    }
    let leaf = components
        .pop()
        .ok_or_else(|| format!("managed path {} is empty", relative.display()))?;
    let mut current = open_root_dir(root)?;
    for component in components {
        let child = open_component_nofollow(
            &current,
            component,
            libc::O_NOFOLLOW | libc::O_DIRECTORY | libc::O_CLOEXEC,
        )?;
        let metadata = child.metadata().map_err(|error| {
            format!(
                "fstat path component `{}`: {error}",
                component.to_string_lossy()
            )
        })?;
        if !metadata.file_type().is_dir() {
            return Err(format!(
                "path component `{}` is not a directory",
                component.to_string_lossy()
            ));
        }
        current = child;
    }
    let leaf_flags = match kind {
        PermKind::Directory => libc::O_NOFOLLOW | libc::O_DIRECTORY | libc::O_CLOEXEC,
        PermKind::File => libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK,
    };
    open_component_nofollow(&current, leaf, leaf_flags)
}

fn verify_leaf_metadata(metadata: &fs::Metadata, entry: &PermAuditEntry) -> Result<(), String> {
    let (expected, kind_ok) = match entry.entry.kind {
        PermKind::Directory => ("directory", metadata.file_type().is_dir()),
        PermKind::File => ("regular file", metadata.file_type().is_file()),
    };
    if !kind_ok {
        let found = if metadata.file_type().is_dir() {
            "directory"
        } else {
            "non-regular file"
        };
        return Err(format!("expected {expected}, found {found}"));
    }
    let (Some(dev), Some(ino)) = (entry.actual_dev, entry.actual_ino) else {
        return Err("audit entry missing device/inode identity".to_string());
    };
    if metadata.dev() != dev || metadata.ino() != ino {
        return Err(format!(
            "inode changed since audit (expected dev {dev} ino {ino}, found dev {} ino {})",
            metadata.dev(),
            metadata.ino()
        ));
    }
    Ok(())
}

fn fix_entry_via_fd(root: &Path, entry: &PermAuditEntry) -> Result<(), String> {
    let relative = resolve_fix_relative_path(root, entry.entry)?;
    let file = open_relative_nofollow(root, &relative, entry.entry.kind)?;
    let before = file
        .metadata()
        .map_err(|error| format!("fstat {}: {error}", entry.path.display()))?;
    verify_leaf_metadata(&before, entry)?;

    let mut errors: Vec<String> = Vec::new();
    let owner_differs = entry
        .expected_uid
        .is_some_and(|expected| before.uid() != expected)
        || entry
            .expected_gid
            .is_some_and(|expected| before.gid() != expected);
    if owner_differs && let Err(error) = fchown(&file, entry.expected_uid, entry.expected_gid) {
        errors.push(format!("chown: {error}"));
    }
    if (before.mode() & 0o7777) != entry.entry.mode
        && let Err(error) = file.set_permissions(fs::Permissions::from_mode(entry.entry.mode))
    {
        errors.push(format!("chmod: {error}"));
    }
    if !errors.is_empty() {
        return Err(errors.join("; "));
    }

    let after = file
        .metadata()
        .map_err(|error| format!("fstat after fix {}: {error}", entry.path.display()))?;
    verify_leaf_metadata(&after, entry)?;
    if (after.mode() & 0o7777) != entry.entry.mode {
        return Err(format!(
            "mode {:04o} still drifted after fix, expected {:04o}",
            after.mode() & 0o7777,
            entry.entry.mode
        ));
    }
    if let Some(expected) = entry.expected_uid
        && after.uid() != expected
    {
        return Err(format!(
            "owner uid {} still drifted after fix, expected {expected}",
            after.uid()
        ));
    }
    if let Some(expected) = entry.expected_gid
        && after.gid() != expected
    {
        return Err(format!(
            "group gid {} still drifted after fix, expected {expected}",
            after.gid()
        ));
    }
    Ok(())
}

/// Parses the effective uid (second field) from `/proc/self/status`
/// `Uid:` content.
#[must_use]
pub fn parse_effective_uid(proc_status: &str) -> Option<u32> {
    proc_status.lines().find_map(|line| {
        let rest = line.strip_prefix("Uid:")?;
        rest.split_whitespace().nth(1)?.parse::<u32>().ok()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    fn temp_root(tag: &str) -> PathBuf {
        let nonce = COUNTER.fetch_add(1, Ordering::SeqCst);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |duration| duration.as_nanos());
        let path = std::env::temp_dir().join(format!(
            "strixd-sysfs-perms-{tag}-{}-{nonce}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&path).expect("create temp root");
        path
    }

    fn current_ids() -> (u32, u32) {
        let metadata = fs::metadata(".").expect("stat cwd");
        (metadata.uid(), metadata.gid())
    }

    fn service_identity() -> PermIdentity {
        let (uid, gid) = current_ids();
        PermIdentity {
            root_uid: uid,
            root_gid: gid,
            service_uid: Some(uid),
            service_gid: Some(gid),
        }
    }

    fn seed_managed_tree(root: &Path) {
        let dirs = ["etc/strixd", "var/lib/strixd", "var/lib/strixd/models"];
        for dir in dirs {
            let path = root.join(dir);
            fs::create_dir_all(&path).expect("create managed dir");
            fs::set_permissions(&path, fs::Permissions::from_mode(0o750)).expect("chmod dir");
        }
        let files = [
            ("etc/strixd/config.toml", 0o640),
            ("var/lib/strixd/strixd.db", 0o644),
            ("usr/bin/strixd", 0o755),
            ("usr/lib/systemd/system/strixd.service", 0o644),
        ];
        for (file, mode) in files {
            let path = root.join(file);
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent).expect("create parent");
            }
            fs::write(&path, b"fixture").expect("write file");
            fs::set_permissions(&path, fs::Permissions::from_mode(mode)).expect("chmod file");
        }
    }

    #[test]
    fn table_ids_paths_and_modes_are_unique_and_valid() {
        let mut ids: Vec<&str> = PERMISSION_TABLE.iter().map(|entry| entry.id).collect();
        ids.sort_unstable();
        let total = ids.len();
        ids.dedup();
        assert_eq!(ids.len(), total, "duplicate permission table id");
        let mut paths: Vec<&str> = PERMISSION_TABLE.iter().map(|entry| entry.path).collect();
        paths.sort_unstable();
        let total_paths = paths.len();
        paths.dedup();
        assert_eq!(paths.len(), total_paths, "duplicate permission table path");
        for entry in PERMISSION_TABLE {
            assert!(entry.mode <= 0o7777, "{} has invalid mode", entry.id);
            assert!(
                !entry.path.starts_with('/'),
                "{} must be relative",
                entry.id
            );
        }
    }

    #[test]
    fn identity_resolves_static_passwd_then_dynamic_uid_dir() {
        let root = temp_root("identity");
        let passwd = root.join("passwd");
        fs::write(
            &passwd,
            "root:x:0:0:root:/root:/bin/sh\nstrixd:x:61234:61234::/:/usr/sbin/nologin\n",
        )
        .expect("write passwd");
        let dynamic = root.join("dynamic-uid");
        fs::create_dir_all(&dynamic).expect("dynamic dir");
        fs::write(dynamic.join("61240"), "strixd\n").expect("dynamic uid file");
        let identity = PermIdentity::resolve(&passwd, &dynamic);
        assert_eq!(identity.service_uid, Some(61234));
        assert_eq!(identity.service_gid, Some(61234));

        // Static passwd absent -> fall back to systemd dynamic uid dir.
        let missing = root.join("no-passwd");
        let dynamic_identity = PermIdentity::resolve(&missing, &dynamic);
        assert_eq!(dynamic_identity.service_uid, Some(61240));
        assert_eq!(dynamic_identity.service_gid, Some(61240));

        // Neither source -> unresolved (ownership checks are skipped).
        let unresolved = PermIdentity::resolve(&missing, &root.join("no-dynamic"));
        assert_eq!(unresolved.service_uid, None);
        assert_eq!(unresolved.service_gid, None);
    }

    #[test]
    fn audit_reports_hand_chmod_drift_and_fix_converges() {
        let root = temp_root("audit");
        seed_managed_tree(&root);
        let identity = service_identity();
        let clean = audit_permissions(&root, &identity);
        assert_eq!(clean.drifted_count(), 0, "clean tree: {:?}", clean.entries);
        assert_eq!(clean.present_count(), 7);
        let clean_check = permission_check(&clean);
        assert_eq!(clean_check.id, "permissions");
        assert_eq!(clean_check.status, DoctorStatus::Pass);
        assert_eq!(clean_check.confidence, DoctorConfidence::High);
        assert!(!clean_check.fixable);

        // Hand-chmod two managed paths.
        let state_dir = root.join("var/lib/strixd");
        fs::set_permissions(&state_dir, fs::Permissions::from_mode(0o777)).expect("chmod drift");
        let db = root.join("var/lib/strixd/strixd.db");
        fs::set_permissions(&db, fs::Permissions::from_mode(0o666)).expect("chmod drift");
        let audit = audit_permissions(&root, &identity);
        assert_eq!(audit.drifted_count(), 2);
        let check = permission_check(&audit);
        assert_eq!(check.status, DoctorStatus::Warn);
        assert_eq!(check.severity, crate::DoctorSeverity::Warn);
        assert!(check.fixable);
        assert!(
            check
                .evidence
                .iter()
                .any(|line| line.contains("var/lib/strixd") && line.contains("0777")),
            "evidence: {:?}",
            check.evidence
        );
        assert!(
            check
                .evidence
                .iter()
                .any(|line| line.contains("strixd.db") && line.contains("0666")),
            "evidence: {:?}",
            check.evidence
        );
        assert_eq!(check.next_steps.len(), 1);
        assert_eq!(
            check.next_steps[0].command.as_deref(),
            Some("strixd doctor --fix")
        );

        let outcome = fix_permissions(&root, &identity);
        assert_eq!(outcome.fixed.len(), 2, "outcome: {outcome:?}");
        assert!(outcome.failed.is_empty(), "outcome: {outcome:?}");
        let reaudit = audit_permissions(&root, &identity);
        assert_eq!(
            reaudit.drifted_count(),
            0,
            "re-audit: {:?}",
            reaudit.entries
        );
        assert_eq!(permission_check(&reaudit).status, DoctorStatus::Pass);
    }

    #[test]
    fn audit_owner_drift_and_symlink_kind_drift() {
        let root = temp_root("owner");
        seed_managed_tree(&root);
        let (uid, gid) = current_ids();
        // Pretend the service account is a different uid/gid; the
        // audit must report owner drift without trying to fix here.
        let identity = PermIdentity {
            root_uid: uid,
            root_gid: gid,
            service_uid: Some(uid.wrapping_add(1)),
            service_gid: Some(gid.wrapping_add(1)),
        };
        let audit = audit_permissions(&root, &identity);
        let state = audit
            .entries
            .iter()
            .find(|entry| entry.entry.id == "state_dir")
            .expect("state row");
        assert!(
            state
                .problem
                .as_deref()
                .is_some_and(|p| p.contains("owner uid"))
        );
        let binary = audit
            .entries
            .iter()
            .find(|entry| entry.entry.id == "binary")
            .expect("binary row");
        assert!(binary.problem.is_none(), "root-owned row matches identity");

        // Symlink substituted for a directory is non-fixable drift.
        fs::remove_dir_all(root.join("etc/strixd")).expect("remove dir");
        std::os::unix::fs::symlink(root.join("var"), root.join("etc/strixd"))
            .expect("symlink drift");
        let identity = service_identity();
        let audit = audit_permissions(&root, &identity);
        let config_dir = audit
            .entries
            .iter()
            .find(|entry| entry.entry.id == "config_dir")
            .expect("config_dir row");
        assert!(
            config_dir
                .problem
                .as_deref()
                .is_some_and(|p| p.contains("found symlink"))
        );
        assert!(!config_dir.fixable);
    }

    #[test]
    fn audit_unresolved_service_identity_skips_owner_and_no_paths_is_pass_low() {
        let root = temp_root("unresolved");
        let empty = audit_permissions(&root, &service_identity());
        let check = permission_check(&empty);
        assert_eq!(check.status, DoctorStatus::Pass);
        assert_eq!(check.confidence, DoctorConfidence::Low);
        assert!(check.evidence[0].contains("none present"));

        seed_managed_tree(&root);
        let identity = PermIdentity {
            root_uid: 0,
            root_gid: 0,
            service_uid: None,
            service_gid: None,
        };
        let audit = audit_permissions(&root, &identity);
        // Root-owned rows match 0:0 only when running as root; the
        // fixture files are owned by the test user, so restrict the
        // assertion to service-owned rows whose ownership is skipped.
        let state = audit
            .entries
            .iter()
            .find(|entry| entry.entry.id == "state_dir")
            .expect("state row");
        assert!(state.problem.is_none(), "owner check skipped: {state:?}");
        let check = permission_check(&audit);
        assert!(check.status == DoctorStatus::Pass || check.status == DoctorStatus::Warn);
    }

    #[test]
    fn parse_effective_uid_reads_second_field() {
        assert_eq!(
            parse_effective_uid("Name:\tstrixd\nUid:\t1000\t0\t0\t0\n"),
            Some(0)
        );
        assert_eq!(
            parse_effective_uid("Uid:\t1000\t1000\t1000\t1000\n"),
            Some(1000)
        );
        assert_eq!(parse_effective_uid("Uid:\tgarbage\n"), None);
        assert_eq!(parse_effective_uid(""), None);
    }

    #[test]
    fn audit_allows_systemd_dynamic_user_state_dir_symlink() {
        let root = temp_root("systemd-dynamic-state");
        let private_dir = root.join("var/lib/private/strixd");
        fs::create_dir_all(&private_dir).expect("create private state dir");
        fs::set_permissions(&private_dir, fs::Permissions::from_mode(0o750)).expect("chmod");
        std::os::unix::fs::symlink("private/strixd", root.join("var/lib/strixd"))
            .expect("create systemd DynamicUser symlink");
        let audit = audit_permissions(&root, &service_identity());
        let state_dir = audit
            .entries
            .iter()
            .find(|entry| entry.entry.id == "state_dir")
            .expect("state_dir row");
        assert!(
            !state_dir
                .problem
                .as_deref()
                .is_some_and(|p| p.contains("found symlink")),
            "systemd state_dir symlink should be followed: {:?}",
            state_dir.problem
        );
    }

    #[test]
    fn audit_allows_absolute_systemd_state_dir_symlink() {
        let root = temp_root("systemd-dynamic-state-abs");
        let private_dir = root.join("var/lib/private/strixd");
        fs::create_dir_all(&private_dir).expect("create private state dir");
        fs::set_permissions(&private_dir, fs::Permissions::from_mode(0o750)).expect("chmod");
        std::os::unix::fs::symlink(&private_dir, root.join("var/lib/strixd"))
            .expect("create absolute systemd symlink");
        let audit = audit_permissions(&root, &service_identity());
        let state_dir = audit
            .entries
            .iter()
            .find(|entry| entry.entry.id == "state_dir")
            .expect("state_dir row");
        assert!(
            !state_dir
                .problem
                .as_deref()
                .is_some_and(|p| p.contains("found symlink")),
            "absolute systemd state_dir symlink should be followed: {:?}",
            state_dir.problem
        );
    }

    #[test]
    fn audit_rejects_unrelated_and_traversal_state_dir_symlinks() {
        // Unrelated absolute suffix that previously passed the broad
        // ends_with check.
        let root = temp_root("systemd-dynamic-unrelated");
        let private_dir = root.join("var/lib/private/strixd");
        fs::create_dir_all(&private_dir).expect("create private state dir");
        fs::set_permissions(&private_dir, fs::Permissions::from_mode(0o750)).expect("chmod");
        let unrelated = root.join("unrelated/private/strixd");
        fs::create_dir_all(&unrelated).expect("create unrelated dir");
        fs::set_permissions(&unrelated, fs::Permissions::from_mode(0o750)).expect("chmod");
        std::os::unix::fs::symlink(&unrelated, root.join("var/lib/strixd"))
            .expect("create unrelated symlink");
        let audit = audit_permissions(&root, &service_identity());
        let state_dir = audit
            .entries
            .iter()
            .find(|entry| entry.entry.id == "state_dir")
            .expect("state_dir row");
        assert!(
            state_dir
                .problem
                .as_deref()
                .is_some_and(|p| p.contains("found symlink")),
            "unrelated target must stay non-fixable drift: {:?}",
            state_dir.problem
        );
        assert!(!state_dir.fixable, "unrelated target must not be fixable");

        // Traversal target must be rejected as well.
        let root = temp_root("systemd-dynamic-traversal");
        let private_dir = root.join("var/lib/private/strixd");
        fs::create_dir_all(&private_dir).expect("create private state dir");
        fs::set_permissions(&private_dir, fs::Permissions::from_mode(0o750)).expect("chmod");
        std::os::unix::fs::symlink("../private/strixd", root.join("var/lib/strixd"))
            .expect("create traversal symlink");
        let audit = audit_permissions(&root, &service_identity());
        let state_dir = audit
            .entries
            .iter()
            .find(|entry| entry.entry.id == "state_dir")
            .expect("state_dir row");
        assert!(
            state_dir
                .problem
                .as_deref()
                .is_some_and(|p| p.contains("found symlink")),
            "traversal target must stay non-fixable drift: {:?}",
            state_dir.problem
        );
        assert!(!state_dir.fixable, "traversal target must not be fixable");
    }
}
