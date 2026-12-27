//! Host memory guard parsing (MB-08).
//!
//! Adapted from `MBufo` `src/mem/ledger.{hpp,cpp}` at commit
//! `235c2736e5a3eb2a1a9e14245f09733e7db81d3b3` (MIT; see
//! `THIRD_PARTY_NOTICES.md`).
//!
//! `MemAvailable` counts page cache and `CmaFree` pages that GPU
//! allocations cannot use; unified-memory admission therefore sizes the
//! usable free pool from `MemFree - CmaFree` and checks contiguous order-9
//! (2 MiB with 4 KiB base pages) blocks from `/proc/buddyinfo`.
//!
//! The constants mirror [`strixd_core::host_guard`] (this crate stays free
//! of core types by design; a gateway test pins the values equal).

/// Default host RAM reserve above load admission (4 GiB).
pub const DEFAULT_HOST_RESERVE_BYTES: u64 = 4 * 1024 * 1024 * 1024;
/// Default contiguous order-9 block margin beyond a request (512 MiB).
pub const DEFAULT_BUDDY_MARGIN_BYTES: u64 = 512 * 1024 * 1024;
/// One order-9 free block with 4 KiB base pages (2 MiB).
pub const ORDER9_BLOCK_BYTES: u64 = 4096 << 9;
/// Minimum buddy order counted as a contiguous 2 MiB page block.
pub const MIN_FREE_ORDER: usize = 9;
/// Warning text for engines that remap GPU pages on gfx1151 (advisory only;
/// see `docs/strix-halo-memory-guard.md`).
pub const GFX1151_REMAP_TLB_HAZARD_WARNING: &str = "gfx1151 remap TLB hazard: hipMemUnmap/hipMemMap keeps cached TLB translations until the device is idle or flushed; engines that remap KV state pages must settle/flush before reusing an address (docs/strix-halo-memory-guard.md)";

/// Raw guard counters parsed from `/proc/meminfo` (bytes, `None` = absent or
/// unparseable, never a fabricated zero).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MeminfoGuardCounters {
    pub mem_total_bytes: Option<u64>,
    pub mem_free_bytes: Option<u64>,
    pub mem_available_bytes: Option<u64>,
    pub cma_free_bytes: Option<u64>,
}

fn parse_kib_to_bytes(rest: &str) -> Option<u64> {
    let kib: u64 = rest.split_whitespace().next()?.parse().ok()?;
    kib.checked_mul(1024)
}

/// Parse `MemTotal`, `MemFree`, `MemAvailable` and `CmaFree` from
/// `/proc/meminfo` text. Missing or garbage fields stay `None`.
#[must_use]
pub fn parse_meminfo_guard_counters(content: &str) -> MeminfoGuardCounters {
    let mut counters = MeminfoGuardCounters::default();
    for line in content.lines() {
        let Some((key, rest)) = line.split_once(':') else {
            continue;
        };
        let value = parse_kib_to_bytes(rest);
        match key.trim() {
            "MemTotal" => counters.mem_total_bytes = value,
            "MemFree" => counters.mem_free_bytes = value,
            "MemAvailable" => counters.mem_available_bytes = value,
            "CmaFree" => counters.cma_free_bytes = value,
            _ => {}
        }
    }
    counters
}

/// `MemFree - CmaFree` in bytes; a missing `CmaFree` counts as zero, a
/// missing/garbage `MemFree` is `None`, and `CmaFree > MemFree` saturates at
/// zero (matching `MBufo` `ParseMeminfoFree`).
#[must_use]
pub fn parse_meminfo_free_minus_cma(content: &str) -> Option<u64> {
    let counters = parse_meminfo_guard_counters(content);
    counters
        .mem_free_bytes
        .map(|free| free.saturating_sub(counters.cma_free_bytes.unwrap_or(0)))
}

/// `MemAvailable - CmaFree` in bytes (`MBufo` `ParseMeminfoAvailable`).
#[must_use]
pub fn parse_meminfo_available_minus_cma(content: &str) -> Option<u64> {
    let counters = parse_meminfo_guard_counters(content);
    counters
        .mem_available_bytes
        .map(|available| available.saturating_sub(counters.cma_free_bytes.unwrap_or(0)))
}

/// Read `MemFree - CmaFree` and order-9 free block bytes from a
/// `/proc`-style directory (`meminfo`, `buddyinfo`). Missing or
/// unreadable counters stay `None`; this is the lightweight live read
/// used by load-admission probes.
#[must_use]
pub fn read_host_guard_fields(proc_root: &std::path::Path) -> (Option<u64>, Option<u64>) {
    let meminfo = std::fs::read_to_string(proc_root.join("meminfo")).ok();
    let counters = meminfo
        .as_deref()
        .map(parse_meminfo_guard_counters)
        .unwrap_or_default();
    let gpu_usable_free_bytes = counters
        .mem_free_bytes
        .map(|free| free.saturating_sub(counters.cma_free_bytes.unwrap_or(0)));
    let order9_free_bytes = std::fs::read_to_string(proc_root.join("buddyinfo"))
        .ok()
        .and_then(|content| parse_buddyinfo_order9_bytes(&content));
    (gpu_usable_free_bytes, order9_free_bytes)
}

