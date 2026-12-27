//! Host memory guard for unified-memory Strix Halo hosts (MB-08).
//!
//! Adapted from `MBufo` `src/mem/ledger.{hpp,cpp}` and
//! `src/mem/remap_barrier.hpp` at commit
//! `235c2736e5a3eb2a1a9e14245f09733e7db81d3b3` (MIT; see
//! `THIRD_PARTY_NOTICES.md`).
//!
//! On unified-memory hosts `MemAvailable` includes reclaimable page cache and
//! CMA pages that GPU allocations cannot use, so a large `MemAvailable` can
//! still trigger compaction and GPU queue evictions. The guard uses
//! `MemFree - CmaFree` and free `/proc/buddyinfo` blocks of order ≥ 9
//! (2 MiB with 4 KiB base pages) above a configurable reserve floor
//! (default 4 GiB) plus a contiguous-block margin (default 512 MiB).
//!
//! The gfx1151 remap TLB hazard (see
//! `docs/strix-halo-memory-guard.md`) is a documented warning for engines
//! that remap GPU pages, not a strixd runtime gate.

use serde::{Deserialize, Serialize};

/// Bytes in one gibibyte (`1024^3`).
pub const GIB_BYTES: u64 = 1024 * 1024 * 1024;

/// Default host RAM left free above load admission (4 GiB).
pub const DEFAULT_HOST_RESERVE_BYTES: u64 = 4 * GIB_BYTES;

/// Default contiguous 2 MiB block margin reserved beyond the request
/// (512 MiB, 256 blocks of 2 MiB).
pub const DEFAULT_BUDDY_MARGIN_BYTES: u64 = 512 * 1024 * 1024;

/// Bytes in one order-9 block with 4 KiB base pages (2 MiB).
pub const ORDER9_BLOCK_BYTES: u64 = 2 * 1024 * 1024;

const fn default_reserve_bytes() -> u64 {
    DEFAULT_HOST_RESERVE_BYTES
}

const fn default_buddy_margin_bytes() -> u64 {
    DEFAULT_BUDDY_MARGIN_BYTES
}

/// Configurable host guard thresholds (`[host_guard]` in `config.toml`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HostGuardPolicy {
    #[serde(default = "default_reserve_bytes")]
    pub reserve_bytes: u64,
    #[serde(default = "default_buddy_margin_bytes")]
    pub buddy_margin_bytes: u64,
}

impl Default for HostGuardPolicy {
    fn default() -> Self {
        Self {
            reserve_bytes: DEFAULT_HOST_RESERVE_BYTES,
            buddy_margin_bytes: DEFAULT_BUDDY_MARGIN_BYTES,
        }
    }
}

impl HostGuardPolicy {
    /// Builds a policy with explicit thresholds.
    #[must_use]
    pub const fn new(reserve_bytes: u64, buddy_margin_bytes: u64) -> Self {
        Self {
            reserve_bytes,
            buddy_margin_bytes,
        }
    }
}

/// Live host counters the guard evaluates (`None` = unknown, never zero).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostGuardSnapshot {
    /// `MemFree - CmaFree` from `/proc/meminfo`, in bytes.
    #[serde(default)]
    pub gpu_usable_free_bytes: Option<u64>,
    /// Free blocks of order ≥ 9 from `/proc/buddyinfo`, in bytes.
    #[serde(default)]
    pub order9_free_bytes: Option<u64>,
}

impl HostGuardSnapshot {
    /// Builds a snapshot from optional measured counters.
    #[must_use]
    pub const fn new(gpu_usable_free_bytes: Option<u64>, order9_free_bytes: Option<u64>) -> Self {
        Self {
            gpu_usable_free_bytes,
            order9_free_bytes,
        }
    }

    /// True when at least one guard counter is known.
    #[must_use]
    pub const fn is_known(&self) -> bool {
        self.gpu_usable_free_bytes.is_some() || self.order9_free_bytes.is_some()
    }

    /// Idle host guard status without a load request (for `GET /api/v1/memory`).
    #[must_use]
    pub const fn status(&self, policy: HostGuardPolicy) -> HostGuardStatus {
        let gpu_usable_after_reserve_bytes = match self.gpu_usable_free_bytes {
            Some(free) => Some(free.saturating_sub(policy.reserve_bytes)),
            None => None,
        };
        let contiguous_after_margin_bytes = match self.order9_free_bytes {
            Some(blocks) => Some(blocks.saturating_sub(policy.buddy_margin_bytes)),
            None => None,
        };
        let free_ok = match self.gpu_usable_free_bytes {
            Some(free) => Some(free >= policy.reserve_bytes),
            None => None,
        };
        let contiguous_ok = match self.order9_free_bytes {
            Some(blocks) => Some(blocks >= policy.buddy_margin_bytes),
            None => None,
        };
        let ok = match (free_ok, contiguous_ok) {
            (Some(false), _) | (_, Some(false)) => Some(false),
            (Some(true), Some(true)) => Some(true),
            _ => None,
        };
        HostGuardStatus {
            gpu_usable_free_bytes: self.gpu_usable_free_bytes,
            order9_free_bytes: self.order9_free_bytes,
            reserve_bytes: policy.reserve_bytes,
            buddy_margin_bytes: policy.buddy_margin_bytes,
            gpu_usable_after_reserve_bytes,
            contiguous_after_margin_bytes,
            ok,
        }
    }

