//! `GET /api/v1/connect` (PB-10, MB-06): canonical endpoint discovery
//! and per-model copyable client snippets derived from the live
//! `Route`/`Assignment`/`Recipe` catalog.
//!
//! One pure generator serves both the API and unit tests: every
//! capability (`llm`/`embedding`/`rerank`/`tts`/`asr`/`decision`/
//! `image`) maps to explicit method/path/body templates so the UI
//! never hand-copies endpoint strings. Secrets are never embedded:
//! snippets reference the `STRIXD_API_KEY` environment variable only.

use std::collections::HashMap;
use std::net::SocketAddr;

use serde::Serialize;
use serde_json::{Value, json};
use strixd_core::{Assignment, Recipe, RecipeTask, Route};

/// One copyable client snippet for a `Route`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Snippet {
    pub id: String,
    pub label: String,
    pub language: String,
    pub text: String,
}

/// Canonical gateway endpoint paths (relative to the base URL).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ConnectEndpoints {
    pub models: String,
    pub chat_completions: String,
    pub responses: String,
    pub messages: String,
    pub embeddings: String,
    pub rerank: String,
    pub audio_speech: String,
    pub audio_transcriptions: String,
    pub audio_translations: String,
    pub images_generations: String,
    pub images_edits: String,
    pub systemone: String,
    pub classify: String,
}

impl ConnectEndpoints {
    #[must_use]
    pub fn new() -> Self {
        Self {
            models: "/v1/models".to_string(),
            chat_completions: "/v1/chat/completions".to_string(),
            responses: "/v1/responses".to_string(),
            messages: "/v1/messages".to_string(),
            embeddings: "/v1/embeddings".to_string(),
            rerank: "/v1/rerank".to_string(),
            audio_speech: "/v1/audio/speech".to_string(),
            audio_transcriptions: "/v1/audio/transcriptions".to_string(),
            audio_translations: "/v1/audio/translations".to_string(),
            images_generations: "/v1/images/generations".to_string(),
            images_edits: "/v1/images/edits".to_string(),
            systemone: "/v1/systemone".to_string(),
            classify: "/v1/classify".to_string(),
        }
    }
}

impl Default for ConnectEndpoints {
    fn default() -> Self {
        Self::new()
    }
}

/// One route's discovery record on `GET /api/v1/connect`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ConnectRoute {
    pub alias: String,
    pub assignment_name: String,
    pub recipe_id: Option<String>,
    pub engine: Option<String>,
    pub task: Option<String>,
    pub openai_base_url: String,
    pub anthropic_base_url: String,
    pub endpoints: ConnectEndpoints,
    pub snippets: Vec<Snippet>,
}

/// Payload of `GET /api/v1/connect`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ConnectResponse {
    pub base_url: String,
    pub endpoints: ConnectEndpoints,
    pub routes: Vec<ConnectRoute>,
}

/// Quotes one shell word safely using single quotes (POSIX sh).
#[must_use]
pub fn shell_single_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

/// Validates and normalizes a caller-supplied origin/base URL:
/// `http://` or `https://`, ASCII URL-safe authority/path characters
/// only, no whitespace/control/quotes/shell metacharacters, no query
/// or fragment, and a non-empty host. Returns `None` for anything else
/// so untrusted input is never echoed unsafely into generated commands.
#[must_use]
pub fn normalize_base_url(raw: &str) -> Option<String> {
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return None;
    }
    let rest = trimmed
        .strip_prefix("http://")
        .or_else(|| trimmed.strip_prefix("https://"))?;
    if rest.is_empty() || rest.starts_with('/') {
        return None;
    }
    // Conservative URL-safe alphabet (authority + optional path/prefix).
    // Excludes whitespace, quotes, backslashes, backticks, `$`, `;`, `&`,
    // `?`, `#`, and other characters that could break a shell/Python
    // snippet or alter the endpoint path when concatenated with `/v1/...`.
    if !rest.bytes().all(|byte| {
        byte.is_ascii_alphanumeric()
            || matches!(
                byte,
                b'-' | b'.' | b'_' | b'~' | b':' | b'/' | b'@' | b'[' | b']' | b'%'
            )
    }) {
        return None;
    }
    let authority = rest.split('/').next().unwrap_or_default();
    if authority.is_empty() || authority.contains('@') {
        return None;
    }
    let (host, port) = if let Some(after_bracket) = authority.strip_prefix('[') {
        let (host, suffix) = after_bracket.split_once(']')?;
        let port = if suffix.is_empty() {
            None
        } else {
            Some(suffix.strip_prefix(':')?)
        };
        (host, port)
    } else {
        if authority.contains('[') || authority.contains(']') {
            return None;
        }
        match authority.rsplit_once(':') {
            Some((host, port)) if !host.contains(':') => (host, Some(port)),
            Some(_) => return None,
            None => (authority, None),
        }
    };
    if host.is_empty() || host.contains('@') {
        return None;
    }
    if port.is_some_and(|port| port.is_empty() || !port.bytes().all(|byte| byte.is_ascii_digit())) {
        return None;
    }
    Some(trimmed.to_string())
}

