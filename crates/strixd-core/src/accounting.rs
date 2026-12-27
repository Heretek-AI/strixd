//! Demand-mapped session accounting (MB-08).
//!
//! Adapted from `MBufo` `src/mem/account.{hpp,cpp}` and
//! `src/mem/ledger.hpp` at commit
//! `235c2736e5a3eb2a1a9e14245f09733e7db81d3b3` (MIT; see
//! `THIRD_PARTY_NOTICES.md`). Pure arithmetic only — strixd does
//! not map GPU pages or own an Engine KV store; this module gives
//! the Memory Budget and fit API the closed-form session policy.

use serde::{Deserialize, Serialize};

/// How `sessions` sessions of `session_bytes` each fit in
/// `capacity` when `demand_bytes` of each are demand-mapped state
/// (K/V rows) that takes pages only as the session writes them.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionFitKind {
    /// Every session fits at full context: no cap, nothing changes.
    #[default]
    Fits,
    /// Not all sessions fit at full context, but every session's fixed
    /// state does, with room for at least one session at full context:
    /// the sessions share `cap_bytes` of demand-mapped state.
    Shared,
    /// Not even that: refuse the configuration.
    Refused,
}

/// Closed-form session-fit result (`MBufo` `FitSessions`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionFit {
    pub kind: SessionFitKind,
    /// Sessions that fit at full context; zero when none does or when
    /// `sessions`/`session_bytes` is zero.
    pub full_sessions: u64,
    /// With [`SessionFitKind::Shared`]: what the demand-mapped state of
    /// all sessions may take together. `0` for `Fits` and `Refused`.
    pub cap_bytes: u64,
}

impl SessionFitKind {
    /// Snake-case label used in fit API JSON.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Fits => "fits",
            Self::Shared => "shared",
            Self::Refused => "refused",
        }
    }
}

impl SessionFit {
    /// Result when `sessions <= full_sessions`.
    #[must_use]
    pub const fn fits(full_sessions: u64) -> Self {
        Self {
            kind: SessionFitKind::Fits,
            full_sessions,
            cap_bytes: 0,
        }
    }

    /// Result when the configuration cannot be served.
    #[must_use]
    pub const fn refused(full_sessions: u64) -> Self {
        Self {
            kind: SessionFitKind::Refused,
            full_sessions,
            cap_bytes: 0,
        }
    }
}

/// Decide how `sessions` sessions of `session_bytes` each fit in
/// `capacity` when each may demand-map up to `demand_bytes`.
///
/// Mirrors `MBufo`'s `FitSessions`:
///
/// - `sessions == 0` or `session_bytes == 0` returns
///   `Fits` with `full_sessions == 0` and `cap_bytes == 0`.
/// - If `sessions <= capacity / session_bytes`, every session fits at
///   full context (`Fits`); `full_sessions = capacity / session_bytes`.
/// - Otherwise `demand_bytes` is clamped to `session_bytes`; the
///   configuration is `Refused` when `demand_bytes == 0`, no full session
///   fits, the fixed state of all sessions does not fit, or the shared cap
///   is smaller than one session's demand.
/// - Otherwise (`Shared`),
///   `cap_bytes = full_sessions * session_bytes - sessions * fixed`.
#[must_use]
pub const fn fit_sessions(
    sessions: u64,
    session_bytes: u64,
    demand_bytes: u64,
    capacity: u64,
) -> SessionFit {
    if session_bytes == 0 || sessions == 0 {
        return SessionFit::fits(0);
    }
    let full_sessions = capacity / session_bytes;
    if sessions <= full_sessions {
        return SessionFit::fits(full_sessions);
    }
    let demand = if demand_bytes > session_bytes {
        session_bytes
    } else {
        demand_bytes
    };
    let fixed = session_bytes - demand;
    if demand == 0 || full_sessions == 0 || (fixed != 0 && sessions > capacity / fixed) {
        return SessionFit::refused(full_sessions);
    }
    let held = full_sessions.saturating_mul(session_bytes);
    let fixed_all = sessions.saturating_mul(fixed);
    if held < fixed_all {
        return SessionFit::refused(full_sessions);
    }
    let cap = held - fixed_all;
    if cap < demand {
        return SessionFit::refused(full_sessions);
    }
    SessionFit {
        kind: SessionFitKind::Shared,
        full_sessions,
        cap_bytes: cap,
    }
}

