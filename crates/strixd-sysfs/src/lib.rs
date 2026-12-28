pub mod guard;
mod perms;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

pub use perms::{
    PERMISSION_TABLE, PermAudit, PermAuditEntry, PermEntry, PermFixOutcome, PermIdentity, PermKind,
    PermOwner, audit_permissions, fix_permissions, parse_effective_uid, permission_check,
};

/// PCI vendor ID of an AMD graphics device, as printed in `device/vendor`.
pub const AMD_VENDOR_ID: &str = "0x1002";

/// `TTM` `pages_limit` value required by `libosmos` on Strix Halo hosts.
pub const EXPECTED_TTM_PAGES_LIMIT: u64 = 29_637_704;

/// Content written to `/etc/modprobe.d/strixd-ttm.conf` by the setup plan.
pub const MODPROBE_TTM_CONTENT: &str = "options ttm pages_limit=29637704\n";

/// Trusted absolute program paths used by [`setup_plan`] (issue
/// #269): commands never resolve through the caller's `PATH`.
pub const SETUP_TEE_PROGRAM: &str = "/usr/bin/tee";
/// Trusted absolute `modprobe` path used by [`setup_plan`].
pub const SETUP_MODPROBE_PROGRAM: &str = "/usr/sbin/modprobe";
/// Trusted absolute `usermod` path used by [`setup_plan`].
pub const SETUP_USERMOD_PROGRAM: &str = "/usr/sbin/usermod";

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

/// Strips an ASCII case-insensitive `MHz` suffix from a clock token.
fn strip_mhz_suffix(token: &str) -> Option<&str> {
    let prefix_len = token.len().checked_sub(3)?;
    let prefix = token.get(..prefix_len)?;
    let suffix = token.get(prefix_len..)?;
    suffix.eq_ignore_ascii_case("mhz").then_some(prefix)
}

/// Parse the active (`*`-marked) core clock, in `MHz`, from `pp_dpm_sclk` content.
///
/// Lines look like `2000MHz *` (the `*` marks the active level); the kernel
/// on Strix Halo also reports `Mhz` casing (`2: 2900Mhz *`), so the suffix is
/// matched ASCII case-insensitively. Returns `None` when no starred line
/// exists or its clock token is not numeric.
#[must_use]
pub fn parse_active_sclk_mhz(content: &str) -> Option<u64> {
    for line in content.lines() {
        if !line.contains('*') {
            continue;
        }
        for token in line.split_whitespace() {
            let token = token.trim_matches('*');
            if let Some(number) = strip_mhz_suffix(token) {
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

/// Maps an AMD PCI device id (the `device/device` sysfs attribute)
/// to its RDNA 3.5 gfx target. Mirrors the sibling runner PCI table:
/// Strix Point / Gorgon Point 0x150e is gfx1150; Strix Halo / Gorgon
/// Halo 0x1586-0x1588 are gfx1151. Any other id yields `None` (no
/// architecture claim).
#[must_use]
fn gfx_target_for_pci_id(raw: &str) -> Option<&'static str> {
    let normalized = raw.trim().to_ascii_lowercase();
    let id = normalized.rsplit(':').next().unwrap_or(&normalized);
    match id {
        "0x150e" | "150e" => Some("gfx1150"),
        "0x1586" | "0x1587" | "0x1588" | "1586" | "1587" | "1588" => Some("gfx1151"),
        _ => None,
    }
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

/// Live GPU memory pair `(used_bytes, total_bytes)` from a
/// telemetry snapshot (S-32): the GTT pair wins (Strix Halo
/// unified memory), falling back to the VRAM pair. `None` when
/// neither pair is complete — callers must treat that as
/// "unknown", never as zero usage.
#[must_use]
pub fn live_used_total(snapshot: &TelemetrySnapshot) -> Option<(u64, u64)> {
    match (snapshot.gtt_used_bytes, snapshot.gtt_total_bytes) {
        (Some(used), Some(total)) => Some((used, total)),
        _ => match (snapshot.vram_used_bytes, snapshot.vram_total_bytes) {
            (Some(used), Some(total)) => Some((used, total)),
            _ => None,
        },
    }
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

/// Bytes in one gibibyte (`1024^3`).
pub const GIB_BYTES: u64 = 1024 * 1024 * 1024;

/// Finite `cgroup` v2 limits are below this bound; `memory.max`
/// values at or above it are the kernel's unlimited sentinel
/// (mirrors Hal0's `_CGROUP_UNLIMITED_BYTES = 2**60`).
const CGROUP_UNLIMITED_BYTES: u64 = 1 << 60;

/// Host unified-memory counters read live from `/proc` + `sysfs`
/// (S-02). Every field is best-effort: a missing, unreadable, or
/// garbage counter is `None` (**unknown**), never `Some(0)` and
/// never a default presented as fact.
///
/// `gtt_total_bytes` / `vram_total_bytes` are carried for doctor
/// and telemetry diagnosis only. On `UMA` hosts (Strix Halo) they
/// overlap host RAM — the `GTT` window and any `VRAM` carve-out
/// are views of the same system memory — so they are **never summed
/// with RAM and never folded into** [`HostMemory::live_pool_bytes`]
/// or [`HostMemory::host_ram_gib`]; doing so would double-count.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostMemory {
    /// `MemTotal` from `/proc/meminfo`, in bytes (inside an `LXC`
    /// guest `lxcfs` reports the guest limit here).
    pub mem_total_bytes: Option<u64>,
    /// Tightest finite `cgroup` v2 `memory.max` on this process's
    /// chain, in bytes. `None` means no finite limit was found
    /// (`max`, missing, unreadable, and sentinel values alike).
    pub cgroup_limit_bytes: Option<u64>,
    /// `mem_info_gtt_total` from the AMD card, when present.
    pub gtt_total_bytes: Option<u64>,
    /// `mem_info_vram_total` from the AMD card, when present.
    pub vram_total_bytes: Option<u64>,
    /// `MemFree` from `/proc/meminfo`, in bytes (MB-08 host guard).
    #[serde(default)]
    pub mem_free_bytes: Option<u64>,
    /// `MemAvailable` from `/proc/meminfo`, in bytes (MB-08 host guard).
    #[serde(default)]
    pub mem_available_bytes: Option<u64>,
    /// `CmaFree` from `/proc/meminfo`, in bytes (MB-08 host guard).
    #[serde(default)]
    pub cma_free_bytes: Option<u64>,
    /// Free blocks of order >= 9 from `/proc/buddyinfo`, in bytes
    /// (`2 MiB` each with `4 KiB` base pages; MB-08 host guard).
    #[serde(default)]
    pub order9_free_bytes: Option<u64>,
}

impl HostMemory {
    /// Host RAM in bytes: `MemTotal`. Deliberately **not**
    /// `cgroup`-capped — `min_host_ram_gib` is a host-size
    /// requirement, while a tighter `cgroup` limit is enforced
    /// separately through [`HostMemory::live_pool_bytes`]. `None`
    /// when `MemTotal` is unknown (never inferred from
    /// `GTT`/`VRAM` counters).
    #[must_use]
    pub fn host_ram_bytes(&self) -> Option<u64> {
        self.mem_total_bytes.filter(|value| *value > 0)
    }

    /// Host RAM in whole `GiB` for `min_host_ram_gib` comparisons;
    /// see [`host_ram_gib_from_bytes`] for the conversion rule.
    /// `None` when `MemTotal` is unknown **or below one whole
    /// `GiB`**: a sub-`GiB` counter yields no honest integer host
    /// size, so the minimum check treats it as unknown (the
    /// exact sub-`GiB` bytes still count toward
    /// [`HostMemory::live_pool_bytes`]).
    #[must_use]
    pub fn host_ram_gib(&self) -> Option<u64> {
        self.host_ram_bytes()
            .map(host_ram_gib_from_bytes)
            .filter(|gib| *gib > 0)
    }

    /// GPU-usable free host bytes: `MemFree - CmaFree`, saturating at
    /// zero. A missing `CmaFree` counts as zero; missing `MemFree` is
    /// unknown (`None`). `MemAvailable` is deliberately not used here
    /// because it includes page cache and CMA that GPU allocations cannot
    /// use (MB-08).
    #[must_use]
    pub fn gpu_usable_free_bytes(&self) -> Option<u64> {
        self.mem_free_bytes
            .map(|free| free.saturating_sub(self.cma_free_bytes.unwrap_or(0)))
    }

    /// `MemAvailable - CmaFree` in bytes, saturating at zero (advisory
    /// companion to [`Self::gpu_usable_free_bytes`]).
    #[must_use]
    pub fn mem_available_minus_cma_bytes(&self) -> Option<u64> {
        self.mem_available_bytes
            .map(|available| available.saturating_sub(self.cma_free_bytes.unwrap_or(0)))
    }

    /// Conservative effective pool: `min(MemTotal, finite cgroup
    /// limit)`, whichever of the two are known. `None` only when
    /// both are unknown. `GTT`/`VRAM` totals never contribute
    /// (see the type docs — the `UMA` double-count trap).
    #[must_use]
    pub fn live_pool_bytes(&self) -> Option<u64> {
        let finite_cgroup = self
            .cgroup_limit_bytes
            .filter(|value| *value > 0 && *value < CGROUP_UNLIMITED_BYTES);
        match (self.host_ram_bytes(), finite_cgroup) {
            (Some(mem_total), Some(cgroup)) => Some(mem_total.min(cgroup)),
            (Some(mem_total), None) => Some(mem_total),
            (None, Some(cgroup)) => Some(cgroup),
            (None, None) => None,
        }
    }
}

/// Whole-`GiB` host size for `min_host_ram_gib` comparisons.
///
/// `min_host_ram_gib` declares a **marketed** host size (32/64/128
/// `GiB` machines), but `MemTotal` never equals it: kernel and
/// firmware carve-outs (“OS colonization”) typically leave
/// 97–98% of marketed RAM visible (this host class reports
/// 65519320 kB ≈ 62.48 `GiB`, 2.4% below 64). A byte count
/// within **3%** below a power-of-two `GiB` boundary
/// (4…1024 `GiB`) therefore reads as that marketed size; any
/// other size is the exact **floor** (`bytes / GiB`, no upward
/// rounding). The 3% band is deliberately narrow: the original
/// 8% band admitted a 64-minimum recipe on a true 63 `GiB` host
/// (whose colonized `MemTotal` is ~61.5 `GiB`, 3.9% below 64 —
/// below this band, so it floors to 61 and is refused), while a
/// true marketed 64 `GiB` host (~62.5 `GiB` visible) still reads
/// as 64. Colonization varies by kernel/BIOS, so a `MemTotal`
/// landing inside the band is indistinguishable from a
/// marketed-size host minus carve-outs — doctor surfaces the
/// sampled `MemTotal` bytes alongside this figure so operators
/// always see the truth. This conversion is used **only** for
/// the integer `min_host_ram_gib` check — the live-pool ceiling
/// always uses exact bytes.
#[must_use]
pub fn host_ram_gib_from_bytes(bytes: u64) -> u64 {
    if bytes == 0 {
        return 0;
    }
    for marketed_gib in [4_u64, 8, 16, 32, 64, 128, 256, 512, 1024] {
        let marketed_bytes = marketed_gib * GIB_BYTES;
        let threshold = marketed_bytes - (marketed_bytes * 3 / 100);
        if bytes < marketed_bytes && bytes >= threshold {
            return marketed_gib;
        }
    }
    bytes / GIB_BYTES
}

/// Parse `MemTotal` (in `kB`, `1024` bytes each) from
/// `/proc/meminfo` content into bytes.
#[must_use]
pub fn parse_meminfo_mem_total_bytes(content: &str) -> Option<u64> {
    for line in content.lines() {
        if let Some(rest) = line.strip_prefix("MemTotal:") {
            let kib: u64 = rest.split_whitespace().next()?.parse().ok()?;
            if kib == 0 {
                return None;
            }
            return kib.checked_mul(1024);
        }
    }
    None
}

/// Parse one `cgroup` v2 `memory.max` file body: `"max"` (and
/// empty, garbage, and `>= 2^60` sentinel values) mean no finite
/// limit and yield `None`; a positive decimal yields its bytes.
#[must_use]
pub fn parse_cgroup_memory_max(content: &str) -> Option<u64> {
    let text = content.trim();
    if text.is_empty() || text == "max" {
        return None;
    }
    let value: u64 = text.parse().ok()?;
    if value == 0 || value >= CGROUP_UNLIMITED_BYTES {
        return None;
    }
    Some(value)
}

/// The v2 (`0::`) cgroup path from `/proc/self/cgroup` content.
fn parse_v2_cgroup_path(content: &str) -> Option<String> {
    for line in content.lines() {
        let mut parts = line.splitn(3, ':');
        let (hierarchy, controllers, path) = (parts.next(), parts.next(), parts.next());
        if hierarchy == Some("0") && controllers == Some("") {
            return path.map(ToOwned::to_owned);
        }
    }
    None
}

/// Tightest finite `cgroup` v2 `memory.max` on this process's
/// chain under `cgroup_root` (normally `/sys/fs/cgroup`).
///
/// Walks from the process's own cgroup (read from
/// `proc_cgroup`, normally `/proc/self/cgroup`) up to the root,
/// because a limit often sits on a slice rather than the leaf.
/// Missing files are skipped (the root cgroup may expose no
/// `memory.max` at all). `.`/`..`/empty path components are
/// dropped, so a path read from `/proc` can never point outside
/// `cgroup_root`. With no readable v2 listing only the root
/// file is read. `None` means nothing on the chain limits
/// memory. Never panics.
#[must_use]
pub fn cgroup_limit_bytes(cgroup_root: &Path, proc_cgroup: &Path) -> Option<u64> {
    let cgroup_path = fs::read_to_string(proc_cgroup)
        .ok()
        .and_then(|content| parse_v2_cgroup_path(&content))
        .unwrap_or_default();
    let parts: Vec<&str> = cgroup_path
        .split('/')
        .filter(|part| !part.is_empty() && *part != "." && *part != "..")
        .collect();
    let mut tightest: Option<u64> = None;
    for depth in (0..=parts.len()).rev() {
        let mut dir = cgroup_root.to_path_buf();
        for part in &parts[..depth] {
            dir.push(part);
        }
        if let Ok(content) = fs::read_to_string(dir.join("memory.max"))
            && let Some(value) = parse_cgroup_memory_max(&content)
        {
            tightest = Some(tightest.map_or(value, |current| current.min(value)));
        }
    }
    tightest
}

/// Read [`HostMemory`] from `sys_root` (normally `/sys`, for the
/// `cgroup` tree at `fs/cgroup` and the AMD card) and `proc_root`
/// (normally `/proc`, for `meminfo` and `self/cgroup`). Tests
/// inject fixture trees. Best-effort per counter; never panics,
/// including on a non-AMD host (the `GTT`/`VRAM` fields are then
/// `None` while `MemTotal` still reads).
#[must_use]
pub fn read_host_memory(sys_root: &Path, proc_root: &Path) -> HostMemory {
    let meminfo = fs::read_to_string(proc_root.join("meminfo")).ok();
    let guard_counters = meminfo
        .as_deref()
        .map(guard::parse_meminfo_guard_counters)
        .unwrap_or_default();
    let mem_total_bytes = meminfo
        .as_deref()
        .and_then(parse_meminfo_mem_total_bytes)
        .filter(|value| *value > 0)
        .or_else(|| guard_counters.mem_total_bytes.filter(|value| *value > 0));
    let order9_free_bytes = fs::read_to_string(proc_root.join("buddyinfo"))
        .ok()
        .and_then(|content| guard::parse_buddyinfo_order9_bytes(&content));
    let cgroup_limit = cgroup_limit_bytes(
        &sys_root.join("fs").join("cgroup"),
        &proc_root.join("self").join("cgroup"),
    );
    let telemetry = read_telemetry(sys_root);
    HostMemory {
        mem_total_bytes,
        cgroup_limit_bytes: cgroup_limit,
        gtt_total_bytes: telemetry.gtt_total_bytes.filter(|value| *value > 0),
        vram_total_bytes: telemetry.vram_total_bytes.filter(|value| *value > 0),
        mem_free_bytes: guard_counters.mem_free_bytes,
        mem_available_bytes: guard_counters.mem_available_bytes,
        cma_free_bytes: guard_counters.cma_free_bytes,
        order9_free_bytes,
    }
}

/// Injectable host-memory reader bound to `sysfs`/`proc` roots.
///
/// `HostMemoryReader::live()` reads the real host; tests pass
/// fixture directories instead.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostMemoryReader {
    pub sys_root: PathBuf,
    pub proc_root: PathBuf,
}

impl HostMemoryReader {
    #[must_use]
    pub fn new(sys_root: impl Into<PathBuf>, proc_root: impl Into<PathBuf>) -> Self {
        Self {
            sys_root: sys_root.into(),
            proc_root: proc_root.into(),
        }
    }

    /// Reader for the live host (`/sys` + `/proc`).
    #[must_use]
    pub fn live() -> Self {
        Self::new("/sys", "/proc")
    }

    /// Read the current [`HostMemory`] from the configured roots.
    #[must_use]
    pub fn read(&self) -> HostMemory {
        read_host_memory(&self.sys_root, &self.proc_root)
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

/// Severity of a doctor check (S-18): derived from the check
/// status, with `Critical` reserved for the two findings that
/// mean the host fundamentally cannot run Runners on the AMD
/// GPU — no AMD card, or no `/dev/kfd`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DoctorSeverity {
    Ok,
    Warn,
    Fail,
    Critical,
}

impl DoctorSeverity {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Warn => "warn",
            Self::Fail => "fail",
            Self::Critical => "critical",
        }
    }
}

/// How directly a doctor check observed what it claims (S-18,
/// after Hal0's rule: `high` only for an unconditional direct
/// probe performed this run). `High` means the path was read,
/// statted, listed, or opened this run and the claim rests on
/// that observation (including an error observed from the exact
/// path attempted). `Medium` means the claim is inferred from
/// an absence (a counter file that could not be read, a `PATH`
/// walk that found nothing, an empty probe directory). `Low`
/// is reserved for claims with no usable observation at all.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DoctorConfidence {
    High,
    Medium,
    Low,
}

impl DoctorConfidence {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::High => "high",
            Self::Medium => "medium",
            Self::Low => "low",
        }
    }
}