/// Default base URL for a bind address: wildcard binds render as
/// loopback (the connectable local address), everything else as-is.
#[must_use]
pub fn default_base_url(bind: SocketAddr) -> String {
    let addr = if bind.ip().is_unspecified() {
        let ip = match bind {
            SocketAddr::V4(_) => std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST),
            SocketAddr::V6(_) => std::net::IpAddr::V6(std::net::Ipv6Addr::LOCALHOST),
        };
        SocketAddr::new(ip, bind.port())
    } else {
        bind
    };
    format!("http://{addr}")
}

fn json_literal(value: &Value) -> String {
    shell_single_quote(&value.to_string())
}

fn json_string(value: &str) -> String {
    serde_json::to_string(value).unwrap_or_else(|_| "\"\"".to_string())
}

fn snippet(id: &str, label: &str, language: &str, text: String) -> Snippet {
    Snippet {
        id: id.to_string(),
        label: label.to_string(),
        language: language.to_string(),
        text,
    }
}

fn llm_snippets(base: &str, model: &str) -> Vec<Snippet> {
    let body_chat = json!({
        "model": model,
        "messages": [{"role": "user", "content": "Hello"}],
    });
    let body_messages = json!({
        "model": model,
        "max_tokens": 256,
        "messages": [{"role": "user", "content": "Hello"}],
    });
    let chat_url = shell_single_quote(&format!("{base}/v1/chat/completions"));
    let messages_url = shell_single_quote(&format!("{base}/v1/messages"));
    let openai_base = json_string(&format!("{base}/v1"));
    let anthropic_base = json_string(base);
    let curl = format!(
        "curl -sS {chat_url} \\\n  -H \"Authorization: Bearer $STRIXD_API_KEY\" \\\n  -H \"Content-Type: application/json\" \\\n  -d {}",
        json_literal(&body_chat)
    );
    let anthropic = format!(
        "curl -sS {messages_url} \\\n  -H \"Authorization: Bearer $STRIXD_API_KEY\" \\\n  -H \"anthropic-version: 2023-06-01\" \\\n  -H \"Content-Type: application/json\" \\\n  -d {}",
        json_literal(&body_messages)
    );
    let openai_sdk = format!(
        "import os\nfrom openai import OpenAI\n\nclient = OpenAI(\n    base_url={openai_base},\n    api_key=os.environ[\"STRIXD_API_KEY\"],\n)\nresp = client.chat.completions.create(\n    model={},\n    messages=[{{\"role\": \"user\", \"content\": \"Hello\"}}],\n)\nprint(resp.choices[0].message.content)",
        json_string(model)
    );
    let anthropic_sdk = format!(
        "import os\nimport anthropic\n\nclient = anthropic.Anthropic(\n    base_url={anthropic_base},\n    api_key=os.environ[\"STRIXD_API_KEY\"],\n    default_headers={{\"Authorization\": f\"Bearer {{os.environ['STRIXD_API_KEY']}}\"}},\n)\nmessage = client.messages.create(\n    model={},\n    max_tokens=256,\n    messages=[{{\"role\": \"user\", \"content\": \"Hello\"}}],\n)\nprint(message.content[0].text)",
        json_string(model)
    );
    vec![
        snippet("curl", "curl", "bash", curl),
        snippet("openai_sdk", "OpenAI SDK", "python", openai_sdk),
        snippet("anthropic", "Anthropic", "bash", anthropic),
        snippet("anthropic_sdk", "Anthropic SDK", "python", anthropic_sdk),
    ]
}