/// Promised-to-mapped state accounting snapshot (`MBufo` `StateLedger`).
///
/// A session may promise its full context as address space while only
/// written rows map physical pages. Budgets sized from free memory subtract
/// [`StateLedger::outstanding_bytes`] so promised-but-unwritten state stays
/// reserved for the session that may still grow into it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StateLedger {
    /// Bytes promised to state regions at full size.
    pub promised_bytes: u64,
    /// Bytes of those regions backed by mapped physical pages.
    pub mapped_bytes: u64,
    /// Physical pages created ahead of use and not mapped yet.
    pub pooled_bytes: u64,
}

impl StateLedger {
    /// Builds a ledger snapshot from its three counters.
    #[must_use]
    pub const fn new(promised_bytes: u64, mapped_bytes: u64, pooled_bytes: u64) -> Self {
        Self {
            promised_bytes,
            mapped_bytes,
            pooled_bytes,
        }
    }

    /// Promised bytes not yet committed: promised minus mapped minus
    /// pooled, never negative.
    #[must_use]
    pub const fn outstanding_bytes(&self) -> u64 {
        self.promised_bytes
            .saturating_sub(self.mapped_bytes.saturating_add(self.pooled_bytes))
    }

    /// Promised bytes not mapped (includes pooled pages).
    #[must_use]
    pub const fn unmapped_bytes(&self) -> u64 {
        self.promised_bytes.saturating_sub(self.mapped_bytes)
    }

    /// `available_bytes` less the promised-but-uncommitted state
    /// (`MBufo` `LessOutstanding`), saturating at zero.
    #[must_use]
    pub const fn available_less_outstanding(&self, available_bytes: u64) -> u64 {
        available_bytes.saturating_sub(self.outstanding_bytes())
    }

    /// Compact promised-vs-mapped view for status DTOs.
    #[must_use]
    pub const fn promised_vs_mapped(&self) -> PromisedVsMapped {
        PromisedVsMapped {
            promised_bytes: self.promised_bytes,
            mapped_bytes: self.mapped_bytes,
            outstanding_bytes: self.outstanding_bytes(),
        }
    }
}

/// Promised vs mapped bytes for status/observability surfaces.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PromisedVsMapped {
    pub promised_bytes: u64,
    pub mapped_bytes: u64,
    pub outstanding_bytes: u64,
}

#[cfg(test)]
mod tests {
    use super::*;

    const GIB: u64 = 1024 * 1024 * 1024;

    #[test]
    fn fits_when_all_sessions_fit_at_full_context() {
        let fit = fit_sessions(2, 10 * GIB, 4 * GIB, 25 * GIB);
        assert_eq!(fit.kind, SessionFitKind::Fits);
        assert_eq!(fit.full_sessions, 2);
        assert_eq!(fit.cap_bytes, 0);

        let exact = fit_sessions(3, 10 * GIB, 4 * GIB, 30 * GIB);
        assert_eq!(exact.kind, SessionFitKind::Fits);
        assert_eq!(exact.full_sessions, 3);
        assert_eq!(exact.cap_bytes, 0);
    }

    #[test]
    fn zero_session_and_zero_session_bytes_edges_are_fits_zero() {
        // MBufo returns the default SessionFit (kFits, 0, 0) for both.
        let no_sessions = fit_sessions(0, 10 * GIB, 4 * GIB, 100 * GIB);
        assert_eq!(no_sessions, SessionFit::fits(0));
        assert_eq!(no_sessions.kind, SessionFitKind::Fits);

        let no_bytes = fit_sessions(4, 0, 4 * GIB, 100 * GIB);
        assert_eq!(no_bytes, SessionFit::fits(0));
        assert_eq!(no_bytes.kind, SessionFitKind::Fits);
    }