/// Bytes in free blocks of order >= 9 over every zone in `/proc/buddyinfo`
/// text. Returns `None` when no zone line is present; malformed count tokens
/// stop that zone's count list (the parser never panics or wraps).
#[must_use]
pub fn parse_buddyinfo_order9_bytes(content: &str) -> Option<u64> {
    let mut saw_zone = false;
    let mut total: u128 = 0;
    for line in content.lines() {
        let Some(zone_position) = line.find("zone") else {
            continue;
        };
        let after_zone = &line[zone_position + 4..];
        let mut tokens = after_zone.split_whitespace();
        if tokens.next().is_none() {
            continue;
        }
        saw_zone = true;
        for (order, token) in tokens.enumerate() {
            let Ok(count) = token.parse::<u64>() else {
                break;
            };
            if order < MIN_FREE_ORDER {
                continue;
            }
            if order > 60 {
                break;
            }
            let block_bytes = u128::from(4096_u64) << order;
            total = total.saturating_add(u128::from(count).saturating_mul(block_bytes));
        }
    }
    if !saw_zone {
        return None;
    }
    Some(u64::try_from(total).unwrap_or(u64::MAX))
}

#[cfg(test)]
mod tests {
    use super::*;

    const GIB: u64 = 1024 * 1024 * 1024;

    #[test]
    fn meminfo_parse_guards_subtracts_cma_and_handles_missing_fields() {
        let content = "\
MemTotal:       67108864 kB
MemFree:        8388608 kB
MemAvailable:   16777216 kB
CmaFree:        1048576 kB
";
        let counters = parse_meminfo_guard_counters(content);
        assert_eq!(counters.mem_total_bytes, Some(64 * GIB));
        assert_eq!(counters.mem_free_bytes, Some(8 * GIB));
        assert_eq!(counters.mem_available_bytes, Some(16 * GIB));
        assert_eq!(counters.cma_free_bytes, Some(GIB));
        assert_eq!(parse_meminfo_free_minus_cma(content), Some(7 * GIB));
        assert_eq!(parse_meminfo_available_minus_cma(content), Some(15 * GIB));

        // Missing CmaFree counts as zero (not unknown) when MemFree reads.
        let no_cma = "MemTotal: 1048576 kB\nMemFree: 524288 kB\n";
        assert_eq!(
            parse_meminfo_free_minus_cma(no_cma),
            Some(512 * 1024 * 1024)
        );
        // CmaFree greater than MemFree saturates at zero.
        let over = "MemFree: 1024 kB\nCmaFree: 2048 kB\n";
        assert_eq!(parse_meminfo_free_minus_cma(over), Some(0));
        // Missing MemFree is unknown; garbage is unknown.
        assert_eq!(parse_meminfo_free_minus_cma("CmaFree: 1024 kB\n"), None);
        assert_eq!(parse_meminfo_free_minus_cma("MemFree: lots kB\n"), None);
        assert_eq!(parse_meminfo_available_minus_cma(""), None);
        // Overflowing kB values stay unknown rather than wrapping.
        assert_eq!(
            parse_meminfo_free_minus_cma("MemFree: 18446744073709551615 kB\n"),
            None
        );
    }

    #[test]
    fn buddyinfo_counts_order9_and_above_across_zones() {
        // Orders 0..=9: only the order-9 count (4096) contributes: 4096 * 2 MiB.
        let single = "Node 0, zone   Normal        1 2 3 4 5 6 7 8 9 4096\n";
        assert_eq!(
            parse_buddyinfo_order9_bytes(single),
            Some(4096 * ORDER9_BLOCK_BYTES)
        );

        // Multiple zones and orders >= 9 sum; lower orders are ignored.
        let multi = "\
Node 0, zone      DMA      0 0 0 0 0 0 0 0 0 100\n\
Node 0, zone   Normal     10 10 10 10 10 10 10 10 10 2048 8\n\
Node 0, zone  Movable      1 1 1 1 1 1 1 1 1 1\n";
        let expected = 100 * ORDER9_BLOCK_BYTES
            + 2048 * ORDER9_BLOCK_BYTES
            + 8 * (ORDER9_BLOCK_BYTES * 2)
            + ORDER9_BLOCK_BYTES;
        assert_eq!(parse_buddyinfo_order9_bytes(multi), Some(expected));
    }

    #[test]
    fn buddyinfo_missing_or_garbage_is_none_and_saturates() {
        assert_eq!(parse_buddyinfo_order9_bytes(""), None);
        assert_eq!(parse_buddyinfo_order9_bytes("not a buddyinfo line\n"), None);
        assert_eq!(parse_buddyinfo_order9_bytes("Node 0, zone\n"), None);
        // Malformed count stops the zone but keeps the valid prefix.
        let garbage_tail = "Node 0, zone Normal 0 0 0 0 0 0 0 0 0 1024 nope 999\n";
        assert_eq!(
            parse_buddyinfo_order9_bytes(garbage_tail),
            Some(1024 * ORDER9_BLOCK_BYTES)
        );
        let huge = format!(
            "Node 0, zone Normal 0 0 0 0 0 0 0 0 0 {} 18446744073709551615\n",
            u64::MAX
        );
        assert_eq!(parse_buddyinfo_order9_bytes(&huge), Some(u64::MAX));
    }
}
