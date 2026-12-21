use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

/// PCI vendor ID of an AMD graphics device, as printed in `device/vendor`.
pub const AMD_VENDOR_ID: &str = "0x1002";

/// `TTM` `pages_limit` value required by `libosmos` on Strix Halo hosts.
pub const EXPECTED_TTM_PAGES_LIMIT: u64 = 29_637_704;

/// Content written to `/etc/modprobe.d/strixd-ttm.conf` by the setup plan.
pub const MODPROBE_TTM_CONTENT: &str = "options ttm pages_limit=29637704\n";

/// Snapshot of AMD Strix Halo GPU & unified-RAM telemetry read from Linux `sysfs`/`DRM`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TelemetrySnapshot {
    pub gpu_busy_percent: Option<u8>,
    pub vram_used_bytes: Option<u64>,
    pub gtt_used_bytes: Option<u64>,
    pub edge_temp_millicelsius: Option<i64>,
    pub vram_total_bytes: Option<u64>,
    pub gtt_total_bytes: Option<u64>,
    pub junction_temp_millicelsius: Option<i64>,
    pub sclk_mhz: Option<u64>,
}

/// Parse a trimmed unsigned integer from a Linux `sysfs` attribute file.
#[must_use]
pub fn parse_sysfs_u64(raw: &str) -> Option<u64> {
    raw.trim().parse::<u64>().ok()
}

/// Parse the active (`*`-marked) core clock, in `MHz`, from `pp_dpm_sclk` content.
///
/// Lines look like `2000MHz *` (the `*` marks the active level). Returns
/// `None` when no starred line exists or its clock token is not numeric.
#[must_use]
pub fn parse_active_sclk_mhz(content: &str) -> Option<u64> {
    for line in content.lines() {
        if !line.contains('*') {
            continue;
        }
        for token in line.split_whitespace() {
            let token = token.trim_matches('*');
            if let Some(number) = token
                .strip_suffix("MHz")
                .or_else(|| token.strip_suffix("mhz"))
            {
                return parse_sysfs_u64(number);
            }
        }
        return None;
    }
    None
}

fn read_trimmed(path: &Path) -> Option<String> {
    match fs::read_to_string(path) {
        Ok(content) => Some(content.trim().to_owned()),
        Err(_) => None,
    }
}

fn read_u64(path: &Path) -> Option<u64> {
    read_trimmed(path).and_then(|content| parse_sysfs_u64(&content))
}

fn read_i64(path: &Path) -> Option<i64> {
    read_trimmed(path).and_then(|content| content.parse::<i64>().ok())
}

/// `true` when `name` is a DRM card directory name such as `card1`.
///
/// Connector names such as `card1-DP-1` are rejected because everything
/// after the `card` prefix must be ASCII digits.
fn is_card_dir_name(name: &str) -> bool {
    name.strip_prefix("card")
        .is_some_and(|rest| !rest.is_empty() && rest.bytes().all(|byte| byte.is_ascii_digit()))
}

fn sorted_child_dirs(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut paths: Vec<PathBuf> = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| fs::metadata(path).is_ok_and(|metadata| metadata.is_dir()))
        .collect();
    paths.sort_by_key(|path| {
        path.file_name()
            .map_or_else(String::new, |name| name.to_string_lossy().into_owned())
    });
    paths
}

/// Discover the AMD `DRM` card under `<root>/class/drm`.
///
/// Scans `card*` directories in deterministic (sorted) order and returns the
/// first whose `device/vendor` reads `0x1002`. The card index is never
/// hardcoded, so a non-AMD `card0` is skipped in favour of an AMD `card1`.
/// Returns `None` when no AMD card is present (e.g. a non-AMD dev host).
#[must_use]
pub fn discover_amd_card(root: &Path) -> Option<PathBuf> {
    let drm_dir = root.join("class").join("drm");
    let mut candidates: Vec<PathBuf> = sorted_child_dirs(&drm_dir)
        .into_iter()
        .filter(|path| {
            path.file_name()
                .is_some_and(|name| is_card_dir_name(&name.to_string_lossy()))
        })
        .filter(|path| {
            read_trimmed(&path.join("device").join("vendor"))
                .is_some_and(|vendor| vendor.eq_ignore_ascii_case(AMD_VENDOR_ID))
        })
        .collect();
    candidates.sort_by_key(|path| {
        path.file_name()
            .map_or_else(String::new, |name| name.to_string_lossy().into_owned())
    });
    candidates.into_iter().next()
}