    #[test]
    fn shared_cap_matches_closed_form() {
        // 4 sessions x 100 GiB, 25 GiB fixed + 75 GiB demand, 250 GiB cap:
        // full_sessions = 2, held = 200, fixed_all = 100, cap = 100 >= 75.
        let fit = fit_sessions(4, 100 * GIB, 75 * GIB, 250 * GIB);
        assert_eq!(fit.kind, SessionFitKind::Shared);
        assert_eq!(fit.full_sessions, 2);
        assert_eq!(fit.cap_bytes, 100 * GIB);
        // Fixed state of all sessions plus the cap equals the held memory.
        assert_eq!(fit.cap_bytes + 4 * (100 * GIB - 75 * GIB), 2 * 100 * GIB);

        // Denser packing: 350 GiB holds three full sessions; cap = 200 too.
        let wider = fit_sessions(4, 100 * GIB, 75 * GIB, 350 * GIB);
        assert_eq!(wider.kind, SessionFitKind::Shared);
        assert_eq!(wider.full_sessions, 3);
        assert_eq!(wider.cap_bytes, 200 * GIB);
    }

    #[test]
    fn demand_above_session_bytes_is_clamped_to_session_size() {
        // demand == session_bytes means fixed == 0; cap = full * session.
        let fit = fit_sessions(3, 10 * GIB, 99 * GIB, 20 * GIB);
        assert_eq!(fit.kind, SessionFitKind::Shared);
        assert_eq!(fit.full_sessions, 2);
        assert_eq!(fit.cap_bytes, 20 * GIB);
    }

    #[test]
    fn refuses_when_policy_cannot_serve_the_configuration() {
        // No full session fits.
        let none = fit_sessions(4, 10 * GIB, 4 * GIB, 5 * GIB);
        assert_eq!(none.kind, SessionFitKind::Refused);
        assert_eq!(none.full_sessions, 0);
        assert_eq!(none.cap_bytes, 0);

        // demand == 0 cannot share a cap.
        let no_demand = fit_sessions(3, 10 * GIB, 0, 15 * GIB);
        assert_eq!(no_demand.kind, SessionFitKind::Refused);
        assert_eq!(no_demand.full_sessions, 1);

        // Fixed state of all sessions exceeds capacity.
        let fixed_too_big = fit_sessions(5, 10 * GIB, 5 * GIB, 20 * GIB);
        assert_eq!(fixed_too_big.kind, SessionFitKind::Refused);
        assert_eq!(fixed_too_big.full_sessions, 2);

        // Shared cap smaller than one session's demand: one full session
        // held = 10 GiB, fixed for two sessions = 8 GiB, cap = 2 GiB < 6 GiB.
        let cap_too_small = fit_sessions(2, 10 * GIB, 6 * GIB, 15 * GIB);
        assert_eq!(cap_too_small.kind, SessionFitKind::Refused);
        assert_eq!(cap_too_small.full_sessions, 1);
    }

    #[test]
    fn large_u64_inputs_do_not_panic_or_wrap() {
        let max = fit_sessions(u64::MAX, 1, 1, u64::MAX);
        assert_eq!(max.kind, SessionFitKind::Fits);
        assert_eq!(max.full_sessions, u64::MAX);

        let huge = fit_sessions(u64::MAX, 2, 1, u64::MAX);
        assert_eq!(huge.kind, SessionFitKind::Refused);
        assert_eq!(huge.full_sessions, u64::MAX / 2);

        let shared = fit_sessions(4, 1_000, 750, 2_500);
        assert_eq!(shared.kind, SessionFitKind::Shared);
        assert_eq!(shared.cap_bytes, 1_000);
    }

    #[test]
    fn state_ledger_tracks_promised_mapped_pooled_and_outstanding() {
        let ledger = StateLedger::new(100 * GIB, 30 * GIB, 10 * GIB);
        assert_eq!(ledger.outstanding_bytes(), 60 * GIB);
        assert_eq!(ledger.unmapped_bytes(), 70 * GIB);
        assert_eq!(ledger.available_less_outstanding(80 * GIB), 20 * GIB);
        assert_eq!(ledger.available_less_outstanding(50 * GIB), 0);
        assert_eq!(
            ledger.promised_vs_mapped(),
            PromisedVsMapped {
                promised_bytes: 100 * GIB,
                mapped_bytes: 30 * GIB,
                outstanding_bytes: 60 * GIB,
            }
        );

        // Over-mapped and over-committed inputs saturate at zero.
        let over = StateLedger::new(10, 20, 5);
        assert_eq!(over.outstanding_bytes(), 0);
        assert_eq!(over.unmapped_bytes(), 0);
        assert_eq!(over.available_less_outstanding(0), 0);

        let pool_overflow = StateLedger::new(u64::MAX, u64::MAX, 1);
        assert_eq!(pool_overflow.outstanding_bytes(), 0);
    }
}
