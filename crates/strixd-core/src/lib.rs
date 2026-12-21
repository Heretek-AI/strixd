use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Canonical upstream inference runtime supervised by `strixd`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Engine {
    Libosmos,
    ProjectMaya,
    Gufo,
    CrucibleStrixHalo,
    LlamaCpp,
}

/// Promotion tier in `runners.json`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Channel {
    #[default]
    Nightly,
    Verified,
}

/// Execution mode for a supervised `Slot`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ExecutionMode {
    #[default]
    Native,
    Container,
}

/// Split local storage layout for weights vs. `O_DIRECT` `NVMe` artifacts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TierStore {
    pub model_dir: PathBuf,
    pub nvme_tier_dir: Option<PathBuf>,
}

/// Unified-RAM ceiling governing concurrent `Slot` lifecycle.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryBudget {
    pub max_bytes: u64,
    pub reserve_bytes: u64,
}

impl MemoryBudget {
    /// Available unified-RAM bytes for active `Slots` after system reserve.
    #[must_use]
    pub const fn allocatable_bytes(self) -> u64 {
        self.max_bytes.saturating_sub(self.reserve_bytes)
    }
}

/// Declarative daemon configuration (`~/.config/strixd/config.toml`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StrixdConfig {
    pub bind_addr: String,
    pub default_channel: Channel,
    pub execution_mode: ExecutionMode,
    pub memory_budget: MemoryBudget,
    pub tier_store: TierStore,
}

impl Default for StrixdConfig {
    fn default() -> Self {
        Self {
            bind_addr: "127.0.0.1:8080".to_string(),
            default_channel: Channel::Nightly,
            execution_mode: ExecutionMode::Native,
            memory_budget: MemoryBudget {
                max_bytes: 110 * 1024 * 1024 * 1024,
                reserve_bytes: 8 * 1024 * 1024 * 1024,
            },
            tier_store: TierStore {
                model_dir: PathBuf::from(".local/share/strixd/models"),
                nvme_tier_dir: None,
            },
        }
    }
}

#[derive(Debug, Error)]
pub enum CoreError {
    #[error("failed to parse strixd config: {0}")]
    ConfigParse(#[from] toml::de::Error),
}

impl StrixdConfig {
    pub fn from_toml(raw: &str) -> Result<Self, CoreError> {
        Ok(toml::from_str(raw)?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn memory_budget_subtracts_reserve_safely() {
        let budget = MemoryBudget {
            max_bytes: 128,
            reserve_bytes: 16,
        };
        assert_eq!(budget.allocatable_bytes(), 112);

        let underflow = MemoryBudget {
            max_bytes: 8,
            reserve_bytes: 16,
        };
        assert_eq!(underflow.allocatable_bytes(), 0);
    }

    #[test]
    fn default_config_binds_localhost() {
        let cfg = StrixdConfig::default();
        assert_eq!(cfg.bind_addr, "127.0.0.1:8080");
        assert_eq!(cfg.default_channel, Channel::Nightly);
        assert_eq!(cfg.execution_mode, ExecutionMode::Native);
    }
}
