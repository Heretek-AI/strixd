//! Errors returned by the `Tier Store` manager and downloader.

use std::path::PathBuf;

use thiserror::Error;

/// Errors from `Tier Store` resolution and resumable downloads.
#[derive(Debug, Error)]
pub enum RuntimeError {
    #[error("Tier Store directory is not configured for the requested tier")]
    TierNotConfigured,
    #[error("path escapes the Tier Store: {path}")]
    PathEscape {
        /// The offending path.
        path: PathBuf,
    },
    #[error("symlink rejected in Tier Store path: {path}")]
    SymlinkRejected {
        /// The offending path.
        path: PathBuf,
    },
    #[error("invalid URL: {0}")]
    InvalidUrl(String),
    #[error("SHA-256 mismatch: expected {expected}, actual {actual}")]
    Sha256Mismatch {
        /// Expected `SHA-256` hex digest.
        expected: String,
        /// Actual `SHA-256` hex digest of the downloaded bytes.
        actual: String,
    },
    #[error("invalid partial-content response for {url}: {detail}")]
    InvalidPartialContent {
        /// The requested URL.
        url: String,
        /// Why the partial response was rejected.
        detail: String,
    },
    #[error("incomplete download for {url}: expected {expected} bytes, got {actual}")]
    IncompleteDownload {
        /// The requested URL.
        url: String,
        /// Expected total length when the server reported one.
        expected: u64,
        /// Bytes actually written.
        actual: u64,
    },
    #[error("runner channel unavailable: runner {runner_id} has no {channel} release")]
    ChannelUnavailable {
        /// Registry `id` of the selected `Runner` entry.
        runner_id: String,
        /// Requested `Channel` (`nightly` or `verified`).
        channel: String,
    },
    #[error("runner {runner_id} build b{actual} is below supports.min_build b{required}")]
    RunnerBuildBelowFloor {
        /// Registry `id` of the selected `Runner` entry.
        runner_id: String,
        /// `supports.min_build` floor the entry declares.
        required: u64,
        /// Parsed `b<N>` build from the selected release `version`.
        actual: u64,
    },
    #[error("ambiguous runner selection: {detail}")]
    AmbiguousRunner {
        /// Why the selection is ambiguous.
        detail: String,
    },
    #[error("runner not found: {detail}")]
    RunnerNotFound {
        /// What was searched for.
        detail: String,
    },
    #[error("invalid runner manifest: {0}")]
    InvalidManifest(String),
    #[error("invalid slot launch: {0}")]
    InvalidLaunch(String),
    #[error("health check timed out for {url} after {timeout_secs}s")]
    HealthTimeout {
        /// The health URL that never answered successfully.
        url: String,
        /// Timeout that elapsed, in seconds.
        timeout_secs: u64,
    },
    #[error("readiness probe failed for {url}: {detail}")]
    ReadinessFailed {
        /// The readiness URL that never answered ready.
        url: String,
        /// Why the probe was not satisfied (empty/garbage model
        /// list, transport failure, deadline, early child exit).
        detail: String,
    },
    #[error("sentinel completion failed: {detail}")]
    SentinelFailed {
        /// Why the opt-in sentinel completion was not coherent
        /// (transport failure, timeout, non-success status, or a
        /// response without a nonempty completion text).
        detail: String,
    },
    #[error(
        "memory budget exceeded: needed {needed_bytes} bytes, allocatable {allocatable_bytes} bytes, used {used_bytes} bytes, protected {protected_bytes} bytes, evictable {evictable_bytes} bytes, shortfall {shortfall_bytes} bytes"
    )]
    BudgetExceeded {
        /// Estimated unified-RAM bytes the new `Slot` would need
        /// (the raw `Recipe` estimate, without headroom; S-19).
        needed_bytes: u64,
        /// Effective allocatable ceiling for the host:
        /// `MemoryBudget::allocatable_bytes()` capped by the live
        /// host pool when known (S-02).
        allocatable_bytes: u64,
        /// Estimated bytes accounted to live `Slots` when rejected.
        used_bytes: u64,
        /// Bytes that can never be evicted at rejection time:
        /// pinned `Slots` plus in-use (`users > 0`) and pending
        /// `Slots` (S-19).
        protected_bytes: u64,
        /// Estimated bytes of evictable `Slots` (idle, unpinned,
        /// non-pending) at rejection time — the most a load could
        /// ever reclaim; `used_bytes == protected_bytes +
        /// evictable_bytes` over the retained `Slot` map (S-19).
        evictable_bytes: u64,
        /// Bytes still missing after evicting every evictable
        /// `Slot`: `(needed + headroom) - (allocatable -
        /// protected)`, saturating, so `> 0` exactly when the
        /// load was refused (S-19).
        shortfall_bytes: u64,
    },
    #[error(
        "insufficient host RAM for recipe {recipe_id}: requires at least \
         {min_host_ram_gib} GiB host RAM (min_host_ram_gib), host has \
         {host_ram_gib} GiB (host_ram_gib)"
    )]
    InsufficientHostRam {
        /// `Recipe` id whose `memory.min_host_ram_gib` was not met.
        recipe_id: String,
        /// `Recipe.memory.min_host_ram_gib` — the required host size.
        min_host_ram_gib: u64,
        /// Host RAM in `GiB` as injected at scheduler construction
        /// (the marketed-size conversion of `MemTotal`; see
        /// `strixd_sysfs::host_ram_gib_from_bytes`).
        host_ram_gib: u64,
    },
    #[error("host memory guard refused load for recipe {recipe_id}: {detail}")]
    HostMemoryGuard {
        /// `Recipe` id whose load was refused.
        recipe_id: String,
        /// Human-readable evidence naming measured bytes and thresholds.
        detail: String,
        /// Bytes the load requested against the guard (need + headroom).
        needed_bytes: u64,
        /// Measured `MemFree - CmaFree` in bytes, when known.
        gpu_usable_free_bytes: Option<u64>,
        /// Configured host reserve in bytes.
        reserve_bytes: u64,
        /// Measured order-9 buddy block bytes, when known.
        order9_free_bytes: Option<u64>,
        /// Configured contiguous-block margin in bytes.
        buddy_margin_bytes: u64,
    },
    #[error(
        "slot {slot_id} is crash-looping after repeated load failures; \
         retry after {retry_after_secs}s"
    )]
    CrashLooping {
        /// Identifier of the `Slot` whose loads are being throttled.
        slot_id: String,
        /// Seconds until the next spawn attempt may be made (`> 0`
        /// while the breaker is in backoff or parked; S-03).
        retry_after_secs: u64,
    },
    #[error("child termination unconfirmed for slot {slot_id}: {detail}")]
    TerminationUnconfirmed {
        /// Slot whose child could not be confirmed stopped.
        slot_id: String,
        /// Why termination could not be confirmed.
        detail: String,
    },
    #[error("slot not found: {slot_id}")]
    SlotNotFound {
        /// Identifier of the missing `Slot`.
        slot_id: String,
    },
    #[error(
        "insufficient disk space: required {required_bytes} bytes, available {available_bytes} bytes"
    )]
    InsufficientDisk {
        /// Remaining bytes needed for the download (after any resumable
        /// `.part` prefix is accounted for).
        required_bytes: u64,
        /// Free bytes available on the destination filesystem.
        available_bytes: u64,
    },
    #[error("destination is already being downloaded: {path}")]
    DestinationBusy {
        /// The contested destination path.
        path: PathBuf,
    },
    #[error("published bytes but completion persistence failed: {detail}")]
    PublishPersistFailed {
        /// The store error that prevented marking the row complete.
        detail: String,
    },

    #[error(transparent)]
    Http(#[from] reqwest::Error),
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Store(#[from] strixd_store::StoreError),
}