    /// Evaluate whether `request_bytes` can be admitted without host reclaim.
    ///
    /// Mirrors `MBufo` `CanCreatePagesWithoutReclaim`: `MemFree - CmaFree`
    /// must stay above `reserve_bytes + request_bytes`, and its order-9
    /// blocks must cover `buddy_margin_bytes + request_bytes`. Unknown
    /// counters do not refuse (unknown is never zero); a known counter below
    /// its floor does.
    #[must_use]
    pub const fn assess(&self, policy: HostGuardPolicy, request_bytes: u64) -> HostGuardAssessment {
        let free_ok = match self.gpu_usable_free_bytes {
            Some(free) => {
                Some(free >= policy.reserve_bytes && free - policy.reserve_bytes >= request_bytes)
            }
            None => None,
        };
        let contiguous_ok = match self.order9_free_bytes {
            Some(blocks) => Some(
                blocks >= policy.buddy_margin_bytes
                    && blocks - policy.buddy_margin_bytes >= request_bytes,
            ),
            None => None,
        };
        HostGuardAssessment {
            gpu_usable_free_bytes: self.gpu_usable_free_bytes,
            order9_free_bytes: self.order9_free_bytes,
            reserve_bytes: policy.reserve_bytes,
            buddy_margin_bytes: policy.buddy_margin_bytes,
            request_bytes,
            free_ok,
            contiguous_ok,
        }
    }
}

/// Result of evaluating the host guard for a load request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostGuardAssessment {
    pub gpu_usable_free_bytes: Option<u64>,
    pub order9_free_bytes: Option<u64>,
    pub reserve_bytes: u64,
    pub buddy_margin_bytes: u64,
    pub request_bytes: u64,
    /// `None` when the counter is unknown.
    pub free_ok: Option<bool>,
    /// `None` when the counter is unknown.
    pub contiguous_ok: Option<bool>,
}

impl HostGuardAssessment {
    /// True only when a *known* counter fails its floor for this request.
    #[must_use]
    pub const fn refuses(&self) -> bool {
        matches!(self.free_ok, Some(false)) || matches!(self.contiguous_ok, Some(false))
    }

    /// Human-readable evidence naming measured bytes and thresholds.
    #[must_use]
    pub fn reason(&self) -> String {
        let free = self
            .gpu_usable_free_bytes
            .map_or_else(|| "unknown".to_owned(), |bytes| format!("{bytes} bytes"));
        let blocks = self
            .order9_free_bytes
            .map_or_else(|| "unknown".to_owned(), |bytes| format!("{bytes} bytes"));
        let mut parts = Vec::new();
        if self.free_ok == Some(false) {
            parts.push(format!(
                "MemFree-CmaFree {free} cannot cover reserve {} + request {} bytes",
                self.reserve_bytes, self.request_bytes
            ));
        }
        if self.contiguous_ok == Some(false) {
            parts.push(format!(
                "order-9 free blocks {blocks} cannot cover margin {} + request {} bytes",
                self.buddy_margin_bytes, self.request_bytes
            ));
        }
        if parts.is_empty() {
            format!(
                "host guard ok (MemFree-CmaFree {free}, reserve {}, request {}; order-9 blocks {blocks}, margin {})",
                self.reserve_bytes, self.request_bytes, self.buddy_margin_bytes
            )
        } else {
            format!(
                "host memory guard refused ({}); gfx1151 remap TLB hazard note in docs/strix-halo-memory-guard.md",
                parts.join("; ")
            )
        }
    }
}

/// Host memory status exported by `GET /api/v1/memory` (PB-02 delta).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostGuardStatus {
    pub gpu_usable_free_bytes: Option<u64>,
    pub order9_free_bytes: Option<u64>,
    pub reserve_bytes: u64,
    pub buddy_margin_bytes: u64,
    pub gpu_usable_after_reserve_bytes: Option<u64>,
    pub contiguous_after_margin_bytes: Option<u64>,
    /// `None` when neither counter is known; `Some(false)` when a known
    /// counter is below its floor.
    pub ok: Option<bool>,
}

#[cfg(test)]
mod tests {
    use super::*;

    const GIB: u64 = GIB_BYTES;

    #[test]
    fn defaults_are_four_gib_reserve_and_512_mib_margin() {
        let policy = HostGuardPolicy::default();
        assert_eq!(policy.reserve_bytes, 4 * GIB);
        assert_eq!(policy.buddy_margin_bytes, 512 * 1024 * 1024);
        assert_eq!(DEFAULT_HOST_RESERVE_BYTES, 4 * GIB);
        assert_eq!(ORDER9_BLOCK_BYTES, 2 * 1024 * 1024);
    }