/// One actionable step attached to a doctor check (S-18). The
/// `command`, when present, is a display-only shell-quoted
/// rendering of the exact argv array (see the `setup_plan`
/// precedent) — doctor never executes it. `stdin`, when
/// present, is the input that command requires (mirroring
/// `SetupCommand::stdin`, e.g. the `ttm` modprobe content fed
/// to `tee`), displayed alongside the command so an operator
/// sees the full step; serialized only when present and
/// defaulted on decode for older payloads. Label-only steps
/// deliberately carry no command: distribution package steps
/// are omitted rather than invented (see `docs/NOTES.md`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FixStep {
    pub id: String,
    pub label: String,
    pub command: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stdin: Option<String>,
}

/// Step ids shared with [`setup_plan`] (same order): the `tee`
/// write of the `ttm` modprobe configuration.
pub const SETUP_STEP_TTM_CONF: &str = "ttm-modprobe-conf";
/// Step id shared with [`setup_plan`]: applying the `ttm`
/// module parameters via `modprobe`.
pub const SETUP_STEP_TTM_APPLY: &str = "ttm-modprobe-apply";
/// Step id shared with [`setup_plan`]: adding the user to the
/// `render` and `video` groups.
pub const SETUP_STEP_USER_GROUPS: &str = "usermod-render-video";

/// A single named doctor check with a machine-readable status
/// and a diagnosis shape (S-18, serde-additive over the legacy
/// `name`/`status`/`detail` fields, which are unchanged).
///
/// `id` is a stable `snake_case` identifier, frozen forever once
/// shipped (snapshot-pinned in tests); today it equals `name`
/// for every check, but the fields are separate so a display
/// rename can never break consumers keyed on `id`. `severity`
/// is derived from `status` (see [`DoctorSeverity`]);
/// `confidence` records how directly the check observed its
/// claim (see [`DoctorConfidence`]); `evidence` lists the paths
/// read and values observed this run; `next_steps` is empty for
/// `Pass` checks and for findings with no honest fix step;
/// `fixable` is `true` exactly when a next step carries a
/// command. Ids are stored as owned `String`s so the report
/// round-trips through serde from owned buffers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DoctorCheck {
    pub name: String,
    pub id: String,
    pub status: DoctorStatus,
    pub severity: DoctorSeverity,
    pub confidence: DoctorConfidence,
    pub detail: String,
    pub evidence: Vec<String>,
    pub next_steps: Vec<FixStep>,
    pub fixable: bool,
}

impl DoctorCheck {
    /// The CLI-side context-envelope check (S-36): joins the
    /// configured catalog's Recipe×Tune pairings against the
    /// host Memory Budget envelope. Advisory only — never
    /// `Fail`: over-envelope and missing-assumption findings
    /// are `Warn` (the load proceeds; see core
    /// `assess_context_envelope`). `worst` is the most severe
    /// finding across pairings, pre-rendered by the caller
    /// (sysfs stays dependency-free of core types). An
    /// unchecked catalog (not configured, or unreadable) is a
    /// distinct `Pass` with low confidence — it must not claim
    /// pairings were assessed when none were.
    #[must_use]
    pub fn context_envelope(worst: Option<String>, checked: bool, envelope_bytes: u64) -> Self {
        let evidence = vec![format!(
            "memory budget envelope {envelope_bytes} bytes (allocatable)"
        )];
        match (worst, checked) {
            (Some(detail), _) => diagnosed(
                "context_envelope",
                DoctorStatus::Warn,
                DoctorConfidence::Medium,
                detail.clone(),
                {
                    let mut evidence = evidence;
                    evidence.push(detail);
                    evidence
                },
                vec![fix_step(
                    "review-context-envelope",
                    "Review the recipe context_assumption / tune context_length \
                     against the envelope, then re-run doctor (advisory only; \
                     loads are not refused)",
                    None,
                )],
            ),
            (None, true) => diagnosed(
                "context_envelope",
                DoctorStatus::Pass,
                DoctorConfidence::High,
                "catalog context assumptions fit the memory budget envelope".to_string(),
                evidence,
                Vec::new(),
            ),
            (None, false) => diagnosed(
                "context_envelope",
                DoctorStatus::Pass,
                DoctorConfidence::Low,
                "no catalog checked (not configured or unreadable); \
                 context-envelope fit not assessed"
                    .to_string(),
                evidence,
                Vec::new(),
            ),
        }
    }

    /// The CLI-side `config` check (S-18): a corrupt existing
    /// config file becomes a full diagnosis (`Fail`/`fail`,
    /// `high` confidence — the parse error was observed this
    /// run, and its text carries the config path), replacing
    /// the defaults the CLI then runs with.
    #[must_use]
    pub fn config_error(detail: String) -> Self {
        diagnosed(
            "config",
            DoctorStatus::Fail,
            DoctorConfidence::High,
            detail.clone(),
            vec![detail],
            vec![fix_step(
                "fix-config",
                "Fix the strixd config file, then re-run doctor",
                None,
            )],
        )
    }

    /// The CLI-side store schema check (S-42): surfaces the
    /// on-disk Tier Store schema version against this binary's
    /// embedded schema and upgrade floor. A database NEWER than
    /// the binary fails (downgrade consequence: the schema stays
    /// up, the old binary refuses to serve it); an older database
    /// warns (next `serve` snapshots then migrates it); no
    /// database yet and an exact match pass.
    #[must_use]
    pub fn schema_version(applied: Option<u32>, embedded: u32, floor: u32) -> Self {
        let evidence = |applied: Option<u32>| match applied {
            Some(version) => vec![
                format!("store schema version {version}"),
                format!("embedded schema version {embedded}"),
                format!("minimum supported schema version {floor}"),
            ],
            None => vec![
                "no store database file found".to_string(),
                format!("embedded schema version {embedded}"),
                format!("minimum supported schema version {floor}"),
            ],
        };
        match applied {
            None => diagnosed(
                "schema_version",
                DoctorStatus::Pass,
                DoctorConfidence::High,
                format!(
                    "no store database yet; embedded schema v{embedded} (floor \
                     v{floor}) applies on first serve"
                ),
                evidence(None),
                Vec::new(),
            ),
            Some(version) if version < floor => diagnosed(
                "schema_version",
                DoctorStatus::Fail,
                DoctorConfidence::High,
                format!(
                    "store schema v{version} is below the minimum supported \
                     v{floor}; this binary cannot open it"
                ),
                evidence(applied),
                vec![fix_step(
                    "upgrade-strixd",
                    "Upgrade strixd to a release that can migrate this store, \
                     then re-run doctor",
                    None,
                )],
            ),
            Some(version) if version > embedded => {
                let label = format!("Run a strixd release with embedded schema >= v{version}");
                diagnosed(
                    "schema_version",
                    DoctorStatus::Fail,
                    DoctorConfidence::High,
                    format!(
                        "store schema v{version} is newer than this binary \
                         (embedded v{embedded}): the schema stays up on \
                         downgrade, so this binary refuses to serve it"
                    ),
                    evidence(applied),
                    vec![fix_step("upgrade-strixd", &label, None)],
                )
            }
            Some(version) if version < embedded => diagnosed(
                "schema_version",
                DoctorStatus::Warn,
                DoctorConfidence::High,
                format!(
                    "store schema v{version} will be snapshot-backed and \
                     migrated to v{embedded} on next serve (floor v{floor})"
                ),
                evidence(applied),
                Vec::new(),
            ),
            Some(version) => diagnosed(
                "schema_version",
                DoctorStatus::Pass,
                DoctorConfidence::High,
                format!(
                    "store schema v{version} matches embedded v{embedded} \
                     (floor v{floor})"
                ),
                evidence(applied),
                Vec::new(),
            ),
        }
    }

    /// The CLI-side store schema check when the existing database
    /// cannot be read (S-42): a `Fail` with the read error as
    /// evidence, never a silent pass.
    #[must_use]
    pub fn schema_version_unreadable(detail: String, embedded: u32, floor: u32) -> Self {
        diagnosed(
            "schema_version",
            DoctorStatus::Fail,
            DoctorConfidence::High,
            format!(
                "cannot read store schema version (embedded v{embedded}, \
                 floor v{floor}): {detail}"
            ),
            vec![
                detail,
                format!("embedded schema version {embedded}"),
                format!("minimum supported schema version {floor}"),
            ],
            vec![fix_step(
                "check-store-path",
                "Check the store database path and permissions, then re-run doctor",
                None,
            )],
        )
    }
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

/// Map a check outcome to its severity (S-18): `Pass` → `ok`,
/// `Warn` → `warn`, `Fail` → `fail`, except the two critical
/// findings — no AMD card (`amd_gpu_card`) and no `/dev/kfd`
/// (`dev_kfd`) — which are `critical`.
fn severity_for(id: &str, status: DoctorStatus) -> DoctorSeverity {
    match status {
        DoctorStatus::Pass => DoctorSeverity::Ok,
        DoctorStatus::Warn => DoctorSeverity::Warn,
        DoctorStatus::Fail if matches!(id, "amd_gpu_card" | "dev_kfd") => DoctorSeverity::Critical,
        DoctorStatus::Fail => DoctorSeverity::Fail,
    }
}

fn fix_step(id: &str, label: &str, command: Option<String>) -> FixStep {
    FixStep {
        id: id.to_owned(),
        label: label.to_owned(),
        command,
        stdin: None,
    }
}

/// Quote one argv element for display: bare when it consists
/// only of shell-safe characters, single-quoted otherwise
/// (POSIX style, embedded quotes escaped). Display only —
/// doctor never executes the rendered string.
fn shell_quote_arg(arg: &str) -> String {
    let bare = !arg.is_empty()
        && arg.bytes().all(|byte| {
            byte.is_ascii_alphanumeric()
                || matches!(
                    byte,
                    b'_' | b'-' | b'.' | b'/' | b':' | b',' | b'=' | b'+' | b'%' | b'@'
                )
        });
    if bare {
        arg.to_owned()
    } else if arg.is_empty() {
        "''".to_owned()
    } else {
        format!("'{}'", arg.replace('\'', "'\\''"))
    }
}

fn shell_join(argv: &[&str]) -> String {
    argv.iter()
        .map(|arg| shell_quote_arg(arg))
        .collect::<Vec<_>>()
        .join(" ")
}

/// Build a check with every diagnosis field set explicitly at
/// the call site (no lazy defaults): severity is derived from
/// the frozen id + status, `fixable` from whether any step
/// carries a command.
fn diagnosed(
    id: &'static str,
    status: DoctorStatus,
    confidence: DoctorConfidence,
    detail: String,
    evidence: Vec<String>,
    next_steps: Vec<FixStep>,
) -> DoctorCheck {
    let fixable = next_steps.iter().any(|step| step.command.is_some());
    DoctorCheck {
        name: id.to_owned(),
        id: id.to_owned(),
        status,
        severity: severity_for(id, status),
        confidence,
        detail,
        evidence,
        next_steps,
        fixable,
    }
}

/// The `setup_plan` `ttm` steps (ids in plan order; commands
/// rendered from the same argv arrays `setup_plan` builds).
fn ttm_fix_steps() -> Vec<FixStep> {
    // The `tee` step must carry the stdin `setup_plan` feeds it:
    // displayed alone, `tee <file>` just waits for input.
    let mut ttm_conf = fix_step(
        SETUP_STEP_TTM_CONF,
        "Write /etc/modprobe.d/strixd-ttm.conf with \"options ttm pages_limit=29637704\" (run tee with privileges to write /etc)",
        Some(shell_join(&[
            SETUP_TEE_PROGRAM,
            "/etc/modprobe.d/strixd-ttm.conf",
        ])),
    );
    ttm_conf.stdin = Some(MODPROBE_TTM_CONTENT.to_owned());
    vec![
        ttm_conf,
        fix_step(
            SETUP_STEP_TTM_APPLY,
            "Apply the ttm module parameters (requires privileges; reboot may be required if ttm is already loaded)",
            Some(shell_join(&[SETUP_MODPROBE_PROGRAM, "ttm"])),
        ),
    ]
}

/// The `setup_plan` group-addition step. The argv keeps the
/// `<user>` placeholder `setup_plan` uses for an unknown user:
/// doctor runs in the sysfs crate and does not know the CLI
/// `$USER`, so the placeholder is shown verbatim.
fn user_group_fix_steps() -> Vec<FixStep> {
    vec![fix_step(
        SETUP_STEP_USER_GROUPS,
        "Add <user> to the render and video groups (requires privileges)",
        Some(shell_join(&[
            SETUP_USERMOD_PROGRAM,
            "-aG",
            "render,video",
            "<user>",
        ])),
    )]
}

/// Label-only step for a missing AMD driver path: no command is
/// invented for distribution package managers (M3 precedent).
fn install_amdgpu_step() -> FixStep {
    fix_step(
        "install-amdgpu-driver",
        "Install the AMDGPU driver for the AMD GPU and reboot if required; no command provided (distribution package steps are omitted deliberately \u{2014} see docs/NOTES.md)",
        None,
    )
}

fn is_char_device(metadata: &fs::Metadata) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileTypeExt;
        metadata.file_type().is_char_device()
    }
    #[cfg(not(unix))]
    {
        !metadata.is_file() && !metadata.is_dir()
    }
}