fn read_temperatures(device: &Path) -> (Option<i64>, Option<i64>) {
    let mut edge: Option<i64> = None;
    let mut junction: Option<i64> = None;
    for hwmon_dir in sorted_child_dirs(&device.join("hwmon")) {
        if edge.is_some() && junction.is_some() {
            break;
        }
        let mut files: Vec<PathBuf> = fs::read_dir(&hwmon_dir)
            .map(|entries| entries.flatten().map(|entry| entry.path()).collect())
            .unwrap_or_default();
        files.sort_by_key(|path| {
            path.file_name()
                .map_or_else(String::new, |name| name.to_string_lossy().into_owned())
        });
        for label_path in &files {
            let Some(file_name) = label_path.file_name() else {
                continue;
            };
            let file_name = file_name.to_string_lossy();
            let Some(prefix) = file_name.strip_suffix("_label") else {
                continue;
            };
            let input_path = hwmon_dir.join(format!("{prefix}_input"));
            let label = read_trimmed(label_path).unwrap_or_default();
            if label.eq_ignore_ascii_case("edge") && edge.is_none() {
                edge = read_i64(&input_path);
            } else if label.eq_ignore_ascii_case("junction") && junction.is_none() {
                junction = read_i64(&input_path);
            }
        }
    }
    (edge, junction)
}

/// Read a full [`TelemetrySnapshot`] from the AMD card under `root`.
///
/// `root` is the `sysfs` root (normally `/sys`); tests inject a fixture
/// tree. Every attribute is best-effort: a missing, unreadable, or garbage
/// file yields `None` for that field and never panics. When no AMD card is
/// discovered the snapshot is entirely `None`.
#[must_use]
pub fn read_telemetry(root: &Path) -> TelemetrySnapshot {
    let Some(card) = discover_amd_card(root) else {
        return TelemetrySnapshot::default();
    };
    let device = card.join("device");
    let (edge_temp_millicelsius, junction_temp_millicelsius) = read_temperatures(&device);
    TelemetrySnapshot {
        gpu_busy_percent: read_u64(&device.join("gpu_busy_percent"))
            .and_then(|value| u8::try_from(value).ok()),
        vram_used_bytes: read_u64(&device.join("mem_info_vram_used")),
        gtt_used_bytes: read_u64(&device.join("mem_info_gtt_used")),
        edge_temp_millicelsius,
        vram_total_bytes: read_u64(&device.join("mem_info_vram_total")),
        gtt_total_bytes: read_u64(&device.join("mem_info_gtt_total")),
        junction_temp_millicelsius,
        sclk_mhz: read_trimmed(&device.join("pp_dpm_sclk"))
            .and_then(|content| parse_active_sclk_mhz(&content)),
    }
}

/// Injectable telemetry reader bound to a `sysfs` root path.
///
/// `TelemetryReader::new("/sys")` reads the live host; tests pass a
/// fixture directory instead.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TelemetryReader {
    pub root: PathBuf,
}

impl TelemetryReader {
    #[must_use]
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    /// Read the current [`TelemetrySnapshot`] from the configured root.
    #[must_use]
    pub fn read(&self) -> TelemetrySnapshot {
        read_telemetry(&self.root)
    }
}

/// Outcome of a single doctor check.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DoctorStatus {
    Pass,
    Warn,
    Fail,
}

impl DoctorStatus {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pass => "pass",
            Self::Warn => "warn",
            Self::Fail => "fail",
        }
    }
}

impl std::fmt::Display for DoctorStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A single named doctor check with a machine-readable status.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DoctorCheck {
    pub name: String,
    pub status: DoctorStatus,
    pub detail: String,
}

/// Read-only host-readiness report produced by [`doctor`].
///
/// `ok` is `true` exactly when no check has status [`DoctorStatus::Fail`]
/// (`Warn` findings do not fail the report). `amd_card` is the discovered
/// AMD card directory name, e.g. `card1`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DoctorReport {
    pub checks: Vec<DoctorCheck>,
    pub ok: bool,
    pub amd_card: Option<String>,
}

fn check(name: &str, status: DoctorStatus, detail: String) -> DoctorCheck {
    DoctorCheck {
        name: name.to_owned(),
        status,
        detail,
    }
}

/// Parse the effective primary group ID from the `Gid:` line of
/// `/proc/self/status` content (real, effective, saved, filesystem;
/// the effective one is second). The primary group may not appear in
/// `Groups:` when it is not also a supplementary group.
#[must_use]
pub fn parse_status_primary_gid(content: &str) -> Option<u64> {
    for line in content.lines() {
        if let Some(rest) = line.strip_prefix("Gid:") {
            return rest
                .split_whitespace()
                .filter_map(|token| token.parse::<u64>().ok())
                .nth(1)
                .or_else(|| rest.split_whitespace().next().and_then(|t| t.parse().ok()));
        }
    }
    None
}

/// Parse the `Groups:` line of `/proc/self/status` content into group IDs.
#[must_use]
pub fn parse_status_group_gids(content: &str) -> Vec<u64> {
    for line in content.lines() {
        if let Some(rest) = line.strip_prefix("Groups:") {
            return rest
                .split_whitespace()
                .filter_map(|token| token.parse::<u64>().ok())
                .collect();
        }
    }
    Vec::new()
}