    #[test]
    fn adequate_host_passes_and_exact_boundaries_pass() {
        let policy = HostGuardPolicy::default();
        let snapshot = HostGuardSnapshot::new(Some(8 * GIB), Some(8 * GIB));
        let assessment = snapshot.assess(policy, 2 * GIB);
        assert!(!assessment.refuses());
        assert_eq!(assessment.free_ok, Some(true));
        assert_eq!(assessment.contiguous_ok, Some(true));
        assert!(assessment.reason().contains("host guard ok"));

        // Exact equality is admitted: 4 GiB reserve + 2 GiB request.
        let exact_free = HostGuardSnapshot::new(Some(6 * GIB), Some(512 * 1024 * 1024 + 2 * GIB));
        assert!(!exact_free.assess(policy, 2 * GIB).refuses());
    }

    #[test]
    fn refuses_below_reserve_and_when_request_exceeds_free_minus_reserve() {
        let policy = HostGuardPolicy::default();
        let below_floor = HostGuardSnapshot::new(Some(3 * GIB), Some(8 * GIB));
        let assessment = below_floor.assess(policy, 0);
        assert!(assessment.refuses());
        assert_eq!(assessment.free_ok, Some(false));
        assert!(assessment.reason().contains("reserve"));

        // 6 GiB free covers the 4 GiB reserve but not a 3 GiB request.
        let tight = HostGuardSnapshot::new(Some(6 * GIB), Some(8 * GIB));
        let assessment = tight.assess(policy, 3 * GIB);
        assert!(assessment.refuses());
        assert!(assessment.reason().contains("request 3221225472"));
        assert!(!tight.assess(policy, 2 * GIB).refuses());
    }

    #[test]
    fn refuses_low_or_insufficient_order9_blocks() {
        let policy = HostGuardPolicy::default();
        let margin = policy.buddy_margin_bytes;

        let fragmented = HostGuardSnapshot::new(Some(32 * GIB), Some(margin - ORDER9_BLOCK_BYTES));
        let assessment = fragmented.assess(policy, 0);
        assert!(assessment.refuses());
        assert_eq!(assessment.contiguous_ok, Some(false));
        assert!(assessment.reason().contains("order-9"));

        let tight = HostGuardSnapshot::new(Some(32 * GIB), Some(margin + GIB));
        assert!(tight.assess(policy, 2 * GIB).refuses());
        assert!(!tight.assess(policy, GIB).refuses());
    }

    #[test]
    fn unknown_counters_never_refuse_and_custom_policy_is_honored() {
        let policy = HostGuardPolicy::default();
        let unknown = HostGuardSnapshot::default();
        let assessment = unknown.assess(policy, 100 * GIB);
        assert!(!assessment.refuses());
        assert_eq!(assessment.free_ok, None);
        assert_eq!(assessment.contiguous_ok, None);
        assert!(!unknown.is_known());
        let status = unknown.status(policy);
        assert_eq!(status.ok, None);

        // Only free known: a pass does not claim the unknown dimension passed.
        let partial = HostGuardSnapshot::new(Some(32 * GIB), None);
        assert!(!partial.assess(policy, GIB).refuses());
        assert_eq!(partial.status(policy).ok, None);

        let custom = HostGuardPolicy::new(2 * GIB, 0);
        let snapshot = HostGuardSnapshot::new(Some(3 * GIB), Some(GIB));
        assert!(!snapshot.assess(custom, GIB).refuses());
        assert!(snapshot.assess(custom, 2 * GIB).refuses());
        assert_eq!(snapshot.status(custom).ok, Some(true));
    }

    #[test]
    fn status_reports_after_reserve_and_after_margin_values() {
        let policy = HostGuardPolicy::new(4 * GIB, 512 * 1024 * 1024);
        let snapshot = HostGuardSnapshot::new(Some(6 * GIB), Some(256 * 1024 * 1024));
        let status = snapshot.status(policy);
        assert_eq!(status.gpu_usable_after_reserve_bytes, Some(2 * GIB));
        assert_eq!(status.contiguous_after_margin_bytes, Some(0));
        assert_eq!(status.ok, Some(false));
        let json = serde_json::to_string(&status).expect("status serializes");
        assert!(json.contains("\"ok\":false"), "{json}");
        let round_trip: HostGuardStatus = serde_json::from_str(&json).expect("status deserializes");
        assert_eq!(round_trip, status);
    }

    #[test]
    fn extreme_request_bytes_saturate_without_panicking() {
        let policy = HostGuardPolicy::new(u64::MAX, u64::MAX);
        let snapshot = HostGuardSnapshot::new(Some(u64::MAX), Some(u64::MAX));
        assert!(snapshot.assess(policy, 1).refuses());
        assert!(!snapshot.assess(policy, 0).refuses());
        let status = snapshot.status(HostGuardPolicy::default());
        assert_eq!(status.ok, Some(true));
    }
}