fn mode_octal(metadata: &fs::Metadata) -> String {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        format!("{:#o}", metadata.mode())
    }
    #[cfg(not(unix))]
    {
        format!("{:?}", metadata.file_type())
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
        Err(error) if error.kind() == io::ErrorKind::NotFound => diagnosed(
            "ttm_pages_limit",
            DoctorStatus::Fail,
            DoctorConfidence::High,
            format!(
                "missing {} (TTM module parameter not present)",
                path.display()
            ),
            vec![format!("stat {} failed: {error}", path.display())],
            ttm_fix_steps(),
        ),
        Err(error) => diagnosed(
            "ttm_pages_limit",
            DoctorStatus::Fail,
            DoctorConfidence::High,
            format!("cannot stat {}: {error}", path.display()),
            vec![format!("stat {} failed: {error}", path.display())],
            ttm_fix_steps(),
        ),
        Ok(_) => match read_u64(&path) {
            Some(value) if value >= EXPECTED_TTM_PAGES_LIMIT => diagnosed(
                "ttm_pages_limit",
                DoctorStatus::Pass,
                DoctorConfidence::High,
                format!("pages_limit={value} meets expected {EXPECTED_TTM_PAGES_LIMIT}"),
                vec![format!("{} = {value}", path.display())],
                Vec::new(),
            ),
            Some(value) => diagnosed(
                "ttm_pages_limit",
                DoctorStatus::Warn,
                DoctorConfidence::High,
                format!("pages_limit={value} is below expected {EXPECTED_TTM_PAGES_LIMIT}"),
                vec![format!("{} = {value}", path.display())],
                ttm_fix_steps(),
            ),
            None => diagnosed(
                "ttm_pages_limit",
                DoctorStatus::Fail,
                DoctorConfidence::High,
                format!("{} is not a numeric pages_limit value", path.display()),
                vec![format!(
                    "{} is not a numeric pages_limit value",
                    path.display()
                )],
                ttm_fix_steps(),
            ),
        },
    }
}

/// First `host_memory` Warn evidence line: the measured
/// sub-`GiB` `MemTotal` when it read, else the unread path.
fn host_memory_meminfo_evidence(host: &HostMemory, meminfo: &Path) -> String {
    match host.mem_total_bytes.filter(|value| *value > 0) {
        Some(mem_total) => format!("MemTotal {mem_total} bytes (from {})", meminfo.display()),
        None => format!(
            "{} unreadable or missing (MemTotal unknown)",
            meminfo.display()
        ),
    }
}

/// S-02 doctor check: the host-memory counters behind the
/// effective `Memory Budget` ceiling, reshaped as a diagnosis
/// by S-18 (evidence names the counters read — on `Warn`, the
/// measured sub-`GiB` `MemTotal` or the unread `meminfo` path —
/// and a label-only next step when
/// the ceiling is capped by a known live pool). Unknown host
/// RAM (`Warn`, never `Fail`)
/// skips `min_host_ram_gib` enforcement — never a silent 0 —
/// and the detail says what the ceiling actually is: capped by
/// the live pool when a finite `cgroup` (or sub-`GiB` `MemTotal`)
/// pool is known, unchanged only when no pool is known. Roots
/// are derived from the existing doctor arguments (`sys_root`
/// carries `fs/cgroup`; `proc_root` is the grandparent of
/// `proc_status`, normally `/proc` from `/proc/self/status`),
/// so [`doctor`]'s signature is unchanged.
fn check_host_memory(sys_root: &Path, proc_status: &Path) -> DoctorCheck {
    let proc_root = proc_status
        .parent()
        .and_then(Path::parent)
        .map_or_else(|| proc_status.to_path_buf(), Path::to_path_buf);
    let host = read_host_memory(sys_root, &proc_root);
    if let Some(host_gib) = host.host_ram_gib() {
        let pool_bytes = host.live_pool_bytes().unwrap_or(0);
        let pool_note = match host.cgroup_limit_bytes {
            Some(cgroup) if cgroup < host.host_ram_bytes().unwrap_or(u64::MAX) => ", cgroup-capped",
            _ => "",
        };
        let pool_gib = format!(
            "{}.{}",
            pool_bytes / GIB_BYTES,
            (pool_bytes % GIB_BYTES) * 10 / GIB_BYTES
        );
        let mem_total_bytes = host.host_ram_bytes().unwrap_or(0);
        diagnosed(
            "host_memory",
            DoctorStatus::Pass,
            DoctorConfidence::High,
            format!(
                "host RAM {host_gib} GiB (MemTotal {mem_total_bytes} bytes), \
                     live pool {pool_bytes} bytes \
                     ({pool_gib} GiB){pool_note}, gtt_total={} vram_total={}",
                host.gtt_total_bytes
                    .map_or_else(|| "unknown".to_owned(), |value| value.to_string()),
                host.vram_total_bytes
                    .map_or_else(|| "unknown".to_owned(), |value| value.to_string()),
            ),
            vec![
                format!(
                    "MemTotal {mem_total_bytes} bytes (from {})",
                    proc_root.join("meminfo").display()
                ),
                format!("live pool {pool_bytes} bytes{pool_note}"),
                format!(
                    "gtt_total={} vram_total={}",
                    host.gtt_total_bytes
                        .map_or_else(|| "unknown".to_owned(), |value| value.to_string()),
                    host.vram_total_bytes
                        .map_or_else(|| "unknown".to_owned(), |value| value.to_string()),
                ),
            ],
            Vec::new(),
        )
    } else {
        // Host RAM unknown, but the ceiling may still be
        // capped by a known live pool (finite cgroup limit,
        // or a sub-GiB MemTotal). Say what is actually true
        // (S-02 fix round, MINOR 3).
        let detail = match host.live_pool_bytes() {
            Some(pool_bytes) => {
                let cgroup_note = match host.cgroup_limit_bytes {
                    Some(cgroup)
                        if host
                            .host_ram_bytes()
                            .is_none_or(|mem_total| cgroup < mem_total) =>
                    {
                        " (finite cgroup limit)"
                    }
                    _ => "",
                };
                format!(
                    "host RAM unknown (MemTotal missing, unreadable, or below 1 GiB); \
                         Memory Budget ceiling capped by live pool {pool_bytes} bytes{cgroup_note}; \
                         min_host_ram_gib enforcement is skipped"
                )
            }
            None => "host memory counters unknown (MemTotal missing or unreadable); \
                         configured Memory Budget ceiling stands unchanged (never treated as 0) \
                         and min_host_ram_gib enforcement is skipped"
                .to_owned(),
        };
        // Unknown whole-GiB RAM: `medium` confidence. The
        // evidence names what actually happened — a sub-GiB
        // MemTotal that DID read reports its measured bytes;
        // only a genuinely unavailable MemTotal is called
        // unreadable/missing — plus any counter that did read
        // (the finite cgroup limit / live pool capping the
        // ceiling).
        let mut evidence = vec![host_memory_meminfo_evidence(
            &host,
            &proc_root.join("meminfo"),
        )];
        if let Some(cgroup) = host.cgroup_limit_bytes {
            evidence.push(format!("cgroup_limit_bytes = {cgroup}"));
        }
        if let Some(pool_bytes) = host.live_pool_bytes() {
            evidence.push(format!("live pool {pool_bytes} bytes"));
        }
        // When a pool is known the ceiling is capped; offer a
        // label-only step (no command is invented for raising a
        // cgroup limit or adding host RAM).
        let next_steps = if host.live_pool_bytes().is_some() {
            vec![fix_step(
                "raise-memory-budget-ceiling",
                "Raise the Memory Budget ceiling source (finite cgroup memory limit or host RAM) so the live pool grows; no command provided",
                None,
            )]
        } else {
            Vec::new()
        };
        diagnosed(
            "host_memory",
            DoctorStatus::Warn,
            DoctorConfidence::Medium,
            detail,
            evidence,
            next_steps,
        )
    }
}

/// MB-08 host memory guard doctor check: `MemFree - CmaFree` and
/// `/proc/buddyinfo` order-9 free blocks against the default 4 GiB reserve
/// and 512 MiB contiguous margin. `Warn` (never `Fail`) when the free floor
/// is short or the counters are unreadable; load admission refuses on a
/// measured shortfall, but doctor never fails the report for transient host
/// memory pressure. The gfx1151 remap TLB hazard is recorded as evidence
/// only (documented warning, not a runtime gate).
fn check_host_memory_guard(sys_root: &Path, proc_status: &Path) -> DoctorCheck {
    let proc_root = proc_status
        .parent()
        .and_then(Path::parent)
        .map_or_else(|| proc_status.to_path_buf(), Path::to_path_buf);
    let host = read_host_memory(sys_root, &proc_root);
    let reserve = guard::DEFAULT_HOST_RESERVE_BYTES;
    let margin = guard::DEFAULT_BUDDY_MARGIN_BYTES;
    let gpu_usable = host.gpu_usable_free_bytes();
    let order9 = host.order9_free_bytes;
    let free_ok = gpu_usable.map(|bytes| bytes >= reserve);
    let contiguous_ok = order9.map(|bytes| bytes >= margin);

    let meminfo_path = proc_root.join("meminfo");
    let buddyinfo_path = proc_root.join("buddyinfo");
    let mut evidence = vec![
        match gpu_usable {
            Some(bytes) => format!(
                "MemFree-CmaFree {bytes} bytes (MemFree {}, CmaFree {}; from {})",
                host.mem_free_bytes
                    .map_or_else(|| "unknown".to_owned(), |value| value.to_string()),
                host.cma_free_bytes
                    .map_or_else(|| "unknown".to_owned(), |value| value.to_string()),
                meminfo_path.display()
            ),
            None => format!(
                "{} unreadable or missing MemFree (MemFree-CmaFree unknown)",
                meminfo_path.display()
            ),
        },
        match order9 {
            Some(bytes) => format!(
                "order-9 free blocks {bytes} bytes (from {})",
                buddyinfo_path.display()
            ),
            None => format!(
                "{} unreadable or missing (order-9 free blocks unknown)",
                buddyinfo_path.display()
            ),
        },
        guard::GFX1151_REMAP_TLB_HAZARD_WARNING.to_string(),
    ];

    if free_ok == Some(false) || contiguous_ok == Some(false) {
        let mut reasons = Vec::new();
        if free_ok == Some(false) {
            reasons.push(format!(
                "MemFree-CmaFree {} < reserve {reserve}",
                gpu_usable.unwrap_or(0)
            ));
        }
        if contiguous_ok == Some(false) {
            reasons.push(format!(
                "order-9 free blocks {} < margin {margin}",
                order9.unwrap_or(0)
            ));
        }
        return diagnosed(
            "host_memory_guard",
            DoctorStatus::Warn,
            DoctorConfidence::High,
            format!(
                "host memory guard below floor ({}); load admission refuses new Slots while counters remain short; gfx1151 remap TLB hazard noted",
                reasons.join("; ")
            ),
            evidence,
            vec![fix_step(
                "free-host-memory",
                "Free host memory (stop memory-heavy processes or lower the loading Slot's footprint) so MemFree-CmaFree stays above the reserve; no command provided",
                None,
            )],
        );
    }
    if free_ok.is_none() || contiguous_ok.is_none() {
        return diagnosed(
            "host_memory_guard",
            DoctorStatus::Warn,
            DoctorConfidence::Medium,
            format!(
                "host memory guard counters partially unknown (MemFree-CmaFree {}, order-9 free blocks {}); unknown never refuses admission; gfx1151 remap TLB hazard noted",
                gpu_usable.map_or_else(|| "unknown".to_owned(), |value| format!("{value} bytes")),
                order9.map_or_else(|| "unknown".to_owned(), |value| format!("{value} bytes")),
            ),
            evidence,
            Vec::new(),
        );
    }
    let gpu_usable = gpu_usable.unwrap_or(0);
    let order9 = order9.unwrap_or(0);
    diagnosed(
        "host_memory_guard",
        DoctorStatus::Pass,
        DoctorConfidence::High,
        format!(
            "host memory guard ok: MemFree-CmaFree {gpu_usable} bytes >= reserve {reserve}; order-9 free blocks {order9} bytes >= margin {margin}; gfx1151 remap TLB hazard noted (docs/strix-halo-memory-guard.md)"
        ),
        std::mem::take(&mut evidence),
        Vec::new(),
    )
}

