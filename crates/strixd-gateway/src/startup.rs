//! Startup auto-load coordination (PB-09/MB-06): loads the persisted
//! `startup_models` set at boot, primary first, with per-entry
//! failures recorded and logged non-fatally.

use std::sync::{Arc, Mutex};

use serde::Serialize;
use strixd_core::{StartupModel, normalize_startup_models};
use tracing::warn;

use crate::SlotBackend;
use strixd_core::redaction::redact_log_line;

/// Outcome status for one startup auto-load entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum StartupOutcomeStatus {
    Pending,
    Loaded,
    Failed,
}

/// Per-entry startup load outcome, surfaced by
/// `GET /api/v1/startup-models` and the Doctor/readiness consumers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct StartupOutcome {
    pub model: String,
    pub primary: bool,
    pub status: StartupOutcomeStatus,
    pub error: Option<String>,
}

/// Orders normalized entries for boot: the primary loads first, then
/// the remaining entries in configured order.
#[must_use]
pub fn ordered_startup_models(entries: &[StartupModel]) -> Vec<StartupModel> {
    let normalized = normalize_startup_models(entries);
    let mut primary = Vec::new();
    let mut rest = Vec::new();
    for entry in normalized {
        if entry.primary {
            primary.push(entry);
        } else {
            rest.push(entry);
        }
    }
    primary.extend(rest);
    primary
}

/// Attempts to load every startup entry in order, updating `outcomes`
/// as each finishes. Per-entry failures are logged (redacted) and
/// returned as `Failed` outcomes — they never abort the remaining
/// entries or fail process startup.
pub async fn load_startup_models(
    backend: Arc<dyn SlotBackend>,
    entries: &[StartupModel],
    outcomes: Arc<Mutex<Vec<StartupOutcome>>>,
) -> Vec<StartupOutcome> {
    let ordered = ordered_startup_models(entries);
    if let Ok(mut guard) = outcomes.lock() {
        guard.clear();
        guard.extend(ordered.iter().map(|entry| StartupOutcome {
            model: entry.model.clone(),
            primary: entry.primary,
            status: StartupOutcomeStatus::Pending,
            error: None,
        }));
    }
    for (index, entry) in ordered.iter().enumerate() {
        let result = backend.ensure_loaded(&entry.model).await;
        let failure = match result {
            Ok(_) => None,
            Err(error) => {
                let message = redact_log_line(&error.to_string());
                warn!(
                    model = %entry.model,
                    error = %message,
                    "startup auto-load failed; continuing boot without this model"
                );
                Some(message)
            }
        };
        if let Ok(mut guard) = outcomes.lock()
            && let Some(outcome) = guard.get_mut(index)
        {
            outcome.status = if failure.is_none() {
                StartupOutcomeStatus::Loaded
            } else {
                StartupOutcomeStatus::Failed
            };
            outcome.error = failure;
        }
    }
    outcomes
        .lock()
        .map(|guard| guard.clone())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn primary_loads_first_then_remaining_in_order() {
        let ordered = ordered_startup_models(&[
            StartupModel {
                model: "a".to_string(),
                primary: false,
            },
            StartupModel {
                model: "b".to_string(),
                primary: true,
            },
            StartupModel {
                model: "c".to_string(),
                primary: false,
            },
        ]);
        let names: Vec<&str> = ordered.iter().map(|entry| entry.model.as_str()).collect();
        assert_eq!(names, vec!["b", "a", "c"]);
        assert!(ordered[0].primary);
        assert!(ordered[1..].iter().all(|entry| !entry.primary));
    }

    #[test]
    fn no_explicit_primary_promotes_first_entry() {
        let ordered = ordered_startup_models(&[
            StartupModel {
                model: "first".to_string(),
                primary: false,
            },
            StartupModel {
                model: "second".to_string(),
                primary: false,
            },
        ]);
        assert_eq!(ordered[0].model, "first");
        assert!(ordered[0].primary);
        assert_eq!(ordered[1].model, "second");
    }
}