fn embedding_snippets(base: &str, model: &str) -> Vec<Snippet> {
    let body = json!({"model": model, "input": "Hello"});
    let curl_url = shell_single_quote(&format!("{base}/v1/embeddings"));
    let openai_base = json_string(&format!("{base}/v1"));
    let curl = format!(
        "curl -sS {curl_url} \\\n  -H \"Authorization: Bearer $STRIXD_API_KEY\" \\\n  -H \"Content-Type: application/json\" \\\n  -d {}",
        json_literal(&body)
    );
    let openai_sdk = format!(
        "import os\nfrom openai import OpenAI\n\nclient = OpenAI(\n    base_url={openai_base},\n    api_key=os.environ[\"STRIXD_API_KEY\"],\n)\nresp = client.embeddings.create(model={}, input=\"Hello\")\nprint(resp.data[0].embedding)",
        json_string(model)
    );
    vec![
        snippet("curl", "curl", "bash", curl),
        snippet("openai_sdk", "OpenAI SDK", "python", openai_sdk),
    ]
}

fn rerank_snippets(base: &str, model: &str) -> Vec<Snippet> {
    let body = json!({
        "model": model,
        "query": "Hello",
        "documents": ["Hello world", "Goodbye world"],
    });
    let curl_url = shell_single_quote(&format!("{base}/v1/rerank"));
    let curl = format!(
        "curl -sS {curl_url} \\\n  -H \"Authorization: Bearer $STRIXD_API_KEY\" \\\n  -H \"Content-Type: application/json\" \\\n  -d {}",
        json_literal(&body)
    );
    vec![snippet("curl", "curl", "bash", curl)]
}

fn tts_snippets(base: &str, model: &str) -> Vec<Snippet> {
    let body = json!({
        "model": model,
        "input": "Hello from strixd",
        "voice": "alloy",
        "response_format": "wav",
    });
    let curl_url = shell_single_quote(&format!("{base}/v1/audio/speech"));
    let curl = format!(
        "curl -sS {curl_url} \\\n  -H \"Authorization: Bearer $STRIXD_API_KEY\" \\\n  -H \"Content-Type: application/json\" \\\n  -d {} --output speech.wav",
        json_literal(&body)
    );
    vec![snippet("curl", "curl", "bash", curl)]
}

fn asr_snippets(base: &str, model: &str) -> Vec<Snippet> {
    let curl_url = shell_single_quote(&format!("{base}/v1/audio/transcriptions"));
    let model_field = shell_single_quote(&format!("model={model}"));
    let curl = format!(
        "curl -sS {curl_url} \\\n  -H \"Authorization: Bearer $STRIXD_API_KEY\" \\\n  --form-string {model_field} \\\n  -F 'file=@speech.wav'"
    );
    vec![snippet("curl", "curl", "bash", curl)]
}

fn decision_snippets(base: &str, model: &str) -> Vec<Snippet> {
    let systemone_body = json!({
        "model": model,
        "input": "Should this request be routed to the local model?",
        "labels": ["local", "remote"],
    });
    let classify_body = json!({
        "model": model,
        "input": "Route this support ticket",
        "labels": ["billing", "support"],
    });
    let systemone_url = shell_single_quote(&format!("{base}/v1/systemone"));
    let classify_url = shell_single_quote(&format!("{base}/v1/classify"));
    let systemone = format!(
        "curl -sS {systemone_url} \\\n  -H \"Authorization: Bearer $STRIXD_API_KEY\" \\\n  -H \"Content-Type: application/json\" \\\n  -d {}",
        json_literal(&systemone_body)
    );
    let classify = format!(
        "curl -sS {classify_url} \\\n  -H \"Authorization: Bearer $STRIXD_API_KEY\" \\\n  -H \"Content-Type: application/json\" \\\n  -d {}",
        json_literal(&classify_body)
    );
    vec![
        snippet("curl", "curl", "bash", systemone),
        snippet("curl_classify", "curl classify", "bash", classify),
    ]
}

