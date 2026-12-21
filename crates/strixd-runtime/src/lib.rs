use strixd_core::Engine;

/// Returns whether an `Engine` natively exposes the Anthropic `/v1/messages` API.
#[must_use]
pub const fn supports_native_anthropic(engine: Engine) -> bool {
    matches!(engine, Engine::ProjectMaya | Engine::CrucibleStrixHalo)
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
}
