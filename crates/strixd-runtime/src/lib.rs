//! Runtime support for `strixd`: `Tier Store` resolution, the
//! resumable `SHA-256`-verified downloader, the `Runner` registry
//! client, per-`Engine` launch adapters, the single-`Slot`
//! supervisor, and the multi-`Slot` LRU scheduler.
//!
//! The downloader streams into a `.part` sibling of the destination
//! inside the `Tier Store`, resumes with HTTP `Range` requests, and
//! atomically renames the finished file into place.

mod adapters;
mod downloader;
mod error;
mod reconcile;
mod registry;
mod scheduler;
mod supervisor;
mod tier_store;

pub use adapters::{
    ContainerRuntime, CrucibleAdapter, EngineAdapter, GufoAdapter, LaunchCommand, LaunchComponents,
    LaunchRequest, LibosmosAdapter, LlamaCppAdapter, ProjectMayaAdapter, ReadinessProbeKind,
    ResolvedOverlay, adapter_for, crucible_adapter, gufo_adapter, libosmos_adapter,
    llama_cpp_adapter, project_maya_adapter,
};
pub use downloader::{
    DownloadProgress, Downloader, ensure_disk_space, hf_resolve_url, required_download_bytes,
    resumable_prefix_len,
};
pub use error::RuntimeError;
pub use reconcile::{OrphanCleanup, reconcile_orphan_slot_pids};
pub use registry::RunnerRegistryClient;
pub use scheduler::{
    AdapterFactory, AdmissionPlan, BeginLoad, DEFAULT_SLOT_PRIORITY, EvictionCandidate,
    FitAssessment, FitVerdict, HostGuardProbe, LiveFootprint, LiveProbe, PendingUnloadEvent,
    PendingUnloadSchedule, SlotScheduler, estimated_bytes,
};
pub use supervisor::{SlotLaunch, SlotLogSnapshot, SlotSupervisor};
pub use tier_store::{MigrationOutcome, TierStoreManager, final_path, part_path};

use strixd_core::Engine;

/// Returns whether an `Engine` natively exposes the Anthropic `/v1/messages` API.
#[must_use]
pub const fn supports_native_anthropic(engine: Engine) -> bool {
    matches!(engine, Engine::ProjectMaya | Engine::CrucibleStrixHalo)
}

/// Returns whether an `Engine` natively exposes the `OpenAI`
/// Responses `/v1/responses` API. Only `gufo` (`MBufo`) has a
/// verified native implementation; the gateway translates
/// `/v1/responses` to `/v1/chat/completions` for every other engine.
#[must_use]
pub const fn supports_native_responses(engine: Engine) -> bool {
    matches!(engine, Engine::Gufo)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_anthropic_capabilities_match_engine_roster() {
        assert!(supports_native_anthropic(Engine::ProjectMaya));
        assert!(supports_native_anthropic(Engine::CrucibleStrixHalo));
        assert!(!supports_native_anthropic(Engine::Libosmos));
        assert!(!supports_native_anthropic(Engine::Gufo));
        assert!(!supports_native_anthropic(Engine::LlamaCpp));
    }

    #[test]
    fn native_responses_capabilities_match_engine_roster() {
        assert!(supports_native_responses(Engine::Gufo));
        assert!(!supports_native_responses(Engine::Libosmos));
        assert!(!supports_native_responses(Engine::ProjectMaya));
        assert!(!supports_native_responses(Engine::CrucibleStrixHalo));
        assert!(!supports_native_responses(Engine::LlamaCpp));
    }
}