/// Parse `/etc/group` content into a group-ID to group-name map.
#[must_use]
pub fn parse_group_names(content: &str) -> BTreeMap<u64, String> {
    let mut groups = BTreeMap::new();
    for line in content.lines() {
        let mut fields = line.split(':');
        let (Some(name), Some(_password), Some(gid)) =
            (fields.next(), fields.next(), fields.next())
        else {
            continue;
        };
        if let Ok(gid) = gid.parse::<u64>() {
            groups.insert(gid, name.to_owned());
        }
    }
    groups
}

/// Resolve the current user's group names from an injectable
/// `/proc/self/status` path and `/etc/group` path.
///
/// GIDs without a group-database entry are skipped. Returns `None` when
/// either file cannot be read.
#[must_use]
pub fn user_group_names(proc_status: &Path, group_path: &Path) -> Option<Vec<String>> {
    let status = fs::read_to_string(proc_status).ok()?;
    let group_db = fs::read_to_string(group_path).ok()?;
    let by_gid = parse_group_names(&group_db);
    let mut gids = parse_status_group_gids(&status);
    if let Some(primary) = parse_status_primary_gid(&status)
        && !gids.contains(&primary)
    {
        gids.push(primary);
    }
    let names = gids
        .iter()
        .filter_map(|gid| by_gid.get(gid).cloned())
        .collect();
    Some(names)
}

fn check_ttm_pages_limit(sys_root: &Path) -> DoctorCheck {
    let path = sys_root
        .join("module")
        .join("ttm")
        .join("parameters")
        .join("pages_limit");
    match fs::metadata(&path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => check(
            "ttm_pages_limit",
            DoctorStatus::Fail,
            format!(
                "missing {} (TTM module parameter not present)",
                path.display()
            ),
        ),
        Err(error) => check(
            "ttm_pages_limit",
            DoctorStatus::Fail,
            format!("cannot stat {}: {error}", path.display()),
        ),
        Ok(_) => match read_u64(&path) {
            Some(value) if value >= EXPECTED_TTM_PAGES_LIMIT => check(
                "ttm_pages_limit",
                DoctorStatus::Pass,
                format!("pages_limit={value} meets expected {EXPECTED_TTM_PAGES_LIMIT}"),
            ),
            Some(value) => check(
                "ttm_pages_limit",
                DoctorStatus::Warn,
                format!("pages_limit={value} is below expected {EXPECTED_TTM_PAGES_LIMIT}"),
            ),
            None => check(
                "ttm_pages_limit",
                DoctorStatus::Fail,
                format!("{} is not a numeric pages_limit value", path.display()),
            ),
        },
    }
}

fn check_present(name: &str, path: &Path, present_detail: &str) -> DoctorCheck {
    match fs::metadata(path) {
        Ok(_) => check(name, DoctorStatus::Pass, present_detail.to_owned()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => check(
            name,
            DoctorStatus::Fail,
            format!("missing {}", path.display()),
        ),
        Err(error) => check(
            name,
            DoctorStatus::Fail,
            format!("cannot stat {}: {error}", path.display()),
        ),
    }
}

fn check_render_devices(dev_root: &Path) -> DoctorCheck {
    let dri_dir = dev_root.join("dri");
    let mut found: Vec<String> = fs::read_dir(&dri_dir)
        .map(|entries| {
            entries
                .flatten()
                .map(|entry| entry.path())
                .filter(|path| {
                    fs::metadata(path).is_ok()
                        && path
                            .file_name()
                            .is_some_and(|name| name.to_string_lossy().starts_with("renderD"))
                })
                .filter_map(|path| {
                    path.file_name()
                        .map(|name| name.to_string_lossy().into_owned())
                })
                .collect()
        })
        .unwrap_or_default();
    found.sort();
    if found.is_empty() {
        check(
            "dev_dri_render",
            DoctorStatus::Fail,
            format!("no renderD* device under {}", dri_dir.display()),
        )
    } else {
        check(
            "dev_dri_render",
            DoctorStatus::Pass,
            format!("found {}", found.join(", ")),
        )
    }
}

fn check_user_groups(proc_status: &Path, group_path: &Path) -> DoctorCheck {
    match user_group_names(proc_status, group_path) {
        Some(names) => {
            let missing: Vec<&str> = ["render", "video"]
                .into_iter()
                .filter(|required| !names.iter().any(|name| name == required))
                .collect();
            if missing.is_empty() {
                check(
                    "user_groups",
                    DoctorStatus::Pass,
                    format!("user is in render and video groups ({})", names.join(", ")),
                )
            } else {
                check(
                    "user_groups",
                    DoctorStatus::Warn,
                    format!(
                        "missing group(s) {}; groups: {}",
                        missing.join(", "),
                        names.join(", ")
                    ),
                )
            }
        }
        None => check(
            "user_groups",
            DoctorStatus::Warn,
            "cannot determine user groups (unreadable status or group database)".to_owned(),
        ),
    }
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(metadata) = fs::metadata(path) else {
        return false;
    };
    if !metadata.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        metadata.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

fn check_container_runtime(path_dirs: &[PathBuf]) -> DoctorCheck {
    let mut found: Vec<String> = Vec::new();
    for name in ["podman", "docker"] {
        let located = path_dirs.iter().any(|dir| {
            // The candidate is built from the injected `PATH` entry and a
            // fixed binary name, then probed with `fs::metadata`; no shell
            // is ever spawned.
            is_executable_file(&dir.join(name))
        });
        if located {
            found.push(name.to_owned());
        }
    }
    if found.is_empty() {
        check(
            "container_runtime",
            DoctorStatus::Warn,
            "neither podman nor docker found on PATH (container Runners unavailable)".to_owned(),
        )
    } else {
        check(
            "container_runtime",
            DoctorStatus::Pass,
            format!("found executable(s): {}", found.join(", ")),
        )
    }
}

// `O_DIRECT` is `040000` octal (16384 decimal, `1 << 14`) in the
// asm-generic `fcntl.h` used by `x86_64`/`aarch64` (the supported hosts),
// verified with `python3 -c "import os; print(oct(os.O_DIRECT))"` ->
// `0o40000` (see docs/NOTES.md, M3 entry). Non-asm-generic arches could
// misprobe and degrade to `Warn`. Opening a directory with `O_DIRECT`
// fails with `EINVAL` on this kernel, so the probe opens an existing
// regular file inside the directory instead and creates nothing.
#[cfg(target_os = "linux")]
const O_DIRECT_FLAG: i32 = 16_384;

#[cfg(target_os = "linux")]
fn open_o_direct(path: &Path) -> io::Result<fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    fs::OpenOptions::new()
        .read(true)
        .custom_flags(O_DIRECT_FLAG)
        .open(path)
}

#[cfg(not(target_os = "linux"))]
fn open_o_direct(_path: &Path) -> io::Result<fs::File> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "O_DIRECT probe is only implemented on Linux",
    ))
}