fn check_present(
    id: &'static str,
    path: &Path,
    present_detail: &str,
    fail_steps: Vec<FixStep>,
) -> DoctorCheck {
    match fs::metadata(path) {
        Ok(_) => diagnosed(
            id,
            DoctorStatus::Pass,
            DoctorConfidence::High,
            present_detail.to_owned(),
            vec![format!("{} present (stat ok)", path.display())],
            Vec::new(),
        ),
        Err(error) if error.kind() == io::ErrorKind::NotFound => diagnosed(
            id,
            DoctorStatus::Fail,
            DoctorConfidence::High,
            format!("missing {}", path.display()),
            vec![format!("{} missing (stat: {error})", path.display())],
            fail_steps,
        ),
        Err(error) => diagnosed(
            id,
            DoctorStatus::Fail,
            DoctorConfidence::High,
            format!("cannot stat {}: {error}", path.display()),
            vec![format!("stat {} failed: {error}", path.display())],
            fail_steps,
        ),
    }
}

fn check_render_devices(dev_root: &Path) -> DoctorCheck {
    let dri_dir = dev_root.join("dri");
    // `found` stays stat-filtered (a dangling symlink is not a
    // usable device and must not Pass), but unstatable
    // `renderD*` names are collected separately so the Fail
    // evidence lists them instead of falsely claiming there
    // are no entries at all.
    let mut found: Vec<String> = Vec::new();
    let mut unstatable: Vec<String> = Vec::new();
    let mut list_error: Option<io::Error> = None;
    match fs::read_dir(&dri_dir) {
        Ok(entries) => {
            // Record per-entry listing errors (first one wins)
            // instead of discarding them via `flatten()`; an
            // empty result then reports the error rather than
            // absent entries. Iteration continues past errors.
            for entry in entries {
                let entry = match entry {
                    Ok(entry) => entry,
                    Err(error) => {
                        if list_error.is_none() {
                            list_error = Some(error);
                        }
                        continue;
                    }
                };
                let path = entry.path();
                let Some(name) = path
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                else {
                    continue;
                };
                if !name.starts_with("renderD") {
                    continue;
                }
                match fs::metadata(&path) {
                    Ok(_) => found.push(name),
                    Err(error) => {
                        unstatable.push(format!("cannot stat {}: {error}", path.display()));
                    }
                }
            }
        }
        Err(error) => list_error = Some(error),
    }
    found.sort();
    unstatable.sort();
    if found.is_empty() {
        // A failed listing never reached the entries: report
        // the listing error, not absent entries.
        let evidence = if let Some(error) = list_error {
            vec![format!("cannot list {}: {error}", dri_dir.display())]
        } else if unstatable.is_empty() {
            vec![format!("no renderD* entries under {}", dri_dir.display())]
        } else {
            let mut evidence = vec![format!(
                "{} renderD* entr{} present but unstatable under {}",
                unstatable.len(),
                if unstatable.len() == 1 { "y" } else { "ies" },
                dri_dir.display()
            )];
            evidence.extend(unstatable);
            evidence
        };
        diagnosed(
            "dev_dri_render",
            DoctorStatus::Fail,
            DoctorConfidence::High,
            format!("no renderD* device under {}", dri_dir.display()),
            evidence,
            vec![install_amdgpu_step()],
        )
    } else {
        diagnosed(
            "dev_dri_render",
            DoctorStatus::Pass,
            DoctorConfidence::High,
            format!("found {}", found.join(", ")),
            vec![format!("{}: {}", dri_dir.display(), found.join(", "))],
            Vec::new(),
        )
    }
}

/// `renderD*` entries under `dri_dir` (name filter only),
/// plus the first listing error when `read_dir` fails or an
/// entry errors mid-iteration (iteration continues past it).
fn render_d_candidates(dri_dir: &Path) -> (Vec<PathBuf>, Option<io::Error>) {
    match fs::read_dir(dri_dir) {
        Ok(entries) => {
            let mut candidates = Vec::new();
            let mut list_error = None;
            for entry in entries {
                match entry {
                    Ok(entry) => {
                        let path = entry.path();
                        if path
                            .file_name()
                            .is_some_and(|name| name.to_string_lossy().starts_with("renderD"))
                        {
                            candidates.push(path);
                        }
                    }
                    Err(error) => {
                        if list_error.is_none() {
                            list_error = Some(error);
                        }
                    }
                }
            }
            (candidates, list_error)
        }
        Err(error) => (Vec::new(), Some(error)),
    }
}

/// S-18 tightening: a render node must be a character device,
/// not merely a `renderD*` name (presence is not usability —
/// a regular file at that path previously passed the whole
/// doctor). Mode bits come from the `fs::metadata` taken this
/// run, so both outcomes are `high` confidence.
fn check_render_node_char_device(dev_root: &Path) -> DoctorCheck {
    let dri_dir = dev_root.join("dri");
    // Filter by name only: the loop below records each
    // `fs::metadata` error (dangling symlink ⇒ `cannot stat`,
    // no char device ⇒ Fail), so a stat filter here would
    // silently drop the very entries the evidence must name.
    let (mut candidates, list_error) = render_d_candidates(&dri_dir);
    candidates.sort_by_key(|path| {
        path.file_name()
            .map_or_else(String::new, |name| name.to_string_lossy().into_owned())
    });
    if candidates.is_empty() {
        // A failed listing never reached the entries: report
        // the listing error, not absent entries.
        let evidence = match list_error {
            Some(error) => vec![format!("cannot list {}: {error}", dri_dir.display())],
            None => vec![format!("no renderD* entries under {}", dri_dir.display())],
        };
        return diagnosed(
            "render_node_char_device",
            DoctorStatus::Fail,
            DoctorConfidence::High,
            format!("no renderD* device under {} to inspect", dri_dir.display()),
            evidence,
            vec![install_amdgpu_step()],
        );
    }
    let mut evidence: Vec<String> = Vec::new();
    let mut char_device: Option<PathBuf> = None;
    for path in &candidates {
        let name = path
            .file_name()
            .map_or_else(String::new, |name| name.to_string_lossy().into_owned());
        match fs::metadata(path) {
            Ok(metadata) if is_char_device(&metadata) => {
                evidence.push(format!(
                    "{} is a character device (mode {})",
                    path.display(),
                    mode_octal(&metadata)
                ));
                if char_device.is_none() {
                    char_device = Some(path.clone());
                }
            }
            Ok(metadata) => {
                evidence.push(format!(
                    "{} is not a character device (mode {}, found {})",
                    path.display(),
                    mode_octal(&metadata),
                    name
                ));
            }
            Err(error) => {
                evidence.push(format!("cannot stat {}: {error}", path.display()));
            }
        }
    }
    match char_device {
        Some(path) => {
            let name = path
                .file_name()
                .map_or_else(String::new, |name| name.to_string_lossy().into_owned());
            diagnosed(
                "render_node_char_device",
                DoctorStatus::Pass,
                DoctorConfidence::High,
                format!("found char device {name}"),
                evidence,
                Vec::new(),
            )
        }
        None => diagnosed(
            "render_node_char_device",
            DoctorStatus::Fail,
            DoctorConfidence::High,
            format!(
                "no character-device render node under {} (found: {})",
                dri_dir.display(),
                candidates
                    .iter()
                    .filter_map(|path| {
                        path.file_name()
                            .map(|name| name.to_string_lossy().into_owned())
                    })
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            evidence,
            vec![fix_step(
                "fix-render-node",
                "Ensure the AMD DRM driver provides a real /dev/dri/renderD* character device (created by devtmpfs/udev); no command provided",
                None,
            )],
        ),
    }
}

/// S-18 kernel-string check: a direct read of
/// `<proc_root>/sys/kernel/osrelease`, where `proc_root` is the
/// grandparent of `proc_status` (normally `/proc` from
/// `/proc/self/status`), so `doctor()`'s signature is unchanged.
/// Informational only: `Pass` when a nonempty string reads,
/// `Warn` (never `Fail`) when it does not.
/// Passive tri-state NPU readiness facts (W4-02, S-66): each
/// fact is `Some(true)`/`Some(false)` only when the watched path
/// was actually observable this run, else `None` (unknown).
/// Presence is never validity — the driver may load and yet no
/// NPU may ever compute; this readout claims nothing beyond
/// what the paths showed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct NpuReadiness {
    /// `/dev/accel/accel*` char device exists (amdxdna node).
    pub accel_present: Option<bool>,
    /// `amd-vpu` module loaded (`/sys/module/amd-vpu` present).
    pub vpu_module_loaded: Option<bool>,
    /// Firmware entry exists under the accel device's `firmware`
    /// sysfs dir (either device dir).
    pub firmware_present: Option<bool>,
    /// Kernel cmdline mentions `amdgpu`/`amd-vpu` IOMMU handling
    /// (`amdgpu.sg_display`/`amd_iommu`); `None` when cmdline is
    /// unreadable.
    pub iommu_cmdline_hint: Option<bool>,
    /// Effective memlock/unlocked core ulimit is generous
    /// (`ulimit -l` >= 8 MiB); `None` when unknown.
    pub memlock_generous: Option<bool>,
}

/// Passive NPU readiness probe (W4-02): pure path reads under the
/// injected roots, no driver calls. Unknown stays `None` —
/// never fabricated as false, never as healthy.
#[must_use]
pub fn npu_readiness(
    sys_root: &Path,
    dev_root: &Path,
    proc_root: &Path,
    memlock_bytes: Option<u64>,
) -> NpuReadiness {
    let accel_dir = dev_root.join("accel");
    let accel_present = match accel_dir.read_dir() {
        Ok(mut entries) => Some(entries.any(|entry| {
            entry.is_ok_and(|entry| entry.file_name().to_string_lossy().starts_with("accel"))
        })),
        Err(_) => Some(false),
    };
    let vpu_module_loaded = Some(sys_root.join("module").join("amd-vpu").exists());
    let firmware_present = sys_root
        .join("class")
        .join("accel")
        .read_dir()
        .ok()
        .and_then(|mut entries| {
            entries.find_map(|entry| {
                let dir = entry.ok()?.path();
                let firmware_dir = dir.join("device").join("firmware");
                let fw = firmware_dir
                    .read_dir()
                    .is_ok_and(|mut it| it.next().is_some());
                Some(fw)
            })
        });
    let cmdline = fs::read_to_string(proc_root.join("cmdline")).ok();
    let iommu_cmdline_hint = cmdline.as_ref().map(|content| {
        content.contains("amd_iommu") || content.contains("amdgpu") || content.contains("amd-vpu")
    });
    let memlock_generous = memlock_bytes.map(|bytes| bytes >= 8 * 1024 * 1024);
    NpuReadiness {
        accel_present,
        vpu_module_loaded,
        firmware_present,
        iommu_cmdline_hint,
        memlock_generous,
    }
}

fn describe_npu_readiness(readiness: NpuReadiness) -> String {
    let fact = |name: &str, value: Option<bool>| match value {
        Some(true) => format!("{name}=yes"),
        Some(false) => format!("{name}=no"),
        None => format!("{name}=unknown"),
    };
    format!(
        "NPU passive readout (presence only, not validated): {}",
        [
            fact("accel", readiness.accel_present),
            fact("amd-vpu module", readiness.vpu_module_loaded),
            fact("firmware", readiness.firmware_present),
            fact("iommu cmdline", readiness.iommu_cmdline_hint),
            fact("memlock", readiness.memlock_generous),
        ]
        .join("; ")
    )
}

fn check_npu_readiness(
    sys_root: &Path,
    dev_root: &Path,
    proc_status: &Path,
    memlock_bytes: Option<u64>,
) -> DoctorCheck {
    let proc_root = proc_status
        .parent()
        .and_then(Path::parent)
        .map_or_else(|| proc_status.to_path_buf(), Path::to_path_buf);
    let readiness = npu_readiness(sys_root, dev_root, &proc_root, memlock_bytes);
    // Informational always: NPU is explicit-only opt-in (U-1 a2),
    // never required for GPU loads, so even a fully negative or
    // unknown readout is `Pass` with the facts in the detail —
    // absence of an NPU must never fail host readiness.
    let mut evidence = vec![describe_npu_readiness(readiness)];
    evidence.push(format!(
        "{} (accel dir probed)",
        dev_root.join("accel").display()
    ));
    diagnosed(
        "npu_readiness",
        DoctorStatus::Pass,
        DoctorConfidence::Medium,
        describe_npu_readiness(readiness),
        evidence,
        Vec::new(),
    )
}

fn check_kernel_string(proc_status: &Path) -> DoctorCheck {
    let proc_root = proc_status
        .parent()
        .and_then(Path::parent)
        .map_or_else(|| proc_status.to_path_buf(), Path::to_path_buf);
    let path = proc_root.join("sys").join("kernel").join("osrelease");
    match fs::read_to_string(&path) {
        Err(error) => diagnosed(
            "kernel_string",
            DoctorStatus::Warn,
            DoctorConfidence::Medium,
            format!("cannot read {}: {error}", path.display()),
            vec![format!("{} unreadable: {error}", path.display())],
            Vec::new(),
        ),
        Ok(content) => {
            let version = content.trim();
            if version.is_empty() {
                diagnosed(
                    "kernel_string",
                    DoctorStatus::Warn,
                    DoctorConfidence::Medium,
                    format!("{} is empty (no kernel string)", path.display()),
                    vec![format!("{} is empty", path.display())],
                    Vec::new(),
                )
            } else {
                diagnosed(
                    "kernel_string",
                    DoctorStatus::Pass,
                    DoctorConfidence::High,
                    format!("kernel osrelease={version}"),
                    vec![format!("{} = {version}", path.display())],
                    Vec::new(),
                )
            }
        }
    }
}

