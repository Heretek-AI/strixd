use axum::{Json, Router, routing::get};
use rust_embed::Embed;
use serde_json::{Value, json};

#[derive(Embed)]
#[folder = "../../web/dist"]
struct WebAssets;

async fn healthz() -> Json<Value> {
    let has_ui = WebAssets::get("index.html").is_some();
    Json(json!({
        "status": "ok",
        "service": "strixd",
        "embedded_ui": has_ui,
    }))
}

/// Build the base `axum` router for `strixd-gateway`.
pub fn build_router() -> Router {
    Router::new().route("/healthz", get(healthz))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn router_constructs_cleanly() {
        let _router = build_router();
    }
}
