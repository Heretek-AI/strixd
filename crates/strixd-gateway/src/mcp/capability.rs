//! Capability routing helpers for the `MCP` surface (`strixd_status`
//! readiness, organ-tool discovery and endpoint mapping). Split from
//! `mcp.rs` to keep the dispatcher module under the source-size
//! ratchet guideline without changing behavior.

use std::collections::BTreeMap;

use serde_json::{Value, json};
use strixd_core::{
    Assignment, Recipe, RecipeTask, Route, Slot, SlotState, ToolCapability, ToolDefaultsEntry,
    resolve_tool_params,
};

use super::McpPolicy;

#[derive(Debug, Clone)]
pub(super) struct Candidate {
    pub(super) alias: String,
    pub(super) assignment_name: String,
    pub(super) recipe_id: String,
    pub(super) task: RecipeTask,
}

pub(super) fn build_candidates(
    routes: &[Route],
    assignments: &[Assignment],
    recipes: &[Recipe],
) -> Vec<Candidate> {
    let mut out = Vec::new();
    for route in routes {
        let Some(assignment) = assignments
            .iter()
            .find(|assignment| assignment.name == route.assignment_name)
        else {
            continue;
        };
        let Some(recipe) = recipes
            .iter()
            .find(|recipe| recipe.id == assignment.recipe_id)
        else {
            continue;
        };
        out.push(Candidate {
            alias: route.alias.clone(),
            assignment_name: assignment.name.clone(),
            recipe_id: recipe.id.clone(),
            task: recipe.task,
        });
    }
    out.sort_by(|left, right| left.assignment_name.cmp(&right.assignment_name));
    out
}

pub(super) fn task_for_capability(capability: ToolCapability) -> RecipeTask {
    match capability {
        ToolCapability::Llm => RecipeTask::Llm,
        ToolCapability::Embedding => RecipeTask::Embedding,
        ToolCapability::Rerank => RecipeTask::Rerank,
        ToolCapability::Tts => RecipeTask::Tts,
        ToolCapability::Asr => RecipeTask::Asr,
        ToolCapability::Decision => RecipeTask::Decision,
        ToolCapability::Image => RecipeTask::Image,
    }
}

pub(super) fn organ_tool_for_capability(capability: ToolCapability) -> Option<&'static str> {
    match capability {
        ToolCapability::Embedding => Some("strixd_embed"),
        ToolCapability::Rerank => Some("strixd_rerank"),
        ToolCapability::Llm
        | ToolCapability::Tts
        | ToolCapability::Asr
        | ToolCapability::Decision
        | ToolCapability::Image => None,
    }
}

pub(super) fn endpoint_for_capability(capability: ToolCapability) -> &'static str {
    match capability {
        ToolCapability::Llm => "/v1/chat/completions",
        ToolCapability::Embedding => "/v1/embeddings",
        ToolCapability::Rerank => "/v1/rerank",
        ToolCapability::Tts => "/v1/audio/speech",
        ToolCapability::Asr => "/v1/audio/transcriptions",
        ToolCapability::Decision => "/v1/systemone",
        ToolCapability::Image => "/v1/images/generations",
    }
}

pub(super) fn slot_ready(slots: &[Slot], recipe_id: &str) -> bool {
    slots
        .iter()
        .any(|slot| slot.recipe_id == recipe_id && slot.state == SlotState::Running)
}

pub(super) fn capability_status_json(
    capability: ToolCapability,
    policy: McpPolicy,
    routes: &[Route],
    assignments: &[Assignment],
    recipes: &[Recipe],
    slots: &[Slot],
    entries: &[ToolDefaultsEntry],
) -> Value {
    let candidates = build_candidates(routes, assignments, recipes);
    let task = task_for_capability(capability);
    let matching: Vec<Candidate> = candidates
        .into_iter()
        .filter(|candidate| candidate.task == task)
        .collect();
    let loaded: Vec<&Candidate> = matching
        .iter()
        .filter(|candidate| slot_ready(slots, &candidate.recipe_id))
        .collect();
    let selected = loaded.first().copied().or_else(|| matching.first());
    let loaded_count = loaded.len();
    let ready = loaded_count > 0;
    let (effective, using_defaults) = selected.map_or_else(
        || (BTreeMap::new(), true),
        |candidate| resolve_tool_params(capability, &candidate.assignment_name, entries),
    );
    let exposed_as_tool =
        organ_tool_for_capability(capability).is_some() && policy.expose_organ_tools;
    let reason = if capability == ToolCapability::Llm {
        Some("chat models are state-only and not exposed as MCP tools; use /v1/*".to_string())
    } else if matching.is_empty() {
        Some(format!(
            "no route/assignment serves capability '{}'; bind a matching Recipe and Route",
            capability.as_str()
        ))
    } else if !ready {
        Some(
            "model is not loaded; send a request to the capability route or load it, then retry"
                .to_string(),
        )
    } else if organ_tool_for_capability(capability).is_none() {
        Some(format!(
            "no MCP organ tool is exposed for capability '{}'; use POST {} directly",
            capability.as_str(),
            endpoint_for_capability(capability)
        ))
    } else if !exposed_as_tool {
        Some("mcp.expose_organ_tools is false; organ tools are hidden and callable only after enabling the gate".to_string())
    } else {
        None
    };
    json!({
        "capability": capability.as_str(),
        "exposed_as_tool": exposed_as_tool,
        "available": !matching.is_empty(),
        "ready": ready,
        "loaded_count": loaded_count,
        "selected": selected.map(|candidate| candidate.alias.clone()),
        "selected_assignment": selected.map(|candidate| candidate.assignment_name.clone()),
        "selected_unloaded": selected.is_some() && !ready,
        "using_default_params": using_defaults,
        "using_defaults": using_defaults,
        "effective_params": effective,
        "reason": reason,
    })
}