fn check_o_direct(nvme_tier_dir: Option<&Path>) -> DoctorCheck {
    let Some(dir) = nvme_tier_dir else {
        return check(
            "o_direct_nvme_tier_dir",
            DoctorStatus::Warn,
            "no nvme_tier_dir configured (Tier Store O_DIRECT probe skipped)".to_owned(),
        );
    };
    match fs::metadata(dir) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => check(
            "o_direct_nvme_tier_dir",
            DoctorStatus::Warn,
            format!("nvme_tier_dir {} does not exist", dir.display()),
        ),
        Err(error) => check(
            "o_direct_nvme_tier_dir",
            DoctorStatus::Warn,
            format!("cannot stat nvme_tier_dir {}: {error}", dir.display()),
        ),
        Ok(metadata) if !metadata.is_dir() => check(
            "o_direct_nvme_tier_dir",
            DoctorStatus::Warn,
            format!("nvme_tier_dir {} is not a directory", dir.display()),
        ),
        Ok(_) => {
            let mut files: Vec<PathBuf> = fs::read_dir(dir)
                .map(|entries| {
                    entries
                        .flatten()
                        .map(|entry| entry.path())
                        .filter(|path| fs::metadata(path).is_ok_and(|metadata| metadata.is_file()))
                        .collect()
                })
                .unwrap_or_default();
            files.sort_by_key(|path| {
                path.file_name()
                    .map_or_else(String::new, |name| name.to_string_lossy().into_owned())
            });
            let Some(probe) = files.into_iter().next() else {
                return check(
                    "o_direct_nvme_tier_dir",
                    DoctorStatus::Warn,
                    "no regular file in nvme_tier_dir to probe (doctor creates no files)"
                        .to_owned(),
                );
            };
            let probe_name = probe.file_name().map_or_else(
                || probe.display().to_string(),
                |name| name.to_string_lossy().into_owned(),
            );
            match open_o_direct(&probe) {
                Ok(_file) => check(
                    "o_direct_nvme_tier_dir",
                    DoctorStatus::Pass,
                    format!("O_DIRECT open succeeded on existing file {probe_name}"),
                ),
                Err(error) => check(
                    "o_direct_nvme_tier_dir",
                    DoctorStatus::Warn,
                    format!("O_DIRECT probe on {probe_name} unsupported or failed: {error}"),
                ),
            }
        }
    }
}