fn check_user_groups(proc_status: &Path, group_path: &Path) -> DoctorCheck {
    if let Some(names) = user_group_names(proc_status, group_path) {
        let missing: Vec<&str> = ["render", "video"]
            .into_iter()
            .filter(|required| !names.iter().any(|name| name == required))
            .collect();
        let mut evidence = vec![format!(
            "groups {} (from {} and {})",
            names.join(", "),
            proc_status.display(),
            group_path.display()
        )];
        if missing.is_empty() {
            diagnosed(
                "user_groups",
                DoctorStatus::Pass,
                DoctorConfidence::High,
                format!("user is in render and video groups ({})", names.join(", ")),
                evidence,
                Vec::new(),
            )
        } else {
            evidence.push(format!("missing group(s): {}", missing.join(", ")));
            diagnosed(
                "user_groups",
                DoctorStatus::Warn,
                DoctorConfidence::High,
                format!(
                    "missing group(s) {}; groups: {}",
                    missing.join(", "),
                    names.join(", ")
                ),
                evidence,
                user_group_fix_steps(),
            )
        }
    } else {
        // At least one of the two files did not read: name
        // the unreadable path(s) in the evidence. The claim
        // is inferred from that absence, hence `medium`.
        let mut evidence: Vec<String> = Vec::new();
        if fs::read_to_string(proc_status).is_err() {
            evidence.push(format!("{} unreadable", proc_status.display()));
        }
        if fs::read_to_string(group_path).is_err() {
            evidence.push(format!("{} unreadable", group_path.display()));
        }
        if evidence.is_empty() {
            evidence.push("cannot determine user groups from status or group database".to_owned());
        }
        diagnosed(
            "user_groups",
            DoctorStatus::Warn,
            DoctorConfidence::Medium,
            "cannot determine user groups (unreadable status or group database)".to_owned(),
            evidence,
            Vec::new(),
        )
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
    let mut evidence: Vec<String> = Vec::new();
    for name in ["podman", "docker"] {
        // The candidate is built from the injected `PATH` entry and a
        // fixed binary name, then probed with `fs::metadata`; no shell
        // is ever spawned.
        if let Some(dir) = path_dirs
            .iter()
            .find(|dir| is_executable_file(&dir.join(name)))
        {
            found.push(name.to_owned());
            evidence.push(format!("{name} executable at {}", dir.join(name).display()));
        }
    }
    if found.is_empty() {
        // Absence across an ambient `PATH` walk is inferred,
        // not observed at one canonical path: `medium`.
        let searched = if path_dirs.is_empty() {
            "(PATH is empty)".to_owned()
        } else {
            path_dirs
                .iter()
                .map(|dir| dir.display().to_string())
                .collect::<Vec<_>>()
                .join(", ")
        };
        diagnosed(
            "container_runtime",
            DoctorStatus::Warn,
            DoctorConfidence::Medium,
            "neither podman nor docker found on PATH (container Runners unavailable)".to_owned(),
            vec![format!(
                "searched PATH directories for podman/docker executables: {searched}"
            )],
            vec![fix_step(
                "install-container-runtime",
                "Install podman or docker and ensure the executable is on PATH; no command provided (distribution package steps are omitted deliberately \u{2014} see docs/NOTES.md)",
                None,
            )],
        )
    } else {
        diagnosed(
            "container_runtime",
            DoctorStatus::Pass,
            DoctorConfidence::High,
            format!("found executable(s): {}", found.join(", ")),
            evidence,
            Vec::new(),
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
        return diagnosed(
            "o_direct_nvme_tier_dir",
            DoctorStatus::Warn,
            DoctorConfidence::Medium,
            "no nvme_tier_dir configured (Tier Store O_DIRECT probe skipped)".to_owned(),
            vec!["nvme_tier_dir not configured".to_owned()],
            Vec::new(),
        );
    };
    match fs::metadata(dir) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => diagnosed(
            "o_direct_nvme_tier_dir",
            DoctorStatus::Warn,
            DoctorConfidence::Medium,
            format!("nvme_tier_dir {} does not exist", dir.display()),
            vec![format!("{} does not exist", dir.display())],
            Vec::new(),
        ),
        Err(error) => diagnosed(
            "o_direct_nvme_tier_dir",
            DoctorStatus::Warn,
            DoctorConfidence::Medium,
            format!("cannot stat nvme_tier_dir {}: {error}", dir.display()),
            vec![format!("cannot stat {}: {error}", dir.display())],
            Vec::new(),
        ),
        Ok(metadata) if !metadata.is_dir() => diagnosed(
            "o_direct_nvme_tier_dir",
            DoctorStatus::Warn,
            DoctorConfidence::High,
            format!("nvme_tier_dir {} is not a directory", dir.display()),
            vec![format!(
                "{} is not a directory (mode {})",
                dir.display(),
                mode_octal(&metadata)
            )],
            Vec::new(),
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
                // Nothing to probe: inferred from the empty
                // listing, so `medium` (unlike an observed open
                // refusal below, which is `high`).
                return diagnosed(
                    "o_direct_nvme_tier_dir",
                    DoctorStatus::Warn,
                    DoctorConfidence::Medium,
                    "no regular file in nvme_tier_dir to probe (doctor creates no files)"
                        .to_owned(),
                    vec![format!(
                        "{} contains no regular file to probe",
                        dir.display()
                    )],
                    Vec::new(),
                );
            };
            let probe_name = probe.file_name().map_or_else(
                || probe.display().to_string(),
                |name| name.to_string_lossy().into_owned(),
            );
            match open_o_direct(&probe) {
                Ok(_file) => diagnosed(
                    "o_direct_nvme_tier_dir",
                    DoctorStatus::Pass,
                    DoctorConfidence::High,
                    format!("O_DIRECT open succeeded on existing file {probe_name}"),
                    vec![format!("O_DIRECT open succeeded on {}", probe.display())],
                    Vec::new(),
                ),
                Err(error) => diagnosed(
                    "o_direct_nvme_tier_dir",
                    DoctorStatus::Warn,
                    DoctorConfidence::High,
                    format!("O_DIRECT probe on {probe_name} unsupported or failed: {error}"),
                    vec![format!(
                        "O_DIRECT open on {} failed: {error}",
                        probe.display()
                    )],
                    Vec::new(),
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
/// The kernel-string check reads `sys/kernel/osrelease` under the
/// `proc` root derived from `proc_status` (its grandparent), as
/// the host-memory check derives its `meminfo` root. Every check
/// carries the S-18 diagnosis shape (`id`, `severity`,
/// `confidence`, `evidence`, `next_steps`, `fixable`) alongside
/// the legacy `name`/`status`/`detail`; the frozen id list, in
/// order, is pinned by a snapshot test. The report is strictly
/// read-only, creates no files, spawns no subprocesses, and
/// never panics on a non-AMD host.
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
    doctor_with_memlock(
        sys_root,
        dev_root,
        opt_root,
        proc_status,
        group_path,
        path_dirs,
        nvme_tier_dir,
        current_memlock_bytes(),
    )
}

/// [`doctor`] with an explicit memlock observation for tests:
/// the NPU readiness fact reads the supplied value instead of
/// probing the process rlimit.
#[allow(clippy::too_many_arguments)]
#[must_use]
pub fn doctor_with_memlock(
    sys_root: &Path,
    dev_root: &Path,
    opt_root: &Path,
    proc_status: &Path,
    group_path: &Path,
    path_dirs: &[PathBuf],
    nvme_tier_dir: Option<&Path>,
    memlock_bytes: Option<u64>,
) -> DoctorReport {
    let amd_card_path = discover_amd_card(sys_root);
    let amd_card = amd_card_path.as_ref().and_then(|path| {
        path.file_name()
            .map(|name| name.to_string_lossy().into_owned())
    });
    // #257: expose the RDNA 3.5 gfx target derived from the PCI
    // device id in the card check, so the WebUI chrome can show
    // real host hardware instead of a hardcoded gfx1151. Unknown
    // ids make no gfx claim.
    let amd_gfx_target = amd_card_path.as_ref().and_then(|path| {
        read_trimmed(&path.join("device").join("device"))
            .as_deref()
            .and_then(gfx_target_for_pci_id)
    });
    let amd_check = match (&amd_card, &amd_card_path) {
        (Some(name), Some(path)) => {
            let detail = match amd_gfx_target {
                Some(target) => {
                    format!("found AMD card {name} (vendor {AMD_VENDOR_ID}, {target})")
                }
                None => format!("found AMD card {name} (vendor {AMD_VENDOR_ID})"),
            };
            let mut evidence = vec![format!(
                "{} = {AMD_VENDOR_ID}",
                path.join("device").join("vendor").display()
            )];
            if let Some(target) = amd_gfx_target {
                evidence.push(format!("gfx target = {target}"));
            }
            diagnosed(
                "amd_gpu_card",
                DoctorStatus::Pass,
                DoctorConfidence::High,
                detail,
                evidence,
                Vec::new(),
            )
        }
        _ => diagnosed(
            "amd_gpu_card",
            DoctorStatus::Fail,
            DoctorConfidence::High,
            "no AMD DRM card found (vendor 0x1002)".to_owned(),
            vec![format!(
                "no card* under {} with vendor {AMD_VENDOR_ID}",
                sys_root.join("class").join("drm").display()
            )],
            vec![install_amdgpu_step()],
        ),
    };
    let checks = vec![
        amd_check,
        check_ttm_pages_limit(sys_root),
        check_host_memory(sys_root, proc_status),
        check_host_memory_guard(sys_root, proc_status),
        check_kernel_string(proc_status),
        check_present(
            "dev_kfd",
            &dev_root.join("kfd"),
            "/dev/kfd exists",
            vec![install_amdgpu_step()],
        ),
        check_render_devices(dev_root),
        check_render_node_char_device(dev_root),
        check_user_groups(proc_status, group_path),
        check_present(
            "rocm_current",
            &opt_root.join("strixd").join("rocm").join("current"),
            "/opt/strixd/rocm/current exists",
            vec![fix_step(
                "install-rocm",
                "Install ROCm so the current symlink exists; no command provided (distribution package steps are omitted deliberately \u{2014} see docs/NOTES.md)",
                None,
            )],
        ),
        check_container_runtime(path_dirs),
        check_o_direct(nvme_tier_dir),
        check_npu_readiness(sys_root, dev_root, proc_status, memlock_bytes),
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

/// Effective memlock rlimit in bytes, read from
/// `/proc/self/limits` (this crate forbids unsafe code, so no
/// `getrlimit` FFI). `None` when the file or the `Max locked
/// memory` line is unobservable — the NPU fact then reads
/// unknown rather than guessing. `unlimited` maps to `u64::MAX`.
fn current_memlock_bytes() -> Option<u64> {
    parse_memlock_bytes(&fs::read_to_string("/proc/self/limits").ok()?)
}

/// Parses the `Max locked memory` soft limit from `/proc` limits
/// text. Pure for fixture tests.
fn parse_memlock_bytes(limits: &str) -> Option<u64> {
    for line in limits.lines() {
        if let Some(rest) = line.strip_prefix("Max locked memory") {
            let fields: Vec<&str> = rest.split_whitespace().collect();
            // Format: "Max locked memory <soft> <hard> bytes"
            let soft = fields.first()?;
            if *soft == "unlimited" {
                return Some(u64::MAX);
            }
            return soft.parse::<u64>().ok();
        }
    }
    None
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
                    SETUP_TEE_PROGRAM.to_owned(),
                    "/etc/modprobe.d/strixd-ttm.conf".to_owned(),
                ],
                description: format!(
                    "Write /etc/modprobe.d/strixd-ttm.conf with \"options ttm pages_limit={EXPECTED_TTM_PAGES_LIMIT}\" (run tee with privileges to write /etc)"
                ),
                stdin: Some(MODPROBE_TTM_CONTENT.to_owned()),
            },
            SetupCommand {
                argv: vec![SETUP_MODPROBE_PROGRAM.to_owned(), "ttm".to_owned()],
                description: "Apply the ttm module parameters (requires privileges; reboot may be required if ttm is already loaded)"
                    .to_owned(),
                stdin: None,
            },
            SetupCommand {
                argv: vec![
                    SETUP_USERMOD_PROGRAM.to_owned(),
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
            &format!("{prefix}class/drm/{card}/device/device"),
            "0x1586\n",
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
    fn parses_active_sclk_suffix_case_insensitively() {
        // Kernel `pp_dpm_sclk` on gfx1151 reports `Mhz` casing (#236).
        assert_eq!(
            parse_active_sclk_mhz("0: 2900Mhz\n1: 1100Mhz\n2: 2900Mhz *\n"),
            Some(2900)
        );
        assert_eq!(parse_active_sclk_mhz("2: 1100MHZ *\n"), Some(1100));
        assert_eq!(parse_active_sclk_mhz("2: 800mhz *\n"), Some(800));
        assert_eq!(parse_active_sclk_mhz("2: 2900Mhz *\n"), Some(2900));
        assert_eq!(parse_active_sclk_mhz("2: garbageMhz *\n"), None);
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
        // A real character device behind the renderD128 name
        // (S-18): symlink to /dev/null on Unix so the metadata
        // mode bits are a char device; a regular file here is
        // exactly the presence-is-not-usability case the new
        // `render_node_char_device` check rejects.
        root.mkdir("dev/dri");
        #[cfg(unix)]
        std::os::unix::fs::symlink("/dev/null", root.path.join("dev/dri/renderD128"))
            .expect("symlink renderD128 fixture to /dev/null");
        #[cfg(not(unix))]
        root.write("dev/dri/renderD128", "");
        root.write("proc/sys/kernel/osrelease", "6.12.0-test\n");
        root.write("proc/self/status", "Name:\tstrixd\nGroups:\t1000 105 39 \n");
        root.write(
            "proc/meminfo",
            "MemTotal:       67108864 kB\nMemFree:        50331648 kB\nMemAvailable:   52428800 kB\nCmaFree:        0 kB\n",
        );
        root.write(
            "proc/buddyinfo",
            "Node 0, zone   Normal        1 1 1 1 1 1 1 1 1 4096\n",
        );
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
    fn amd_gpu_card_check_reports_gfx_target_from_pci_id() {
        let fixture = pass_fixture();
        let report = run_doctor(&fixture);
        let amd = check_named(&report, "amd_gpu_card");
        assert!(
            amd.detail.contains("gfx1151"),
            "expected gfx1151 in detail: {}",
            amd.detail
        );
        assert!(
            amd.evidence.iter().any(|line| line.contains("gfx1151")),
            "expected gfx1151 in evidence: {:?}",
            amd.evidence
        );

        // #257: a gfx1150 (Strix Point / PCI 0x150e) host must not be
        // labelled gfx1151.
        let gfx1150 = pass_fixture();
        gfx1150
            .root
            .write("sys/class/drm/card1/device/device", "0x150e\n");
        let report = run_doctor(&gfx1150);
        let amd = check_named(&report, "amd_gpu_card");
        assert!(
            amd.detail.contains("gfx1150"),
            "expected gfx1150 in detail: {}",
            amd.detail
        );
        assert!(!amd.detail.contains("gfx1151"), "{}", amd.detail);

        // Unknown PCI id: no gfx claim at all.
        let unknown = pass_fixture();
        unknown
            .root
            .write("sys/class/drm/card1/device/device", "0x9999\n");
        let report = run_doctor(&unknown);
        let amd = check_named(&report, "amd_gpu_card");
        assert!(!amd.detail.contains("gfx"), "{}", amd.detail);
        assert!(
            !amd.evidence.iter().any(|line| line.contains("gfx")),
            "{:?}",
            amd.evidence
        );
    }

    #[test]
    fn doctor_all_pass_fixture_is_ok() {
        let fixture = pass_fixture();
        let report = run_doctor(&fixture);
        assert_eq!(report.amd_card.as_deref(), Some("card1"));
        assert!(report.ok, "checks: {:?}", report.checks);
        assert_eq!(report.checks.len(), 13);
        for entry in &report.checks {
            assert_eq!(
                entry.status,
                DoctorStatus::Pass,
                "{}: {}",
                entry.name,
                entry.detail
            );
            // S-18: a Pass check carries a full diagnosis —
            // severity ok, no steps, not fixable, evidence of
            // what was directly observed.
            assert_eq!(entry.severity, DoctorSeverity::Ok, "{}", entry.name);
            assert_eq!(entry.id, entry.name, "{}", entry.name);
            assert!(!entry.evidence.is_empty(), "{}", entry.name);
            assert!(entry.next_steps.is_empty(), "{}", entry.name);
            assert!(!entry.fixable, "{}", entry.name);
        }
    }

    /// S-18 snapshot: the frozen doctor id list (in order) and
    /// the diagnosis field presence in the serialized JSON.
    /// Adding or renaming a check must deliberately update
    /// this test — ids are a frozen contract for CLI, gateway
    /// `/api/v1/doctor`, and web consumers alike.
    #[test]
    fn doctor_diagnosis_snapshot_pins_frozen_ids_and_fields() {
        let fixture = pass_fixture();
        let report = run_doctor(&fixture);
        let ids: Vec<&str> = report
            .checks
            .iter()
            .map(|entry| entry.id.as_str())
            .collect();
        assert_eq!(
            ids,
            vec![
                "amd_gpu_card",
                "ttm_pages_limit",
                "host_memory",
                "host_memory_guard",
                "kernel_string",
                "dev_kfd",
                "dev_dri_render",
                "render_node_char_device",
                "user_groups",
                "rocm_current",
                "container_runtime",
                "o_direct_nvme_tier_dir",
                "npu_readiness",
            ]
        );
        // CLI-appended checks (config, schema_version,
        // context_envelope) are not part of doctor()'s frozen
        // list above; the snapshot covers the sysfs core only.
        // CLI/API parity by construction: both call this same
        // `doctor()` (the gateway handler serializes it
        // verbatim), so the serialized ids are the contract.
        let value = serde_json::to_value(&report).expect("doctor report serializes");
        let checks = value["checks"].as_array().expect("checks array");
        assert_eq!(checks.len(), ids.len());
        for (entry, serialized) in report.checks.iter().zip(checks) {
            assert_eq!(serialized["id"], entry.id);
            assert_eq!(serialized["severity"], "ok");
            assert_eq!(serialized["confidence"], entry.confidence.as_str());
            assert_eq!(serialized["fixable"], entry.fixable);
            assert!(serialized["evidence"].is_array());
            assert!(serialized["next_steps"].is_array());
            assert!(
                serialized["name"]
                    .as_str()
                    .is_some_and(|name| name == entry.name)
            );
            assert!(
                serialized["detail"]
                    .as_str()
                    .is_some_and(|detail| detail == entry.detail)
            );
        }
        // Every pass-fixture observation was direct this run,
        // except npu_readiness: passive path probes (presence
        // only, never validated) honestly claim Medium.
        for entry in &report.checks {
            let expected = if entry.id == "npu_readiness" {
                DoctorConfidence::Medium
            } else {
                DoctorConfidence::High
            };
            assert_eq!(entry.confidence, expected, "{}", entry.name);
        }
    }

    #[test]
    fn context_envelope_check_warns_never_fails() {
        let clean = DoctorCheck::context_envelope(None, true, 1024);
        assert_eq!(clean.id, "context_envelope");
        assert_eq!(clean.status, DoctorStatus::Pass);
        assert_eq!(clean.severity, DoctorSeverity::Ok);
        assert_eq!(clean.evidence.len(), 1);
        assert_eq!(clean.next_steps.len(), 0);

        let warned = DoctorCheck::context_envelope(
            Some("llama/q: context_length 262144 exceeds affordable 128000".to_string()),
            true,
            1024,
        );
        assert_eq!(warned.id, "context_envelope");
        assert_eq!(warned.status, DoctorStatus::Warn);
        assert_eq!(warned.severity, DoctorSeverity::Warn);
        assert!(warned.detail.contains("262144"));
        assert_eq!(warned.next_steps.len(), 1);
        assert!(!warned.fixable);

        // Unchecked catalog: Pass but low confidence, honest detail.
        let unchecked = DoctorCheck::context_envelope(None, false, 1024);
        assert_eq!(unchecked.status, DoctorStatus::Pass);
        assert_eq!(unchecked.confidence, DoctorConfidence::Low);
        assert!(unchecked.detail.contains("not assessed"));
    }

    #[test]
    fn doctor_render_node_regular_file_fails_char_device_check() {
        // Regression for the S-18 tightening: a regular file at
        // the renderD128 path passed the legacy name-only
        // existence check (and the whole doctor). Presence is
        // not usability — the char-device check must Fail.
        let fixture = pass_fixture();
        let render = fixture.dev.join("dri/renderD128");
        fs::remove_file(&render).expect("remove render symlink fixture");
        fs::write(&render, "not a device\n").expect("write regular render fixture");
        let report = run_doctor(&fixture);
        assert_eq!(
            check_named(&report, "dev_dri_render").status,
            DoctorStatus::Pass,
            "existence by name still passes"
        );
        let entry = check_named(&report, "render_node_char_device");
        assert_eq!(entry.status, DoctorStatus::Fail);
        assert_eq!(entry.severity, DoctorSeverity::Fail);
        assert_eq!(entry.confidence, DoctorConfidence::High);
        assert!(
            entry
                .evidence
                .iter()
                .any(|line| line.contains("not a character device")),
            "evidence must name the mode observation: {:?}",
            entry.evidence
        );
        assert!(!entry.fixable);
        assert_eq!(entry.next_steps[0].id, "fix-render-node");
        assert_eq!(entry.next_steps[0].command, None);
        assert!(!report.ok, "a Fail must fail the report");
    }

    #[cfg(unix)]
    #[test]
    fn doctor_dangling_render_symlink_evidence_lists_entry_and_cannot_stat() {
        // Regression (#112 review): a dangling renderD128 symlink
        // is listed by read_dir but removed by a stat filter
        // before error recording, so both render checks falsely
        // claimed "no renderD* entries under …". Evidence must
        // list the entry and the cannot-stat error; the Fail
        // classification is unchanged.
        let fixture = pass_fixture();
        let render = fixture.dev.join("dri/renderD128");
        fs::remove_file(&render).expect("remove render symlink fixture");
        std::os::unix::fs::symlink("nonexistent-render-target", &render)
            .expect("write dangling render symlink fixture");
        let report = run_doctor(&fixture);
        for name in ["dev_dri_render", "render_node_char_device"] {
            let entry = check_named(&report, name);
            assert_eq!(entry.status, DoctorStatus::Fail, "{name}");
            assert!(
                entry
                    .evidence
                    .iter()
                    .any(|line| line.contains("renderD128") && line.contains("cannot stat")),
                "{name} evidence must list entry + cannot-stat: {:?}",
                entry.evidence
            );
            assert!(
                !entry
                    .evidence
                    .iter()
                    .any(|line| line.contains("no renderD* entries under")),
                "{name} evidence must not falsely claim no entries: {:?}",
                entry.evidence
            );
        }
        assert!(!report.ok, "a Fail must fail the report");
    }

    #[test]
    fn doctor_render_checks_report_dri_listing_error_not_absent_entries() {
        // Regression (#112 review round 2): when `read_dir` on
        // dev/dri itself fails (here: dri is a regular file),
        // both render checks discarded the error and evidence
        // falsely claimed "no renderD* entries under …" for a
        // directory that was never listed. Evidence must carry
        // the listing error; Fail status and detail unchanged.
        let fixture = pass_fixture();
        fs::remove_dir_all(fixture.dev.join("dri")).expect("remove dri fixture");
        fs::write(fixture.dev.join("dri"), "not a directory\n").expect("write dri file");
        let report = run_doctor(&fixture);
        for name in ["dev_dri_render", "render_node_char_device"] {
            let entry = check_named(&report, name);
            assert_eq!(entry.status, DoctorStatus::Fail, "{name}");
            assert!(
                entry
                    .evidence
                    .iter()
                    .any(|line| line.contains("cannot list") && line.contains("dev/dri")),
                "{name} evidence must carry the listing error: {:?}",
                entry.evidence
            );
            assert!(
                !entry
                    .evidence
                    .iter()
                    .any(|line| line.contains("no renderD* entries under")),
                "{name} evidence must not claim absent entries: {:?}",
                entry.evidence
            );
        }
        assert!(!report.ok, "a Fail must fail the report");
    }

    #[test]
    fn npu_readiness_tri_state_facts() {
        // W4-02: passive facts — present trees read Some(true),
        // absent observables read Some(false), unreadable ones
        // (cmdline) read None (unknown), never fabricated.
        let root = TestRoot::new("npu-ready");
        root.write("dev/accel/accel0", "");
        root.mkdir("sys/module/amd-vpu");
        root.write("sys/class/accel/accel0/device/firmware/vpu.bin", "fw");
        root.write(
            "proc/cmdline",
            "quiet amd_iommu=on amdgpu.ppfeaturemask=0x1\n",
        );
        let readiness = npu_readiness(
            &root.path.join("sys"),
            &root.path.join("dev"),
            &root.path.join("proc"),
            Some(16 * 1024 * 1024),
        );
        assert_eq!(readiness.accel_present, Some(true));
        assert_eq!(readiness.vpu_module_loaded, Some(true));
        assert_eq!(readiness.firmware_present, Some(true));
        assert_eq!(readiness.iommu_cmdline_hint, Some(true));
        assert_eq!(readiness.memlock_generous, Some(true));

        let empty = TestRoot::new("npu-empty");
        let absent = npu_readiness(
            &empty.path.join("sys"),
            &empty.path.join("dev"),
            &empty.path.join("proc"),
            None,
        );
        assert_eq!(absent.accel_present, Some(false));
        assert_eq!(absent.vpu_module_loaded, Some(false));
        assert_eq!(absent.firmware_present, None);
        assert_eq!(absent.iommu_cmdline_hint, None);
        assert_eq!(absent.memlock_generous, None);
    }

    #[test]
    fn npu_readiness_check_is_informational_and_never_fails_doctor() {
        // Absence/unknown NPU facts are Pass (informational):
        // NPU is explicit-only opt-in, never required for loads.
        let fixture = pass_fixture();
        let report = doctor_with_memlock(
            &fixture.sys,
            &fixture.dev,
            &fixture.opt,
            &fixture.root.path.join("proc/self/status"),
            &fixture.root.path.join("etc/group"),
            std::slice::from_ref(&fixture.bin),
            Some(&fixture.nvme),
            Some(2 * 1024 * 1024),
        );
        let check = check_named(&report, "npu_readiness");
        assert_eq!(check.status, DoctorStatus::Pass);
        assert_eq!(check.severity, DoctorSeverity::Ok);
        assert!(check.detail.contains("presence only, not validated"));
        assert!(check.detail.contains("accel=no"));
        assert!(check.detail.contains("memlock=no"));
        assert!(
            check.detail.contains("iommu cmdline=yes")
                || check.detail.contains("iommu cmdline=unknown")
        );
        assert!(report.ok, "informational check must not fail doctor");
    }

    #[test]
    fn parse_memlock_bytes_reads_soft_limit() {
        let limits = "Limit                     Soft Limit           Hard Limit           Units\n\
                      Max locked memory         8388608              8388608              bytes\n";
        assert_eq!(parse_memlock_bytes(limits), Some(8_388_608));
        assert_eq!(
            parse_memlock_bytes("Max locked memory unlimited unlimited bytes\n"),
            Some(u64::MAX)
        );
        assert_eq!(
            parse_memlock_bytes("Max open files 1024 1024 files\n"),
            None
        );
        assert_eq!(parse_memlock_bytes(""), None);
    }

    #[test]
    fn doctor_kernel_string_passes_on_read_and_warns_when_unreadable() {
        let fixture = pass_fixture();
        let report = run_doctor(&fixture);
        let entry = check_named(&report, "kernel_string");
        assert_eq!(entry.status, DoctorStatus::Pass);
        assert_eq!(entry.confidence, DoctorConfidence::High);
        assert!(
            entry.detail.contains("6.12.0-test"),
            "detail must carry the observed string: {}",
            entry.detail
        );
        assert!(
            entry
                .evidence
                .iter()
                .any(|line| line.contains("osrelease") && line.contains("6.12.0-test")),
            "evidence must name path and value: {:?}",
            entry.evidence
        );

        // Unreadable ⇒ Warn, never Fail, never auto-Pass, and
        // the report stays ok on an otherwise passing host.
        let osrelease = fixture.root.path.join("proc/sys/kernel/osrelease");
        fs::remove_file(&osrelease).expect("remove osrelease fixture");
        let report = run_doctor(&fixture);
        let entry = check_named(&report, "kernel_string");
        assert_eq!(entry.status, DoctorStatus::Warn);
        assert_eq!(entry.severity, DoctorSeverity::Warn);
        assert_eq!(entry.confidence, DoctorConfidence::Medium);
        assert!(
            entry.evidence.iter().any(|line| line.contains("osrelease")),
            "evidence must name the unread path: {:?}",
            entry.evidence
        );
        assert!(report.ok, "a Warn must not fail the report");

        // Empty content is also Warn, never a Pass.
        fixture.root.write("proc/sys/kernel/osrelease", "  \n");
        let report = run_doctor(&fixture);
        let entry = check_named(&report, "kernel_string");
        assert_eq!(entry.status, DoctorStatus::Warn);
        assert!(report.ok);
    }

    #[test]
    fn doctor_config_error_check_shape_is_a_full_diagnosis() {
        let entry = DoctorCheck::config_error(
            "invalid config (using defaults): /etc/strixd/config.toml: bad key".to_owned(),
        );
        assert_eq!(entry.id, "config");
        assert_eq!(entry.name, "config");
        assert_eq!(entry.status, DoctorStatus::Fail);
        assert_eq!(entry.severity, DoctorSeverity::Fail);
        assert_eq!(entry.confidence, DoctorConfidence::High);
        assert!(
            entry
                .evidence
                .iter()
                .any(|line| line.contains("/etc/strixd/config.toml")),
            "evidence must carry the config path: {:?}",
            entry.evidence
        );
        assert_eq!(entry.next_steps.len(), 1);
        assert_eq!(entry.next_steps[0].id, "fix-config");
        assert_eq!(entry.next_steps[0].command, None);
        assert!(!entry.fixable);
    }

    #[test]
    fn doctor_schema_version_check_covers_match_pending_newer_and_floor() {
        // S-42: exact match and no-database pass; pending upgrade
        // warns; newer-than-binary and below-floor fail.
        let matched = DoctorCheck::schema_version(Some(4), 4, 1);
        assert_eq!(matched.id, "schema_version");
        assert_eq!(matched.status, DoctorStatus::Pass);
        assert_eq!(matched.severity, DoctorSeverity::Ok);

        let fresh = DoctorCheck::schema_version(None, 4, 1);
        assert_eq!(fresh.status, DoctorStatus::Pass);

        let pending = DoctorCheck::schema_version(Some(3), 4, 1);
        assert_eq!(pending.status, DoctorStatus::Warn);
        assert_eq!(pending.severity, DoctorSeverity::Warn);
        assert!(
            pending.detail.contains("snapshot-backed and migrated"),
            "pending detail must name the snapshot+migrate path: {}",
            pending.detail
        );

        let newer = DoctorCheck::schema_version(Some(5), 4, 1);
        assert_eq!(newer.status, DoctorStatus::Fail);
        assert_eq!(newer.severity, DoctorSeverity::Fail);
        assert!(
            newer.detail.contains("schema stays up on downgrade"),
            "newer detail must state the downgrade consequence: {}",
            newer.detail
        );
        assert_eq!(newer.next_steps.len(), 1);
        assert_eq!(newer.next_steps[0].id, "upgrade-strixd");

        let below_floor = DoctorCheck::schema_version(Some(0), 4, 1);
        assert_eq!(below_floor.status, DoctorStatus::Fail);

        let unreadable = DoctorCheck::schema_version_unreadable("boom".to_string(), 4, 1);
        assert_eq!(unreadable.status, DoctorStatus::Fail);
        assert!(
            unreadable.evidence.iter().any(|line| line == "boom"),
            "unreadable error must be evidence: {:?}",
            unreadable.evidence
        );
    }

    #[test]
    fn doctor_fails_without_kfd_and_render_devices() {
        let fixture = pass_fixture();
        fs::remove_file(fixture.dev.join("kfd")).expect("remove kfd fixture");
        fs::remove_dir_all(fixture.dev.join("dri")).expect("remove dri fixture");
        let report = run_doctor(&fixture);
        assert!(!report.ok);
        let kfd = check_named(&report, "dev_kfd");
        assert_eq!(kfd.status, DoctorStatus::Fail);
        // S-18: no /dev/kfd is one of the two critical findings.
        assert_eq!(kfd.severity, DoctorSeverity::Critical);
        assert_eq!(kfd.next_steps[0].id, "install-amdgpu-driver");
        assert_eq!(kfd.next_steps[0].command, None);
        assert!(!kfd.fixable);
        assert_eq!(
            check_named(&report, "dev_dri_render").status,
            DoctorStatus::Fail
        );
        assert_eq!(
            check_named(&report, "dev_dri_render").severity,
            DoctorSeverity::Fail
        );
        assert_eq!(
            check_named(&report, "render_node_char_device").status,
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
        let entry = check_named(&report, "ttm_pages_limit");
        assert_eq!(entry.status, DoctorStatus::Warn);
        assert_eq!(entry.severity, DoctorSeverity::Warn);
        assert_eq!(entry.confidence, DoctorConfidence::High);
        // S-18: the actionable steps reuse the setup_plan ids
        // (in plan order) with commands rendered from the same
        // argv arrays setup_plan builds.
        let step_ids: Vec<&str> = entry
            .next_steps
            .iter()
            .map(|step| step.id.as_str())
            .collect();
        assert_eq!(step_ids, vec![SETUP_STEP_TTM_CONF, SETUP_STEP_TTM_APPLY]);
        let plan = setup_plan("<user>");
        assert_eq!(
            entry.next_steps[0].command.as_deref(),
            Some(plan.commands[0].argv.join(" ").as_str())
        );
        assert_eq!(
            entry.next_steps[1].command.as_deref(),
            Some(plan.commands[1].argv.join(" ").as_str())
        );
        // Regression (#112 review): the tee step must carry the
        // required stdin (same content `setup_plan` feeds it), or
        // an operator running the displayed command waits on
        // stdin instead of getting the promised configuration.
        let step0 = serde_json::to_value(&entry.next_steps[0]).expect("step serializes");
        assert_eq!(
            step0["stdin"].as_str(),
            Some(MODPROBE_TTM_CONTENT),
            "ttm conf step must carry its required stdin: {step0}"
        );
        assert_eq!(
            step0["stdin"].as_str(),
            plan.commands[0].stdin.as_deref(),
            "doctor stdin must mirror setup_plan stdin"
        );
        assert!(entry.fixable);
        assert!(report.ok, "a Warn must not fail the report");

        fixture
            .root
            .write("sys/module/ttm/parameters/pages_limit", "many\n");
        let report = run_doctor(&fixture);
        let entry = check_named(&report, "ttm_pages_limit");
        assert_eq!(entry.status, DoctorStatus::Fail);
        assert_eq!(entry.severity, DoctorSeverity::Fail);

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
        let amd = check_named(&report, "amd_gpu_card");
        assert_eq!(amd.status, DoctorStatus::Fail);
        // S-18: no AMD card is critical, with a label-only
        // driver-install step (no distro command invented).
        assert_eq!(amd.severity, DoctorSeverity::Critical);
        assert_eq!(amd.next_steps[0].id, "install-amdgpu-driver");
        assert_eq!(amd.next_steps[0].command, None);
        assert!(!amd.fixable);
        assert!(
            amd.evidence
                .iter()
                .any(|line| line.contains("class/drm") && line.contains("0x1002")),
            "evidence must name the searched dir: {:?}",
            amd.evidence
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
        let entry = check_named(&report, "container_runtime");
        assert_eq!(entry.status, DoctorStatus::Warn);
        assert_eq!(entry.severity, DoctorSeverity::Warn);
        // Inferred from the PATH walk finding nothing: medium.
        assert_eq!(entry.confidence, DoctorConfidence::Medium);
        assert!(
            entry.evidence.iter().any(|line| line.contains("PATH")),
            "evidence must name the searched PATH: {:?}",
            entry.evidence
        );
        assert_eq!(entry.next_steps[0].id, "install-container-runtime");
        assert_eq!(entry.next_steps[0].command, None);
        assert!(!entry.fixable);
    }

    #[test]
    fn doctor_warns_missing_groups_with_usermod_step() {
        let fixture = pass_fixture();
        // Drop `video` (39) from the user's groups.
        fixture
            .root
            .write("proc/self/status", "Name:\tstrixd\nGroups:\t1000 105 \n");
        let report = run_doctor(&fixture);
        let entry = check_named(&report, "user_groups");
        assert_eq!(entry.status, DoctorStatus::Warn);
        assert_eq!(entry.confidence, DoctorConfidence::High);
        assert_eq!(entry.next_steps.len(), 1);
        assert_eq!(entry.next_steps[0].id, SETUP_STEP_USER_GROUPS);
        // The `<user>` placeholder is preserved and shell-quoted.
        assert_eq!(
            entry.next_steps[0].command.as_deref(),
            Some("/usr/sbin/usermod -aG render,video '<user>'")
        );
        assert!(entry.fixable);
        assert!(report.ok, "a Warn must not fail the report");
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

    fn write_meminfo(root: &TestRoot, host_gib: u64) {
        let kib = host_gib * 1024 * 1024;
        root.write(
            "proc/meminfo",
            &format!("MemTotal:       {kib} kB\nMemAvailable:   {} kB\n", kib / 2),
        );
    }

    #[test]
    fn host_memory_fixture_hosts_track_without_summing_gpu_counters() {
        // S-02 acceptance: fixture hosts 32/64/128 GiB ceiling
        // tracks the host. The AMD fixture carries vram_total
        // 64 GiB + gtt_total 32 GiB on every host; summing any of
        // those with RAM would double-count on UMA, so the live
        // pool is exactly MemTotal on each fixture.
        for host_gib in [32_u64, 64, 128] {
            let root = TestRoot::new(&format!("hostmem-{host_gib}"));
            write_amd_card(&root, "sys/", "card1");
            write_meminfo(&root, host_gib);
            let host = HostMemoryReader::new(root.path.join("sys"), root.path.join("proc")).read();
            let host_bytes = host_gib * GIB_BYTES;
            assert_eq!(host.mem_total_bytes, Some(host_bytes), "{host_gib} GiB");
            assert_eq!(host.host_ram_bytes(), Some(host_bytes));
            assert_eq!(host.host_ram_gib(), Some(host_gib));
            assert_eq!(host.live_pool_bytes(), Some(host_bytes));
            assert_eq!(host.gtt_total_bytes, Some(34_359_738_368));
            assert_eq!(host.vram_total_bytes, Some(68_719_476_736));
            assert_eq!(host.cgroup_limit_bytes, None);
        }
    }

    #[test]
    fn host_memory_cgroup_chain_caps_pool_but_not_host_ram() {
        let root = TestRoot::new("hostmem-cgroup");
        write_meminfo(&root, 64);
        root.write(
            "proc/self/cgroup",
            "0::/user.slice/user-1000.slice/test.service\n",
        );
        root.write("sys/fs/cgroup/memory.max", "max\n");
        root.write(
            "sys/fs/cgroup/user.slice/memory.max",
            &format!("{}\n", 48 * GIB_BYTES),
        );
        root.write(
            "sys/fs/cgroup/user.slice/user-1000.slice/test.service/memory.max",
            "max\n",
        );
        let host = read_host_memory(&root.path.join("sys"), &root.path.join("proc"));
        assert_eq!(host.cgroup_limit_bytes, Some(48 * GIB_BYTES));
        assert_eq!(host.live_pool_bytes(), Some(48 * GIB_BYTES));
        // Host size for min_host_ram_gib stays the physical host.
        assert_eq!(host.host_ram_gib(), Some(64));

        // `..` components in the /proc path can never escape the
        // cgroup root. The trap sits exactly where an UNFILTERED
        // join would land (S-02 fix round, MINOR 4): cgroup_root
        // is `<root>/sys/fs/cgroup`, so joining `../../etc/evil`
        // resolves to `<root>/sys/etc/evil` — the earlier trap
        // at `<root>/etc/evil` was unreachable either way and
        // the test proved nothing. The filtered reader drops
        // the `..` components and reads only under cgroup_root,
        // where the chain for `etc/evil` finds nothing finite.
        root.write("proc/self/cgroup", "0::/../../etc/evil\n");
        root.write("sys/etc/evil/memory.max", &format!("{GIB_BYTES}\n"));
        let trap = root.path.join("sys/etc/evil/memory.max");
        assert!(trap.is_file(), "trap must exist at the escape target");
        let trapped = read_host_memory(&root.path.join("sys"), &root.path.join("proc"));
        assert_eq!(trapped.cgroup_limit_bytes, None);
    }

    /// Documented current behavior (S-02 fix round, MINOR 4): a
    /// symlink component under the cgroup root **is followed**
    /// by the plain `fs` reads. Accepted low risk — the live
    /// roots (`/sys/fs/cgroup`, `/proc`) are kernel-controlled,
    /// and containment here guards the lexical `..` supplied
    /// via `/proc/self/cgroup`, not symlink resolution under a
    /// trusted root (see `docs/NOTES.md`). This test pins that
    /// behavior so a change is a deliberate decision.
    #[cfg(unix)]
    #[test]
    fn host_memory_cgroup_symlink_component_is_followed() {
        let root = TestRoot::new("hostmem-cgroup-symlink");
        write_meminfo(&root, 64);
        root.write("proc/self/cgroup", "0::/linkdir\n");
        root.write("outside/memory.max", &format!("{}\n", 8 * GIB_BYTES));
        root.mkdir("sys/fs/cgroup");
        std::os::unix::fs::symlink(
            root.path.join("outside"),
            root.path.join("sys/fs/cgroup/linkdir"),
        )
        .expect("create cgroup symlink fixture");
        let host = read_host_memory(&root.path.join("sys"), &root.path.join("proc"));
        assert_eq!(host.cgroup_limit_bytes, Some(8 * GIB_BYTES));
    }

    #[test]
    fn host_memory_missing_and_garbage_counters_are_unknown_never_zero() {
        let root = TestRoot::new("hostmem-missing");
        let host = read_host_memory(&root.path.join("sys"), &root.path.join("proc"));
        assert_eq!(host, HostMemory::default());
        assert_eq!(host.live_pool_bytes(), None);
        assert_eq!(host.host_ram_gib(), None);

        for garbage in ["MemTotal:       lots kB\n", "MemTotal:       0 kB\n", ""] {
            root.write("proc/meminfo", garbage);
            let host = read_host_memory(&root.path.join("sys"), &root.path.join("proc"));
            assert_eq!(host.mem_total_bytes, None, "garbage {garbage:?}");
            assert_eq!(host.live_pool_bytes(), None);
        }

        // Non-AMD host: no card counters, MemTotal still reads.
        write_meminfo(&root, 32);
        let host = read_host_memory(&root.path.join("sys"), &root.path.join("proc"));
        assert_eq!(host.gtt_total_bytes, None);
        assert_eq!(host.vram_total_bytes, None);
        assert_eq!(host.live_pool_bytes(), Some(32 * GIB_BYTES));
    }

    #[test]
    fn parses_meminfo_and_cgroup_max_values() {
        assert_eq!(
            parse_meminfo_mem_total_bytes("MemTotal:       67108864 kB\nMemFree: 1 kB\n"),
            Some(64 * GIB_BYTES)
        );
        assert_eq!(parse_meminfo_mem_total_bytes("MemFree: 1 kB\n"), None);
        assert_eq!(parse_cgroup_memory_max("max\n"), None);
        assert_eq!(parse_cgroup_memory_max(""), None);
        assert_eq!(parse_cgroup_memory_max("garbage\n"), None);
        assert_eq!(parse_cgroup_memory_max("-5\n"), None);
        assert_eq!(parse_cgroup_memory_max("0\n"), None);
        assert_eq!(
            parse_cgroup_memory_max("1152921504606846976\n"),
            None,
            "2^60 is the unlimited sentinel, not a limit"
        );
        assert_eq!(
            parse_cgroup_memory_max(&format!("{}\n", 48 * GIB_BYTES)),
            Some(48 * GIB_BYTES)
        );
    }

    #[test]
    fn host_ram_gib_snap_within_3pct_else_floor() {
        // Regression (S-02 fix round, MAJOR): the snap band is 3%
        // below a power-of-two size with floor elsewhere — the
        // original 8% band admitted a 64-minimum recipe on a true
        // 63 GiB host.
        assert_eq!(host_ram_gib_from_bytes(64 * GIB_BYTES), 64);
        // Marketed 64 GiB host: 65519320 kB MemTotal (~62.48 GiB,
        // 2.4% below 64 — inside the 3% colonization band) → 64,
        // so a 64-minimum recipe is admitted as intended.
        assert_eq!(host_ram_gib_from_bytes(65_519_320 * 1024), 64);
        // True 63 GiB host: colonized MemTotal is ~61.5 GiB
        // (97.6% of 63), which is 3.9% below 64 — outside the
        // band — so it floors to 61 and a 64-minimum recipe is
        // refused (61 < 64).
        assert_eq!(host_ram_gib_from_bytes(61 * GIB_BYTES + GIB_BYTES / 2), 61);
        // Just below the 3% band edge (62.08 GiB for 64): floor.
        assert_eq!(host_ram_gib_from_bytes(62 * GIB_BYTES), 62);
        // 118 GiB is far below the 128 band edge (124.16 GiB):
        // floors to 118, so a 128-minimum recipe is refused.
        assert_eq!(host_ram_gib_from_bytes(118 * GIB_BYTES), 118);
        // Inside the 128 band (125 >= 124.16): marketed 128.
        assert_eq!(host_ram_gib_from_bytes(125 * GIB_BYTES), 128);
        // Non-band sizes floor — no nearest rounding (33.9 → 33,
        // never 34).
        assert_eq!(
            host_ram_gib_from_bytes(33 * GIB_BYTES + GIB_BYTES * 9 / 10),
            33
        );
        assert_eq!(host_ram_gib_from_bytes(56 * GIB_BYTES), 56);
        assert_eq!(host_ram_gib_from_bytes(100 * GIB_BYTES), 100);
        assert_eq!(host_ram_gib_from_bytes(0), 0);
    }

    #[test]
    fn doctor_warns_host_memory_when_counters_missing_but_stays_ok() {
        let fixture = pass_fixture();
        let pass_report = run_doctor(&fixture);
        let passing = check_named(&pass_report, "host_memory");
        assert_eq!(passing.status, DoctorStatus::Pass);
        // Pass detail must show the sampled MemTotal bytes so
        // operators see the truth behind the GiB figure.
        assert!(
            passing.detail.contains("68719476736"),
            "Pass detail must include sampled MemTotal bytes: {}",
            passing.detail
        );
        fs::remove_file(fixture.root.path.join("proc/meminfo")).expect("remove meminfo fixture");
        let report = run_doctor(&fixture);
        let entry = check_named(&report, "host_memory");
        assert_eq!(entry.status, DoctorStatus::Warn);
        assert!(
            entry.detail.contains("unknown"),
            "detail must say unknown: {}",
            entry.detail
        );
        assert!(
            entry.detail.contains("stands unchanged"),
            "with no pool known the ceiling really is unchanged: {}",
            entry.detail
        );
        // S-18: an unread counter is Warn with the unread path
        // in the evidence and never high confidence.
        assert_eq!(entry.id, "host_memory");
        assert_eq!(entry.severity, DoctorSeverity::Warn);
        assert_eq!(entry.confidence, DoctorConfidence::Medium);
        assert!(
            entry.evidence.iter().any(|line| line.contains("meminfo")),
            "evidence must name the unread path: {:?}",
            entry.evidence
        );
        assert!(entry.next_steps.is_empty(), "no pool known, no step");
        assert!(!entry.fixable);
        assert!(report.ok, "a Warn must not fail the report");
    }

    #[test]
    fn doctor_warns_cgroup_capped_when_memtotal_missing() {
        // Regression (S-02 fix round, MINOR 3): MemTotal missing
        // but a finite cgroup limit known — the ceiling IS
        // capped by the cgroup pool, so the Warn detail must
        // say "capped", not "stands unchanged".
        let fixture = pass_fixture();
        fs::remove_file(fixture.root.path.join("proc/meminfo")).expect("remove meminfo fixture");
        fixture
            .root
            .write("proc/self/cgroup", "0::/user.slice/test.service\n");
        fixture.root.write(
            "sys/fs/cgroup/user.slice/memory.max",
            &format!("{}\n", 48 * GIB_BYTES),
        );
        let report = run_doctor(&fixture);
        let entry = check_named(&report, "host_memory");
        assert_eq!(entry.status, DoctorStatus::Warn);
        assert!(
            entry.detail.contains("capped by live pool"),
            "detail must say the ceiling is cgroup-capped: {}",
            entry.detail
        );
        assert!(
            entry.detail.contains("finite cgroup"),
            "detail must name the cgroup source: {}",
            entry.detail
        );
        assert!(
            !entry.detail.contains("stands unchanged"),
            "detail must not claim unchanged when capped: {}",
            entry.detail
        );
        assert!(report.ok, "a Warn must not fail the report");
    }

    #[test]
    fn doctor_warns_host_memory_for_sub_gib_memtotal() {
        // Regression (S-02 fix round, MINOR 2): a sub-GiB
        // MemTotal floors to 0 GiB and must read as unknown
        // (Warn), never doctor Pass "0 GiB". The exact tiny
        // pool still caps the live pool.
        let fixture = pass_fixture();
        fixture
            .root
            .write("proc/meminfo", "MemTotal:       524288 kB\n");
        let host = read_host_memory(&fixture.sys, &fixture.root.path.join("proc"));
        assert_eq!(host.host_ram_gib(), None);
        assert_eq!(host.live_pool_bytes(), Some(512 * 1024 * 1024));
        let report = run_doctor(&fixture);
        let entry = check_named(&report, "host_memory");
        assert_eq!(entry.status, DoctorStatus::Warn);
        assert!(
            entry.detail.contains("capped by live pool 536870912 bytes"),
            "detail must report the tiny live pool: {}",
            entry.detail
        );
        // Regression (#112 review): MemTotal DID read (sub-GiB),
        // so evidence must report the measured bytes, not claim
        // meminfo unreadable/missing. `MemTotal 536870912 bytes`
        // (not mere live-pool mention) pins this.
        assert!(
            entry
                .evidence
                .iter()
                .any(|line| line.contains("MemTotal 536870912 bytes")),
            "evidence must report measured sub-GiB MemTotal: {:?}",
            entry.evidence
        );
        assert!(
            !entry
                .evidence
                .iter()
                .any(|line| line.contains("unreadable or missing")),
            "readable sub-GiB MemTotal must not be called unreadable: {:?}",
            entry.evidence
        );
        assert!(report.ok, "a Warn must not fail the report");
    }

    #[test]
    fn setup_plan_is_exact_argv_without_shell() {
        let plan = setup_plan("alice");
        assert_eq!(plan.commands.len(), 3);
        assert_eq!(
            plan.commands[0].argv,
            vec![
                SETUP_TEE_PROGRAM.to_owned(),
                "/etc/modprobe.d/strixd-ttm.conf".to_owned()
            ]
        );
        assert_eq!(
            plan.commands[0].stdin.as_deref(),
            Some("options ttm pages_limit=29637704\n")
        );
        assert_eq!(
            plan.commands[1].argv,
            vec![SETUP_MODPROBE_PROGRAM.to_owned(), "ttm".to_owned()]
        );
        assert_eq!(
            plan.commands[2].argv,
            vec![
                SETUP_USERMOD_PROGRAM.to_owned(),
                "-aG".to_owned(),
                "render,video".to_owned(),
                "alice".to_owned()
            ]
        );
        for command in &plan.commands {
            assert!(
                Path::new(&command.argv[0]).is_absolute(),
                "setup programs must be absolute trusted paths: {}",
                command.argv[0]
            );
        }
        for command in &plan.commands {
            assert!(!command.argv.iter().any(|arg| arg == "sh" || arg == "-c"));
            assert_ne!(command.description, "");
        }
        let anonymous = setup_plan("");
        assert_eq!(anonymous.commands[2].argv[3], "<user>");
    }

    #[test]
    fn live_used_total_prefers_gtt_then_vram_then_none() {
        // S-32: complete GTT pair wins over VRAM; incomplete
        // pairs are unknown (None), never partial zeros.
        let both = TelemetrySnapshot {
            gtt_used_bytes: Some(11),
            gtt_total_bytes: Some(100),
            vram_used_bytes: Some(22),
            vram_total_bytes: Some(200),
            ..TelemetrySnapshot::default()
        };
        assert_eq!(live_used_total(&both), Some((11, 100)));

        let vram_only = TelemetrySnapshot {
            vram_used_bytes: Some(22),
            vram_total_bytes: Some(200),
            ..TelemetrySnapshot::default()
        };
        assert_eq!(live_used_total(&vram_only), Some((22, 200)));

        let partial_gtt = TelemetrySnapshot {
            gtt_used_bytes: Some(11),
            vram_used_bytes: Some(22),
            vram_total_bytes: Some(200),
            ..TelemetrySnapshot::default()
        };
        assert_eq!(live_used_total(&partial_gtt), Some((22, 200)));

        assert_eq!(live_used_total(&TelemetrySnapshot::default()), None);
    }

    #[test]
    fn host_memory_guard_parses_and_exposes_gpu_usable_free() {
        let root = TestRoot::new("guard-parse");
        root.write(
            "proc/meminfo",
            "MemTotal:       67108864 kB\nMemFree:        8388608 kB\nMemAvailable:   16777216 kB\nCmaFree:        1048576 kB\n",
        );
        root.write(
            "proc/buddyinfo",
            "Node 0, zone   Normal        1 1 1 1 1 1 1 1 1 4096\n",
        );
        let host = read_host_memory(&root.path.join("sys"), &root.path.join("proc"));
        assert_eq!(host.mem_free_bytes, Some(8 * GIB_BYTES));
        assert_eq!(host.mem_available_bytes, Some(16 * GIB_BYTES));
        assert_eq!(host.cma_free_bytes, Some(GIB_BYTES));
        assert_eq!(host.gpu_usable_free_bytes(), Some(7 * GIB_BYTES));
        assert_eq!(host.mem_available_minus_cma_bytes(), Some(15 * GIB_BYTES));
        assert_eq!(
            host.order9_free_bytes,
            Some(4096 * guard::ORDER9_BLOCK_BYTES)
        );
    }

    #[test]
    fn live_guard_reader_matches_host_memory_and_unknown_when_missing() {
        let root = TestRoot::new("guard-live-read");
        root.write(
            "proc/meminfo",
            "MemTotal:       67108864 kB\nMemFree:        8388608 kB\nMemAvailable:   16777216 kB\nCmaFree:        1048576 kB\n",
        );
        root.write(
            "proc/buddyinfo",
            "Node 0, zone   Normal        1 1 1 1 1 1 1 1 1 4096\n",
        );
        let (gpu_usable, order9) = guard::read_host_guard_fields(&root.path.join("proc"));
        assert_eq!(gpu_usable, Some(7 * GIB_BYTES));
        assert_eq!(order9, Some(4096 * guard::ORDER9_BLOCK_BYTES));
        let missing = TestRoot::new("guard-live-missing");
        assert_eq!(
            guard::read_host_guard_fields(&missing.path.join("proc")),
            (None, None)
        );
    }

    #[test]
    fn doctor_host_memory_guard_warns_below_reserve_or_buddy_floor() {
        let fixture = pass_fixture();
        let report = run_doctor(&fixture);
        let entry = check_named(&report, "host_memory_guard");
        assert_eq!(entry.status, DoctorStatus::Pass);
        assert_eq!(entry.severity, DoctorSeverity::Ok);
        assert!(
            entry
                .evidence
                .iter()
                .any(|line| line.contains("gfx1151 remap TLB hazard")),
            "guard evidence must carry the remap hazard note: {:?}",
            entry.evidence
        );

        // MemFree-CmaFree below the 4 GiB default reserve warns.
        fixture.root.write(
            "proc/meminfo",
            "MemTotal:       67108864 kB\nMemFree:        3145728 kB\nMemAvailable:   33554432 kB\nCmaFree:        1048576 kB\n",
        );
        let report = run_doctor(&fixture);
        let entry = check_named(&report, "host_memory_guard");
        assert_eq!(entry.status, DoctorStatus::Warn);
        assert_eq!(entry.severity, DoctorSeverity::Warn);
        // 3 GiB - 1 GiB = 2 GiB usable, below 4 GiB.
        assert!(entry.detail.contains("reserve"), "{}", entry.detail);
        assert!(
            entry
                .evidence
                .iter()
                .any(|line| line.contains("MemFree-CmaFree 2147483648 bytes")),
            "{:?}",
            entry.evidence
        );
        assert!(!entry.fixable);
        assert!(report.ok, "guard Warn must not fail doctor report");

        // Restore ample MemFree but fragment buddyinfo below margin.
        fixture.root.write(
            "proc/meminfo",
            "MemTotal:       67108864 kB\nMemFree:        50331648 kB\nMemAvailable:   52428800 kB\nCmaFree:        0 kB\n",
        );
        fixture.root.write(
            "proc/buddyinfo",
            "Node 0, zone   Normal        1 1 1 1 1 1 1 1 1 64\n",
        );
        let report = run_doctor(&fixture);
        let entry = check_named(&report, "host_memory_guard");
        assert_eq!(entry.status, DoctorStatus::Warn);
        assert!(entry.detail.contains("order-9"), "{}", entry.detail);
        assert!(entry.detail.contains("margin"), "{}", entry.detail);
        assert!(report.ok);

        // Missing counters: Warn Medium, never Fail, never panics.
        fs::remove_file(fixture.root.path.join("proc/meminfo")).expect("remove meminfo");
        fs::remove_file(fixture.root.path.join("proc/buddyinfo")).expect("remove buddyinfo");
        let report = run_doctor(&fixture);
        let entry = check_named(&report, "host_memory_guard");
        assert_eq!(entry.status, DoctorStatus::Warn);
        assert_eq!(entry.confidence, DoctorConfidence::Medium);
        assert!(entry.detail.contains("unknown"), "{}", entry.detail);
        assert!(report.ok);
    }
}