fn image_snippets(base: &str, model: &str) -> Vec<Snippet> {
    let body = json!({
        "model": model,
        "prompt": "A cat sitting on a windowsill",
    });
    let curl_url = shell_single_quote(&format!("{base}/v1/images/generations"));
    let curl = format!(
        "curl -sS {curl_url} \\\n  -H \"Authorization: Bearer $STRIXD_API_KEY\" \\\n  -H \"Content-Type: application/json\" \\\n  -d {}",
        json_literal(&body)
    );
    vec![snippet("curl", "curl", "bash", curl)]
}

/// Builds the connect response for the current catalog. Every route
/// stays present even when its assignment/recipe cannot be resolved:
/// unresolved rows keep a generic task and only the curl snippet.
#[must_use]
pub fn build_connect(
    bind: SocketAddr,
    origin_param: Option<&str>,
    routes: &[Route],
    assignments: &[Assignment],
    recipes: &[Recipe],
) -> ConnectResponse {
    let base = origin_param
        .and_then(normalize_base_url)
        .unwrap_or_else(|| default_base_url(bind));
    let assignment_by_name: HashMap<&str, &Assignment> = assignments
        .iter()
        .map(|assignment| (assignment.name.as_str(), assignment))
        .collect();
    let recipe_by_id: HashMap<&str, &Recipe> = recipes
        .iter()
        .map(|recipe| (recipe.id.as_str(), recipe))
        .collect();
    let entries: Vec<ConnectRoute> = routes
        .iter()
        .map(|route| {
            let recipe = assignment_by_name
                .get(route.assignment_name.as_str())
                .and_then(|assignment| recipe_by_id.get(assignment.recipe_id.as_str()).copied());
            let task_kind = recipe.map_or(RecipeTask::Llm, |recipe| recipe.task);
            let snippets = match recipe {
                Some(recipe) => match recipe.task {
                    RecipeTask::Llm => llm_snippets(&base, &route.alias),
                    RecipeTask::Embedding => embedding_snippets(&base, &route.alias),
                    RecipeTask::Rerank => rerank_snippets(&base, &route.alias),
                    RecipeTask::Tts => tts_snippets(&base, &route.alias),
                    RecipeTask::Asr => asr_snippets(&base, &route.alias),
                    RecipeTask::Decision => decision_snippets(&base, &route.alias),
                    RecipeTask::Image => image_snippets(&base, &route.alias),
                },
                None => llm_snippets(&base, &route.alias)
                    .into_iter()
                    .filter(|snippet| snippet.id == "curl")
                    .collect(),
            };
            ConnectRoute {
                alias: route.alias.clone(),
                assignment_name: route.assignment_name.clone(),
                recipe_id: recipe.map(|recipe| recipe.id.clone()),
                engine: recipe.map(|recipe| recipe.engine.as_str().to_string()),
                task: recipe.map(|_| task_kind.as_str().to_string()),
                openai_base_url: format!("{base}/v1"),
                anthropic_base_url: base.clone(),
                endpoints: ConnectEndpoints::new(),
                snippets,
            }
        })
        .collect();
    ConnectResponse {
        base_url: base,
        endpoints: ConnectEndpoints::new(),
        routes: entries,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use strixd_core::{ArtifactTier, Engine, FootprintSource, RecipeArtifact, RecipeMemory};

    fn recipe(id: &str, task: RecipeTask) -> Recipe {
        Recipe {
            schema: "strixd.recipe.v2".to_string(),
            id: id.to_string(),
            name: id.to_string(),
            engine: Engine::LlamaCpp,
            task,
            revision: None,
            sha256: None,
            memory: RecipeMemory {
                estimated_ram_gib: 1.0,
                min_host_ram_gib: 16,
                context_assumption: None,
                kv_mib_per_1k_tokens: None,
                source: FootprintSource::default(),
                measured_on: None,
            },
            artifacts: vec![RecipeArtifact {
                kind: "weights".to_string(),
                tier: ArtifactTier::ModelDir,
                source: "local://m.gguf".to_string(),
                revision: None,
                sha256: None,
            }],
            overlays: Vec::new(),
            drafter: None,
            vision: None,
        }
    }

    fn assignment(name: &str, recipe_id: &str) -> Assignment {
        Assignment {
            name: name.to_string(),
            recipe_id: recipe_id.to_string(),
            tune_ref: None,
            execution_mode: None,
            pinned: false,
            priority: None,
            overrides: strixd_core::TuneOverrides::default(),
            max_inflight: None,
        }
    }

    fn route(alias: &str) -> Route {
        Route {
            alias: alias.to_string(),
            assignment_name: alias.to_string(),
            fallback_assignment_names: Vec::new(),
            owns_assignments: false,
            legacy_recipe_ids_json: None,
        }
    }

    fn bind() -> SocketAddr {
        "127.0.0.1:8080".parse().expect("addr")
    }

    #[test]
    fn shell_quote_escapes_single_quotes() {
        assert_eq!(shell_single_quote("hello"), "'hello'");
        assert_eq!(shell_single_quote("it's"), "'it'\\''s'");
        assert_eq!(shell_single_quote("\"x\""), "'\"x\"'");
    }

    #[test]
    fn base_url_normalization_rejects_non_http_and_whitespace() {
        assert_eq!(
            normalize_base_url("http://host:8080/"),
            Some("http://host:8080".to_string())
        );
        assert_eq!(
            normalize_base_url("https://proxy.example/"),
            Some("https://proxy.example".to_string())
        );
        assert_eq!(
            normalize_base_url("http://[::1]:9000"),
            Some("http://[::1]:9000".to_string())
        );
        assert_eq!(normalize_base_url("ftp://host"), None);
        assert_eq!(normalize_base_url("http://"), None);
        assert_eq!(normalize_base_url("http://a b"), None);
        assert_eq!(normalize_base_url("http:///x"), None);
        assert_eq!(normalize_base_url("http://h\"x"), None);
        // Command-injection / URL-confusion inputs are refused outright.
        for bad in [
            "http://host;id",
            "http://host$(id)",
            "http://host`id`",
            "http://host\\escape",
            "http://host/path?x=1",
            "http://host/#frag",
            "http://user@host",
            "http://:8080",
            "http://[::1",
        ] {
            assert_eq!(normalize_base_url(bad), None, "{bad}");
        }
    }

    #[test]
    fn snippets_shell_quote_and_json_quote_the_base_url() {
        let value = build_connect(
            "127.0.0.1:8080".parse().expect("addr"),
            Some("http://[::1]:8080"),
            &[route("fast-chat")],
            &[assignment("fast-chat", "recipes/llm")],
            &[recipe("recipes/llm", RecipeTask::Llm)],
        );
        let curl = &value.routes[0].snippets[0].text;
        assert!(
            curl.contains("curl -sS 'http://[::1]:8080/v1/chat/completions'"),
            "{curl}"
        );
        let sdk = &value.routes[0].snippets[1].text;
        assert!(sdk.contains("base_url=\"http://[::1]:8080/v1\""), "{sdk}");
        let anthropic = &value.routes[0].snippets[2].text;
        assert!(
            anthropic.contains("curl -sS 'http://[::1]:8080/v1/messages'"),
            "{anthropic}"
        );
        let anthropic_sdk = &value.routes[0].snippets[3].text;
        assert!(
            anthropic_sdk.contains("base_url=\"http://[::1]:8080\""),
            "{anthropic_sdk}"
        );
    }

    #[test]
    fn wildcard_bind_defaults_to_loopback() {
        let bind: SocketAddr = "0.0.0.0:8080".parse().expect("addr");
        assert_eq!(default_base_url(bind), "http://127.0.0.1:8080");
        let bind: SocketAddr = "[::]:9000".parse().expect("addr");
        assert_eq!(default_base_url(bind), "http://[::1]:9000");
    }

    #[test]
    fn llm_route_has_curl_openai_and_anthropic_snippets() {
        let value = build_connect(
            bind(),
            Some("http://gateway.local:8080"),
            &[route("fast-chat")],
            &[assignment("fast-chat", "recipes/llm")],
            &[recipe("recipes/llm", RecipeTask::Llm)],
        );
        assert_eq!(value.base_url, "http://gateway.local:8080");
        let route = &value.routes[0];
        assert_eq!(route.alias, "fast-chat");
        assert_eq!(route.task.as_deref(), Some("llm"));
        assert_eq!(route.engine.as_deref(), Some("llama-cpp"));
        assert_eq!(route.openai_base_url, "http://gateway.local:8080/v1");
        let ids: Vec<&str> = route.snippets.iter().map(|s| s.id.as_str()).collect();
        assert_eq!(
            ids,
            vec!["curl", "openai_sdk", "anthropic", "anthropic_sdk"]
        );
        assert!(route.snippets[0].text.contains("/v1/chat/completions"));
        assert!(route.snippets[0].text.contains("$STRIXD_API_KEY"));
        assert!(route.snippets[1].text.contains("model=\"fast-chat\""));
        assert!(route.snippets[2].text.contains("/v1/messages"));
        assert!(
            route.snippets[2]
                .text
                .contains("Authorization: Bearer $STRIXD_API_KEY"),
            "{}",
            route.snippets[2].text
        );
        assert!(!route.snippets[2].text.contains("x-api-key"));
        assert!(route.snippets[3].text.contains("anthropic.Anthropic"));
        assert!(
            route.snippets[3].text.contains("default_headers=")
                && route.snippets[3].text.contains("Authorization"),
            "{}",
            route.snippets[3].text
        );
    }

    #[test]
    fn asr_snippet_uses_form_string_for_model_and_preserves_at_prefix() {
        let value = build_connect(
            bind(),
            None,
            &[route("@asr-alias")],
            &[assignment("@asr-alias", "recipes/asr")],
            &[recipe("recipes/asr", RecipeTask::Asr)],
        );
        let snippet = value.routes[0].snippets[0].text.as_str();
        assert!(
            snippet.contains("--form-string 'model=@asr-alias'"),
            "{snippet}"
        );
        assert!(snippet.contains("-F 'file=@speech.wav'"), "{snippet}");
        assert!(!snippet.contains("-F 'model="), "{snippet}");
    }

    #[test]
    fn embedding_and_rerank_routes_use_their_own_endpoints() {
        let value = build_connect(
            bind(),
            None,
            &[route("embed"), route("rank")],
            &[
                assignment("embed", "recipes/embed"),
                assignment("rank", "recipes/rank"),
            ],
            &[
                recipe("recipes/embed", RecipeTask::Embedding),
                recipe("recipes/rank", RecipeTask::Rerank),
            ],
        );
        let embed = &value.routes[0];
        assert_eq!(embed.task.as_deref(), Some("embedding"));
        assert!(embed.snippets[0].text.contains("/v1/embeddings"));
        assert!(!embed.snippets[0].text.contains("/v1/chat/completions"));
        let rank = &value.routes[1];
        assert_eq!(rank.task.as_deref(), Some("rerank"));
        assert!(rank.snippets[0].text.contains("/v1/rerank"));
        assert_eq!(rank.snippets.len(), 1);
    }

    #[test]
    fn unresolved_route_never_drops_and_keeps_generic_curl() {
        let value = build_connect(bind(), None, &[route("ghost")], &[], &[]);
        let route = &value.routes[0];
        assert_eq!(route.recipe_id, None);
        assert_eq!(route.task, None);
        assert_eq!(route.snippets.len(), 1);
        assert_eq!(route.snippets[0].id, "curl");
    }
}