/// Run every read-only host check and build a [`DoctorReport`].
///
/// All roots are injectable so tests can point the checks at fixture
/// trees: `sys_root` typically `/sys`, `dev_root` typically `/dev`, and
/// `opt_root` typically `/opt`. `proc_status` typically
/// `/proc/self/status`, `group_path` typically `/etc/group`, and
/// `path_dirs` is the split `PATH` used for the `podman`/`docker` probe.
/// The report is strictly read-only, creates no files, spawns no
/// subprocesses, and never panics on a non-AMD host.
#[must_use]
pub fn doctor(
    sys_root: &Path,
    dev_root: &Path,
    opt_root: &Path,
    proc_status: &Path,
    group_path: &Path,
    path_dirs: &[PathBuf],
    nvme_tier_dir: Option<&Path>,
) -> DoctorReport {
    let amd_card_path = discover_amd_card(sys_root);
    let amd_card = amd_card_path.as_ref().and_then(|path| {
        path.file_name()
            .map(|name| name.to_string_lossy().into_owned())
    });
    let amd_check = match &amd_card {
        Some(name) => check(
            "amd_gpu_card",
            DoctorStatus::Pass,
            format!("found AMD card {name} (vendor {AMD_VENDOR_ID})"),
        ),
        None => check(
            "amd_gpu_card",
            DoctorStatus::Fail,
            "no AMD DRM card found (vendor 0x1002)".to_owned(),
        ),
    };
    let checks = vec![
        amd_check,
        check_ttm_pages_limit(sys_root),
        check_present("dev_kfd", &dev_root.join("kfd"), "/dev/kfd exists"),
        check_render_devices(dev_root),
        check_user_groups(proc_status, group_path),
        check_present(
            "rocm_current",
            &opt_root.join("strixd").join("rocm").join("current"),
            "/opt/strixd/rocm/current exists",
        ),
        check_container_runtime(path_dirs),
        check_o_direct(nvme_tier_dir),
    ];
    let ok = checks
        .iter()
        .all(|entry| entry.status != DoctorStatus::Fail);
    DoctorReport {
        checks,
        ok,
        amd_card,
    }
}

/// One exact command in a [`SetupPlan`]: an argv array (never a shell
/// string) plus optional stdin content piped to the process.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetupCommand {
    pub argv: Vec<String>,
    pub description: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stdin: Option<String>,
}

/// An auditable, ordered list of host-setup commands. Building a plan
/// executes nothing; the CLI prints it and only runs it under `--apply`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetupPlan {
    pub commands: Vec<SetupCommand>,
}

/// Build the verified host-setup plan for `user` (the `$USER` value,
/// injected by the caller; an empty value becomes the `<user>` placeholder).
///
/// Only verified steps are planned: the `TTM` `pages_limit` `modprobe.d`
/// write, the `modprobe ttm` apply step, and the `render`/`video` group
/// addition. Distribution package-manager repository steps are omitted
/// deliberately (see `docs/NOTES.md`); no command is ever expressed as
/// `sh -c`.
#[must_use]
pub fn setup_plan(user: &str) -> SetupPlan {
    let user = if user.trim().is_empty() {
        "<user>"
    } else {
        user.trim()
    };
    SetupPlan {
        commands: vec![
            SetupCommand {
                argv: vec![
                    "tee".to_owned(),
                    "/etc/modprobe.d/strixd-ttm.conf".to_owned(),
                ],
                description: format!(
                    "Write /etc/modprobe.d/strixd-ttm.conf with \"options ttm pages_limit={EXPECTED_TTM_PAGES_LIMIT}\" (run tee with privileges to write /etc)"
                ),
                stdin: Some(MODPROBE_TTM_CONTENT.to_owned()),
            },
            SetupCommand {
                argv: vec!["modprobe".to_owned(), "ttm".to_owned()],
                description: "Apply the ttm module parameters (requires privileges; reboot may be required if ttm is already loaded)"
                    .to_owned(),
                stdin: None,
            },
            SetupCommand {
                argv: vec![
                    "usermod".to_owned(),
                    "-aG".to_owned(),
                    "render,video".to_owned(),
                    user.to_owned(),
                ],
                description: format!(
                    "Add {user} to the render and video groups (requires privileges)"
                ),
                stdin: None,
            },
        ],
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn parses_sysfs_integer_with_trailing_newline() {
        assert_eq!(parse_sysfs_u64("4294967296\n"), Some(4_294_967_296));
        assert_eq!(parse_sysfs_u64("not-a-number"), None);
    }

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    struct TestRoot {
        path: PathBuf,
    }

    impl TestRoot {
        fn new(tag: &str) -> Self {
            let nonce = COUNTER.fetch_add(1, Ordering::SeqCst);
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |duration| duration.as_nanos());
            let path = std::env::temp_dir().join(format!(
                "strixd-sysfs-m3-{tag}-{}-{nonce}-{nanos}",
                std::process::id()
            ));
            fs::create_dir_all(&path).expect("create fixture root");
            Self { path }
        }

        fn write(&self, relative: &str, content: &str) {
            let path = self.path.join(relative);
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent).expect("create fixture parent");
            }
            fs::write(&path, content).expect("write fixture file");
        }

        fn mkdir(&self, relative: &str) {
            fs::create_dir_all(self.path.join(relative)).expect("create fixture dir");
        }
    }

    impl Drop for TestRoot {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    fn write_amd_card(root: &TestRoot, prefix: &str, card: &str) {
        root.write(
            &format!("{prefix}class/drm/{card}/device/vendor"),
            "0x1002\n",
        );
        root.write(
            &format!("{prefix}class/drm/{card}/device/gpu_busy_percent"),
            "37\n",
        );
        root.write(
            &format!("{prefix}class/drm/{card}/device/mem_info_vram_total"),
            "68719476736\n",
        );
        root.write(
            &format!("{prefix}class/drm/{card}/device/mem_info_vram_used"),
            "1073741824\n",
        );
        root.write(
            &format!("{prefix}class/drm/{card}/device/mem_info_gtt_total"),
            "34359738368\n",
        );
        root.write(
            &format!("{prefix}class/drm/{card}/device/mem_info_gtt_used"),
            "536870912\n",
        );
        root.write(
            &format!("{prefix}class/drm/{card}/device/hwmon/hwmon1/temp1_label"),
            "edge\n",
        );
        root.write(
            &format!("{prefix}class/drm/{card}/device/hwmon/hwmon1/temp1_input"),
            "55000\n",
        );
        root.write(
            &format!("{prefix}class/drm/{card}/device/hwmon/hwmon1/temp2_label"),
            "junction\n",
        );
        root.write(
            &format!("{prefix}class/drm/{card}/device/hwmon/hwmon1/temp2_input"),
            "72000\n",
        );
        root.write(
            &format!("{prefix}class/drm/{card}/device/pp_dpm_sclk"),
            "800MHz\n2000MHz *\n",
        );
    }

    #[test]
    fn parses_active_sclk_from_starred_line_only() {
        assert_eq!(parse_active_sclk_mhz("800MHz\n2000MHz *\n"), Some(2000));
        assert_eq!(parse_active_sclk_mhz("0: 2000MHz *\n"), Some(2000));
        assert_eq!(parse_active_sclk_mhz("2000MHz\n"), None);
        assert_eq!(parse_active_sclk_mhz("garbage *\n"), None);
        assert_eq!(parse_active_sclk_mhz(""), None);
    }

    #[test]
    fn discovers_amd_card_skipping_nvidia_card0_and_connectors() {
        let root = TestRoot::new("discover");
        root.write("class/drm/card0/device/vendor", "0x10de\n");
        write_amd_card(&root, "", "card1");
        root.mkdir("class/drm/card1-DP-1");
        assert_eq!(
            discover_amd_card(&root.path).map(|path| path
                .file_name()
                .expect("card name")
                .to_string_lossy()
                .into_owned()),
            Some("card1".to_owned())
        );
    }

    #[test]
    fn discovers_first_amd_card_in_sorted_order() {
        let root = TestRoot::new("discover-order");
        write_amd_card(&root, "", "card2");
        write_amd_card(&root, "", "card1");
        let found = discover_amd_card(&root.path).expect("amd card");
        assert!(found.ends_with("card1"), "unexpected card: {found:?}");
    }

    #[test]
    fn telemetry_parses_all_fields_from_mock_sysfs() {
        let root = TestRoot::new("telemetry");
        write_amd_card(&root, "", "card1");
        let snapshot = TelemetryReader::new(&root.path).read();
        assert_eq!(snapshot.gpu_busy_percent, Some(37));
        assert_eq!(snapshot.vram_total_bytes, Some(68_719_476_736));
        assert_eq!(snapshot.vram_used_bytes, Some(1_073_741_824));
        assert_eq!(snapshot.gtt_total_bytes, Some(34_359_738_368));
        assert_eq!(snapshot.gtt_used_bytes, Some(536_870_912));
        assert_eq!(snapshot.edge_temp_millicelsius, Some(55_000));
        assert_eq!(snapshot.junction_temp_millicelsius, Some(72_000));
        assert_eq!(snapshot.sclk_mhz, Some(2000));
    }

    #[test]
    fn missing_files_yield_none_without_panic() {
        let root = TestRoot::new("missing");
        assert_eq!(read_telemetry(&root.path), TelemetrySnapshot::default());
        let absent = root.path.join("does-not-exist");
        assert_eq!(read_telemetry(&absent), TelemetrySnapshot::default());
        assert_eq!(discover_amd_card(&root.path), None);
    }

    #[test]
    fn garbage_files_yield_none_without_panic() {
        let root = TestRoot::new("garbage");
        root.write("class/drm/card1/device/vendor", "0x1002\n");
        root.write("class/drm/card1/device/gpu_busy_percent", "busy!\n");
        root.write("class/drm/card1/device/mem_info_vram_total", "lots\n");
        root.write("class/drm/card1/device/mem_info_vram_used", "-5\n");
        root.write("class/drm/card1/device/hwmon/hwmon0/temp1_label", "edge\n");
        root.write("class/drm/card1/device/hwmon/hwmon0/temp1_input", "hot\n");
        root.write("class/drm/card1/device/pp_dpm_sclk", "fast *\n");
        let snapshot = read_telemetry(&root.path);
        assert_eq!(snapshot.gpu_busy_percent, None);
        assert_eq!(snapshot.vram_total_bytes, None);
        assert_eq!(snapshot.vram_used_bytes, None);
        assert_eq!(snapshot.edge_temp_millicelsius, None);
        assert_eq!(snapshot.sclk_mhz, None);
    }

    struct DoctorFixture {
        root: TestRoot,
        sys: PathBuf,
        dev: PathBuf,
        opt: PathBuf,
        bin: PathBuf,
        nvme: PathBuf,
    }

    fn pass_fixture() -> DoctorFixture {
        let root = TestRoot::new("doctor-pass");
        write_amd_card(&root, "sys/", "card1");
        root.write(
            "sys/module/ttm/parameters/pages_limit",
            &format!("{EXPECTED_TTM_PAGES_LIMIT}\n"),
        );
        root.write("dev/kfd", "");
        root.write("dev/dri/renderD128", "");
        root.write("proc/self/status", "Name:\tstrixd\nGroups:\t1000 105 39 \n");
        root.write(
            "etc/group",
            "john:x:1000:\nrender:x:105:john\nvideo:x:39:john\n",
        );
        root.mkdir("opt/strixd/rocm/current");
        root.write("bin/podman", "#!/bin/sh\nexit 0\n");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(
                root.path.join("bin/podman"),
                fs::Permissions::from_mode(0o755),
            )
            .expect("chmod podman fixture");
        }
        root.write("nvme/probe.bin", "probe");
        DoctorFixture {
            sys: root.path.join("sys"),
            dev: root.path.join("dev"),
            opt: root.path.join("opt"),
            bin: root.path.join("bin"),
            nvme: root.path.join("nvme"),
            root,
        }
    }

    fn run_doctor(fixture: &DoctorFixture) -> DoctorReport {
        doctor(
            &fixture.sys,
            &fixture.dev,
            &fixture.opt,
            &fixture.root.path.join("proc/self/status"),
            &fixture.root.path.join("etc/group"),
            std::slice::from_ref(&fixture.bin),
            Some(&fixture.nvme),
        )
    }

    fn check_named<'a>(report: &'a DoctorReport, name: &str) -> &'a DoctorCheck {
        report
            .checks
            .iter()
            .find(|entry| entry.name == name)
            .unwrap_or_else(|| panic!("missing check {name}"))
    }

    #[test]
    fn doctor_all_pass_fixture_is_ok() {
        let fixture = pass_fixture();
        let report = run_doctor(&fixture);
        assert_eq!(report.amd_card.as_deref(), Some("card1"));
        assert!(report.ok, "checks: {:?}", report.checks);
        assert_eq!(report.checks.len(), 8);
        for entry in &report.checks {
            assert_eq!(
                entry.status,
                DoctorStatus::Pass,
                "{}: {}",
                entry.name,
                entry.detail
            );
        }
    }

    #[test]
    fn doctor_fails_without_kfd_and_render_devices() {
        let fixture = pass_fixture();
        fs::remove_file(fixture.dev.join("kfd")).expect("remove kfd fixture");
        fs::remove_dir_all(fixture.dev.join("dri")).expect("remove dri fixture");
        let report = run_doctor(&fixture);
        assert!(!report.ok);
        assert_eq!(check_named(&report, "dev_kfd").status, DoctorStatus::Fail);
        assert_eq!(
            check_named(&report, "dev_dri_render").status,
            DoctorStatus::Fail
        );
    }

    #[test]
    fn doctor_warns_below_expected_pages_limit_and_fails_when_missing_or_garbage() {
        let fixture = pass_fixture();
        fixture
            .root
            .write("sys/module/ttm/parameters/pages_limit", "1000\n");
        let report = run_doctor(&fixture);
        assert_eq!(
            check_named(&report, "ttm_pages_limit").status,
            DoctorStatus::Warn
        );
        assert!(report.ok, "a Warn must not fail the report");

        fixture
            .root
            .write("sys/module/ttm/parameters/pages_limit", "many\n");
        let report = run_doctor(&fixture);
        assert_eq!(
            check_named(&report, "ttm_pages_limit").status,
            DoctorStatus::Fail
        );

        fs::remove_file(fixture.sys.join("module/ttm/parameters/pages_limit"))
            .expect("remove pages_limit fixture");
        let report = run_doctor(&fixture);
        assert_eq!(
            check_named(&report, "ttm_pages_limit").status,
            DoctorStatus::Fail
        );
    }

    #[test]
    fn doctor_fails_without_amd_card() {
        let root = TestRoot::new("doctor-no-amd");
        root.mkdir("sys/class/drm/card0/device");
        root.write("sys/class/drm/card0/device/vendor", "0x10de\n");
        root.mkdir("dev/dri");
        root.write("proc/self/status", "Groups:\t1000 \n");
        root.write("etc/group", "john:x:1000:\n");
        let report = doctor(
            &root.path.join("sys"),
            &root.path.join("dev"),
            &root.path.join("opt"),
            &root.path.join("proc/self/status"),
            &root.path.join("etc/group"),
            &[],
            None,
        );
        assert_eq!(report.amd_card, None);
        assert!(!report.ok);
        assert_eq!(
            check_named(&report, "amd_gpu_card").status,
            DoctorStatus::Fail
        );
        assert_eq!(
            check_named(&report, "o_direct_nvme_tier_dir").status,
            DoctorStatus::Warn
        );
    }

    #[test]
    fn doctor_o_direct_warns_for_missing_or_empty_nvme_dir() {
        let fixture = pass_fixture();
        let missing = fixture.root.path.join("nvme-absent");
        let report = doctor(
            &fixture.sys,
            &fixture.dev,
            &fixture.opt,
            &fixture.root.path.join("proc/self/status"),
            &fixture.root.path.join("etc/group"),
            std::slice::from_ref(&fixture.bin),
            Some(&missing),
        );
        assert_eq!(
            check_named(&report, "o_direct_nvme_tier_dir").status,
            DoctorStatus::Warn
        );

        let empty = fixture.root.path.join("nvme-empty");
        fs::create_dir_all(&empty).expect("create empty nvme fixture");
        let report = doctor(
            &fixture.sys,
            &fixture.dev,
            &fixture.opt,
            &fixture.root.path.join("proc/self/status"),
            &fixture.root.path.join("etc/group"),
            std::slice::from_ref(&fixture.bin),
            Some(&empty),
        );
        assert_eq!(
            check_named(&report, "o_direct_nvme_tier_dir").status,
            DoctorStatus::Warn
        );
    }

    #[test]
    fn doctor_warns_without_executable_container_runtime() {
        let fixture = pass_fixture();
        // Remove the execute bit (and then the file) so no runtime qualifies.
        fs::remove_file(fixture.bin.join("podman")).expect("remove podman fixture");
        fixture.root.write("bin/docker", "not executable\n");
        let report = run_doctor(&fixture);
        assert_eq!(
            check_named(&report, "container_runtime").status,
            DoctorStatus::Warn
        );
    }

    #[test]
    fn groups_parsing_maps_gids_to_names() {
        assert_eq!(
            parse_status_group_gids("Name:\tx\nGroups:\t1000 105 39 \n"),
            vec![1000, 105, 39]
        );
        assert_eq!(parse_status_group_gids("Name:\tx\n"), Vec::<u64>::new());
        let root = TestRoot::new("groups");
        root.write("status", "Groups:\t1000 105 9999 \n");
        root.write("group", "john:x:1000:\nrender:x:105:john\n");
        assert_eq!(
            user_group_names(&root.path.join("status"), &root.path.join("group")),
            Some(vec!["john".to_owned(), "render".to_owned()])
        );
        assert_eq!(
            user_group_names(&root.path.join("absent"), &root.path.join("group")),
            None
        );
        // Primary group (Gid:) is included even when supplementary
        // Groups: omits it: Gid 105 = render, Groups 39 = video.
        assert_eq!(
            parse_status_primary_gid("Gid:\t105\t105\t105\t105\n"),
            Some(105)
        );
        root.write("status2", "Gid:\t105\t105\t105\t105\nGroups:\t39\n");
        root.write(
            "group2",
            "john:x:1000:\nrender:x:105:john\nvideo:x:39:john\n",
        );
        assert_eq!(
            user_group_names(&root.path.join("status2"), &root.path.join("group2")),
            Some(vec!["video".to_owned(), "render".to_owned()])
        );
    }

    #[test]
    fn setup_plan_is_exact_argv_without_shell() {
        let plan = setup_plan("alice");
        assert_eq!(plan.commands.len(), 3);
        assert_eq!(
            plan.commands[0].argv,
            vec![
                "tee".to_owned(),
                "/etc/modprobe.d/strixd-ttm.conf".to_owned()
            ]
        );
        assert_eq!(
            plan.commands[0].stdin.as_deref(),
            Some("options ttm pages_limit=29637704\n")
        );
        assert_eq!(
            plan.commands[1].argv,
            vec!["modprobe".to_owned(), "ttm".to_owned()]
        );
        assert_eq!(
            plan.commands[2].argv,
            vec![
                "usermod".to_owned(),
                "-aG".to_owned(),
                "render,video".to_owned(),
                "alice".to_owned()
            ]
        );
        for command in &plan.commands {
            assert!(!command.argv.iter().any(|arg| arg == "sh" || arg == "-c"));
            assert_ne!(command.description, "");
        }
        let anonymous = setup_plan("");
        assert_eq!(anonymous.commands[2].argv[3], "<user>");
    }
}
