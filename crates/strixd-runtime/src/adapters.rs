//! Per-`Engine` launch adapters.
//!
//! Each adapter turns a [`LaunchRequest`] into an argv-only
//! [`LaunchCommand`] using flags verified against the upstream
//! repositories (see `docs/NOTES.md`, M5 entry, for the exact
//! commands and `file:line` citations). No shell is ever involved:
//! native mode execs the server binary directly, and container mode
//! execs `podman`/`docker run ... <image> <binary> <args...>` with
//! `--network=host`, `--device=/dev/kfd`, `--device=/dev/dri`, the
//! model directory mounted at `/models` (read-only generally;
//! read-write for `project-maya`, whose model directory must be
//! writable), and (when configured) the `NVMe` tier directory
//! mounted read-only at `/nvme`. Host networking is the documented
//! upstream pattern for
//! `gufo` and keeps health checks trivial; the tradeoff is that the
//! container shares the host network namespace.

use std::path::{Path, PathBuf};

use strixd_core::{
    Engine, ExecutionMode, Recipe, RecipeTask, SpeculationMode, Tune, first_managed_flag_offense,
    managed_flag_for_token,
};

use crate::error::RuntimeError;

/// Container runtime used for `ExecutionMode::Container` launches.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ContainerRuntime {
    /// `podman` (default).
    #[default]
    Podman,
    /// `docker`.
    Docker,
}

impl ContainerRuntime {
    /// Program name to spawn.
    #[must_use]
    pub const fn program(self) -> &'static str {
        match self {
            Self::Podman => "podman",
            Self::Docker => "docker",
        }
    }
}

/// One resolved overlay component handed to an adapter.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedOverlay {
    /// Artifact/component kind label (diagnostics).
    pub kind: String,
    /// Host path of the resolved overlay artifact.
    pub path: PathBuf,
}

/// Resolved optional `Recipe` component paths for one launch.
///
/// Paths are resolved inside the configured `Tier Store` by the
/// catalog wiring; adapters map them to native paths or container
/// mount paths. Missing/dangling paths are refused at launch
/// preflight instead of silently dropped.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LaunchComponents {
    /// Resolved `Recipe.drafter` path (used when the Tune enables
    /// speculation).
    pub drafter_path: Option<PathBuf>,
    /// Resolved `Recipe.vision` encoder path (used when the Tune
    /// enables `vision`).
    pub vision_path: Option<PathBuf>,
    /// Resolved `Recipe.overlays` paths.
    pub overlays: Vec<ResolvedOverlay>,
}

/// Everything an `EngineAdapter` needs to build a launch command.
#[derive(Debug, Clone)]
pub struct LaunchRequest {
    /// The `Recipe` being served (file facts only, S-26 slim
    /// break). Its `engine` must match the adapter.
    pub recipe: Recipe,
    /// The effective `Tune` for this launch (S-26/S-27): supplies
    /// `context_length` and `launch.extra_args`/`sentinel`.
    pub tune: Tune,
    /// Host path of the model. For `libosmos` this is the pack
    /// directory (or its `osmos.json`), matching the upstream
    /// `--config` flag; for `project-maya` the parent directory is
    /// passed as `--model-dir`.
    pub model_path: PathBuf,
    /// Bind address passed to the `Engine` (`--host` where supported).
    pub host: String,
    /// Bind port passed to the `Engine` (`--port` where supported).
    pub port: u16,
    /// Native or container execution.
    pub mode: ExecutionMode,
    /// OCI image for container mode (`None` in native mode).
    pub container_image: Option<String>,
    /// `podman` or `docker` for container mode.
    pub container_runtime: ContainerRuntime,
    /// Container name for `--name` in container mode.
    pub slot_name: String,
    /// Host `NVMe` tier directory mounted at `/nvme` in container mode.
    pub nvme_tier_dir: Option<PathBuf>,
    /// Extra environment variables for the child process.
    pub env: Vec<(String, String)>,
    /// Runner configuration identity (W4-04, U-1 a2): when set to
    /// the NPU configuration (`rocm-gfx1151-npu`), container mode
    /// additionally passes `--device=/dev/accel/accel0`. This is
    /// the operator's explicit opt-in surface — selection identity
    /// lives in the runner entry's `configuration`, never in
    /// scheduler placement. The scheduler populates it from
    /// `Tune.launch.runner_configuration`. `None` (default) never
    /// passes accel.
    pub runner_configuration: Option<String>,
    /// Resolved `Recipe` components (drafter/vision/overlays) for
    /// this launch; empty when the recipe declares none.
    pub components: LaunchComponents,
    /// Selected runner's `supports.draft_kinds` when known; used to
    /// gate typed speculation modes fail-closed. `None` = unknown.
    pub runner_draft_kinds: Option<Vec<String>>,
}

impl LaunchRequest {
    /// A request with native defaults (`podman` if switched to
    /// container mode later, slot name derived from the `Recipe` id).
    #[must_use]
    pub fn new(recipe: Recipe, tune: Tune, model_path: PathBuf, host: String, port: u16) -> Self {
        let slot_name = sanitize_slot_name(&recipe.id);
        Self {
            recipe,
            tune,
            model_path,
            host,
            port,
            mode: ExecutionMode::Native,
            container_image: None,
            container_runtime: ContainerRuntime::default(),
            slot_name,
            nvme_tier_dir: None,
            env: Vec::new(),
            runner_configuration: None,
            components: LaunchComponents::default(),
            runner_draft_kinds: None,
        }
    }
}

/// An argv-only command ready to spawn (never passed through a shell).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaunchCommand {
    /// Program to exec (server binary, or `podman`/`docker`).
    pub program: String,
    /// Arguments, in order. Effective `Tune` `extra_args` are always last.
    pub args: Vec<String>,
    /// Environment variables to set on the child.
    pub env: Vec<(String, String)>,
    /// Execution mode this command was built for.
    pub mode: ExecutionMode,
    /// Container image when `mode` is `Container`.
    pub container_image: Option<String>,
    /// Container `--name` when `mode` is `Container` (retained by
    /// the supervisor for container-targeted termination).
    pub container_name: Option<String>,
}

/// Post-health readiness probe kind for one `Engine` (S-04).
///
/// `HealthOnly` is the historical behavior (zero change): the
/// health URL answering is sufficient. `ModelsNonEmpty` additionally
/// requires `GET /v1/models` on the upstream base to return `200`
/// with a nonempty OpenAI-shaped model list before the `Slot` may
/// enter `Running`. A kind is enabled only where `/v1/models` is
/// verified per `Engine` (see the per-`Engine` table in
/// `docs/NOTES.md`, S-04): `gufo` and `llama-cpp` are verified;
/// `libosmos`, `project-maya`, and `crucible-strix-halo` stay
/// health-only until verified.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ReadinessProbeKind {
    /// Health URL only (default; zero change).
    #[default]
    HealthOnly,
    /// Additionally require a nonempty `/v1/models` list.
    ModelsNonEmpty,
}

/// Builds launch commands and health URLs for one `Engine`.
pub trait EngineAdapter {
    /// The `Engine` this adapter serves.
    fn engine(&self) -> Engine;
    /// Server binary name (native program / inner container command).
    fn binary_name(&self) -> &'static str;
    /// Owned-flag spellings this adapter itself injects into the
    /// `Engine` argv (S-07), derived from the same flags
    /// `build_command` emits — this declaration is the single
    /// source for launch screening: `Recipe` `extra_args` setting
    /// any of these flags, in any spelling, is rejected with
    /// [`RuntimeError::InvalidLaunch`]. Provenance per flag is the
    /// M5 verified-flag evidence in `docs/NOTES.md` (S-07 entry).
    ///
    /// `mode` is part of the contract for adapters whose container
    /// wrapping injects different `Engine` flags; the five real
    /// adapters inject identical `Engine` flags in both modes (the
    /// container harness flags — `--name`, `--network=host`,
    /// `--entrypoint=…` — are `podman`/`docker` arguments before
    /// the image, not `Engine` flags, and stay out of `extra_args`
    /// scope). The default is empty (adapters injecting no owned
    /// flags, e.g. test fakes with their own `build_command`).
    fn managed_flags(&self, _mode: ExecutionMode) -> &'static [&'static str] {
        &[]
    }
    /// Whether the `Engine` natively exposes Anthropic `/v1/messages`.
    /// Defaults to [`crate::supports_native_anthropic`].
    fn supports_anthropic(&self) -> bool {
        crate::supports_native_anthropic(self.engine())
    }
    /// Whether the `Engine` natively exposes `OpenAI` Responses
    /// `/v1/responses`. Defaults to
    /// [`crate::supports_native_responses`].
    fn supports_responses(&self) -> bool {
        crate::supports_native_responses(self.engine())
    }
    /// Health/readiness URL for `host:port` on this `Engine`.
    fn health_url(&self, host: &str, port: u16) -> String;
    /// Post-health readiness probe kind. Defaults to
    /// [`ReadinessProbeKind::HealthOnly`] (zero change) until the
    /// `/v1/models` requirement is verified for this `Engine`.
    fn readiness_probe_kind(&self) -> ReadinessProbeKind {
        ReadinessProbeKind::HealthOnly
    }
    /// URL of the post-health readiness probe, or `None` for
    /// health-only adapters. Derived from the probe kind: the
    /// `/v1/models` sibling of the health URL on the same
    /// `host:port` upstream base.
    fn readiness_url(&self, host: &str, port: u16) -> Option<String> {
        match self.readiness_probe_kind() {
            ReadinessProbeKind::HealthOnly => None,
            ReadinessProbeKind::ModelsNonEmpty => Some(health_url_for(host, port, "/v1/models")),
        }
    }
    /// Builds the argv-only launch command for `req`.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError::InvalidLaunch`] when the `Recipe`
    /// engine does not match this adapter, the host/port/model path
    /// is unusable, container mode lacks an image, or
    /// `launch.extra_args` sets a flag from [`Self::managed_flags`]
    /// (S-07).
    fn build_command(&self, req: &LaunchRequest) -> Result<LaunchCommand, RuntimeError>;
}

fn health_url_for(host: &str, port: u16, path: &str) -> String {
    let host = if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]")
    } else {
        host.to_string()
    };
    format!("http://{host}:{port}{path}")
}

pub(crate) fn sanitize_slot_name(recipe_id: &str) -> String {
    // Injective encoding: port-safe characters pass through and
    // everything else is percent-escaped, so distinct identities
    // (`a/b` vs `a-b` vs `a%2Fb`) never collapse onto one container
    // `--name` (Podman/Docker names must be unique). `%` itself is
    // escaped, keeping the mapping reversible.
    use std::fmt::Write as _;
    let mut out = String::with_capacity(recipe_id.len());
    for byte in recipe_id.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-') {
            out.push(byte as char);
        } else {
            let _ = write!(out, "%{byte:02X}");
        }
    }
    if out.is_empty() {
        out.push_str("strixd-slot");
    }
    out
}

/// Engines whose adapters have verified component flag mappings.
/// Other engines fail closed rather than guessing upstream flags.
const fn engine_supports_components(engine: Engine) -> bool {
    matches!(engine, Engine::Gufo | Engine::LlamaCpp)
}

/// Whether this `Engine`'s adapter has a verified launch shape for
/// `task`. Only `gufo` takes an explicit task subcommand
/// (`serve ... <task> ...`); every other engine's adapter emits an
/// LLM-only argv, so non-LLM launches fail closed at validation
/// instead of silently starting a chat server for another modality.
const fn engine_supports_task(engine: Engine, task: RecipeTask) -> bool {
    match engine {
        Engine::Gufo => true,
        Engine::Libosmos | Engine::ProjectMaya | Engine::CrucibleStrixHalo | Engine::LlamaCpp => {
            matches!(task, RecipeTask::Llm)
        }
    }
}

/// Engines with a verified KV-cache precision CLI flag. gufo 0.45.0
/// rejects `--kv-quant`; MBufo/Runner support can enable this once a
/// verified `Engine`/runner capability is wired.
const fn engine_supports_kv_cache_quant(_engine: Engine) -> bool {
    false
}

fn require_component_file(path: &Path, label: &str) -> Result<(), RuntimeError> {
    match std::fs::metadata(path) {
        Ok(metadata) if metadata.is_file() => Ok(()),
        Ok(_) => Err(RuntimeError::InvalidLaunch(format!(
            "{label} component is not a regular file: {}",
            path.display()
        ))),
        Err(error) => Err(RuntimeError::InvalidLaunch(format!(
            "{label} component is missing or unreadable at {}: {error}",
            path.display()
        ))),
    }
}

/// Validates the component/tune combinations that gate launch flags.
fn validate_components(engine: Engine, req: &LaunchRequest) -> Result<(), RuntimeError> {
    let invalid = |detail: String| RuntimeError::InvalidLaunch(detail);
    let mode = req.tune.effective_speculation_mode();
    if let Some(quant) = req.tune.kv_cache_quant
        && !engine_supports_kv_cache_quant(engine)
    {
        return Err(invalid(format!(
            "tune {} requests kv_cache_quant `{}` but Engine {} has no verified --kv-quant support (gufo 0.45.0 rejects --kv-quant; only enable on a verified runner)",
            req.tune.id,
            quant.as_str(),
            engine.as_str()
        )));
    }
    if req.components.overlays.len() < req.recipe.overlays.len() {
        return Err(invalid(format!(
            "recipe {} declares {} overlay component(s) but only {} were resolved",
            req.recipe.id,
            req.recipe.overlays.len(),
            req.components.overlays.len()
        )));
    }
    let requested = req.tune.vision || mode.is_enabled() || !req.components.overlays.is_empty();
    if requested && !engine_supports_components(engine) {
        return Err(invalid(format!(
            "Engine {} adapter does not support recipe drafter/vision/overlay launch flags (no verified upstream flag mapping)",
            engine.as_str()
        )));
    }
    if req.tune.vision {
        if req.recipe.vision.is_none() {
            return Err(invalid(format!(
                "tune {} enables vision but recipe {} declares no vision component",
                req.tune.id, req.recipe.id
            )));
        }
        let Some(path) = &req.components.vision_path else {
            return Err(invalid(format!(
                "tune {} enables vision but the vision component path was not resolved",
                req.tune.id
            )));
        };
        require_component_file(path, "vision")?;
    }
    if mode.is_enabled() {
        match mode {
            SpeculationMode::Auto => {
                return Err(invalid(format!(
                    "tune {} uses legacy speculation=true (auto); set speculation_mode to dspark, dflash2, or mtp for an explicit engine flag",
                    req.tune.id
                )));
            }
            SpeculationMode::Dspark | SpeculationMode::Dflash2 | SpeculationMode::Mtp => {
                if req.recipe.drafter.is_none() {
                    return Err(invalid(format!(
                        "tune {} requests speculation_mode `{}` but recipe {} declares no drafter component",
                        req.tune.id,
                        mode.as_str(),
                        req.recipe.id
                    )));
                }
                if let Some(kinds) = &req.runner_draft_kinds
                    && !kinds
                        .iter()
                        .any(|kind| kind.eq_ignore_ascii_case(mode.as_str()))
                {
                    return Err(invalid(format!(
                        "tune {} requests speculation_mode `{}` but RunnerSupports.draft_kinds {:?} does not include `{}`",
                        req.tune.id,
                        mode.as_str(),
                        kinds,
                        mode.as_str()
                    )));
                }
                let Some(path) = &req.components.drafter_path else {
                    return Err(invalid(format!(
                        "tune {} enables speculation_mode `{}` but the drafter component path was not resolved",
                        req.tune.id,
                        mode.as_str()
                    )));
                };
                require_component_file(path, "drafter")?;
            }
            SpeculationMode::Off => {}
        }
    }
    for overlay in &req.components.overlays {
        require_component_file(&overlay.path, "overlay")?;
    }
    Ok(())
}

/// Shared request validation; returns the context-length string.
fn validate_request(engine: Engine, req: &LaunchRequest) -> Result<String, RuntimeError> {
    let invalid = |detail: String| RuntimeError::InvalidLaunch(detail);
    if req.recipe.engine != engine {
        return Err(invalid(format!(
            "recipe {} is for engine {} but adapter is for {}",
            req.recipe.id,
            req.recipe.engine.as_str(),
            engine.as_str()
        )));
    }
    if !engine_supports_task(engine, req.recipe.task) {
        return Err(invalid(format!(
            "Engine {} adapter does not support recipe task `{}` for recipe {} (no verified non-LLM launch flags; only llm launches are supported on this Engine)",
            engine.as_str(),
            req.recipe.task.as_str(),
            req.recipe.id
        )));
    }
    if req.host.is_empty() || req.host.chars().any(char::is_whitespace) {
        return Err(invalid(format!("invalid bind host: {:?}", req.host)));
    }
    if req.port == 0 {
        return Err(invalid("bind port must not be 0".to_string()));
    }
    if req.model_path.as_os_str().is_empty() {
        return Err(invalid("model path must not be empty".to_string()));
    }
    if req.tune.context_length == 0 {
        return Err(invalid(format!(
            "tune {} has context_length 0",
            req.tune.id
        )));
    }
    validate_components(engine, req)?;
    Ok(req.tune.context_length.to_string())
}

/// Launch-time owned-flag screen for effective-`Tune` `extra_args`
/// (S-07, S-26): rejects the first token that sets a flag the
/// launching `Engine`'s adapter injects itself, in any spelling
/// (see `strixd_core::managed_flag_for_token` for the matching
/// rules). This per-`Engine` screen is authoritative at launch; the
/// save-time screen in `strixd-core` uses the broader universal
/// union. Container mode screens identically — `extra_args` land
/// after the image/`--entrypoint`, so the same `Engine` flags are
/// at stake. The error names the declared flag, the offending
/// token, and the owning `Engine`.
fn screen_extra_args(
    engine: Engine,
    managed_flags: &[&str],
    extra_args: &[String],
) -> Result<(), RuntimeError> {
    if let Some((flag, token)) = first_managed_flag_offense(extra_args, managed_flags) {
        return Err(RuntimeError::InvalidLaunch(format!(
            "tune launch.extra_args may not set managed flag {flag} (from {token:?}) owned by Engine {}: the {} adapter injects {flag} itself and it cannot be overridden via extra_args",
            engine.as_str(),
            engine.as_str()
        )));
    }
    Ok(())
}

/// Whether `token` parses as a flag for value-grouping purposes
/// in assembled adapter argv (a `--long`, or a `-x` short whose
/// first letter is alphabetic; negative numbers are values).
fn is_flag_token(token: &str) -> bool {
    if token.starts_with("--") {
        token.len() > 2
    } else {
        token.len() > 1
            && token[1..]
                .chars()
                .next()
                .is_some_and(|first| first.is_ascii_alphabetic())
    }
}

/// Whether `token` is the attached-value short form (`-p8080` or
/// `-p=8080`), which carries its value inside the same token.
fn is_attached_short(token: &str) -> bool {
    !token.starts_with("--") && token.len() > 2 && token.starts_with('-')
}

/// Shared last-wins helper for duplicate owned flags in
/// adapter-assembled argv (S-07): if an adapter ever injects the
/// same owned flag twice, only the LAST occurrence survives, at
/// its last position — matching the `Engine`s' own last-wins
/// parsing, deterministically. Occurrences are grouped as
/// `(flag, value?)`: a joined `--flag=value` or attached `-fvalue`
/// token carries its value, otherwise a following non-flag token
/// is the value. Keyed by the declared spelling from
/// `managed_flags`; the adapters emit exactly one spelling per
/// owned flag, so equal spellings are equal flags. Non-owned
/// tokens (subcommands, positionals, other flags) pass through
/// untouched and in order. Applied to adapter-assembled args
/// only — user `extra_args` duplicates of non-owned flags are
/// never deduped here (the `Engine` last-wins them itself).
fn dedupe_owned_flags_last_wins(args: &[String], managed_flags: &[&str]) -> Vec<String> {
    let mut occurrences: Vec<(Option<String>, Vec<String>)> = Vec::new();
    let mut index = 0;
    while index < args.len() {
        let token = &args[index];
        if let Some(declared) = managed_flag_for_token(token, managed_flags) {
            let declared = declared.to_string();
            let mut group = vec![token.clone()];
            let joined = token.contains('=') || is_attached_short(token);
            index += 1;
            if !joined && index < args.len() && !is_flag_token(&args[index]) {
                group.push(args[index].clone());
                index += 1;
            }
            occurrences.push((Some(declared), group));
        } else {
            occurrences.push((None, vec![args[index].clone()]));
            index += 1;
        }
    }
    let mut last_index: std::collections::HashMap<&str, usize> = std::collections::HashMap::new();
    for (position, (declared, _)) in occurrences.iter().enumerate() {
        if let Some(declared) = declared {
            last_index.insert(declared.as_str(), position);
        }
    }
    occurrences
        .iter()
        .enumerate()
        .flat_map(|(position, (declared, group))| match declared {
            Some(declared) if last_index.get(declared.as_str()) != Some(&position) => Vec::new(),
            _ => group.clone(),
        })
        .collect()
}

fn host_model_dir(req: &LaunchRequest) -> &Path {
    match req.model_path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    }
}

/// Absolutizes a host path for container binds: a relative source
/// (`weights/model.gguf`) would be interpreted by Docker/Podman as a
/// NAMED VOLUME, not a host directory. Joins the current directory
/// and lexically normalizes `.`/`..` without touching the filesystem.
fn absolute_host_path(path: &Path) -> PathBuf {
    let joined = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(path)
    };
    let mut out = PathBuf::new();
    for component in joined.components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                let _ = out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    if out.as_os_str().is_empty() {
        out.push("/");
    }
    out
}

fn container_model_path(req: &LaunchRequest) -> Result<String, RuntimeError> {
    let file_name = req.model_path.file_name().ok_or_else(|| {
        RuntimeError::InvalidLaunch(format!(
            "model path has no file name: {}",
            req.model_path.display()
        ))
    })?;
    Ok(format!("/models/{}", file_name.to_string_lossy()))
}

/// Runner configuration that opts into `/dev/accel/accel0`
/// passthrough (W4-04, U-1 a2): the explicit-only NPU Gufo
/// configuration. Matched exactly; any other value (including
/// `None`) never receives the device.
pub const NPU_RUNNER_CONFIGURATION: &str = "rocm-gfx1151-npu";

/// Whether this request opted into the accel device (W4-04).
fn wants_accel_device(req: &LaunchRequest) -> bool {
    req.runner_configuration.as_deref() == Some(NPU_RUNNER_CONFIGURATION)
}

/// Wraps engine argv in `podman`/`docker run` when in container mode,
/// or returns the native command otherwise.
fn finish(
    binary: &'static str,
    mut engine_args: Vec<String>,
    req: &LaunchRequest,
) -> Result<LaunchCommand, RuntimeError> {
    engine_args.extend(req.tune.launch.extra_args.iter().cloned());
    match req.mode {
        ExecutionMode::Native => Ok(LaunchCommand {
            program: binary.to_string(),
            args: engine_args,
            env: req.env.clone(),
            mode: ExecutionMode::Native,
            container_image: None,
            container_name: None,
        }),
        ExecutionMode::Container => {
            let image = req.container_image.clone().ok_or_else(|| {
                RuntimeError::InvalidLaunch("container mode requires a container image".to_string())
            })?;
            if req.slot_name.is_empty() || req.slot_name.chars().any(char::is_whitespace) {
                return Err(RuntimeError::InvalidLaunch(format!(
                    "invalid container name: {:?}",
                    req.slot_name
                )));
            }
            let mut args = vec![
                "run".to_string(),
                "--rm".to_string(),
                "--name".to_string(),
                req.slot_name.clone(),
                "--network=host".to_string(),
                "--device=/dev/kfd".to_string(),
                "--device=/dev/dri".to_string(),
                "-v".to_string(),
                // project-maya's --model-dir "Must be writable"
                // (docs/FLAGS.md:78) while weight reads stay safe
                // read-only for the other Engines; mount rw when the
                // launched Engine is project-maya.
                if req.recipe.engine == Engine::ProjectMaya {
                    format!(
                        "{}:/models:rw",
                        absolute_host_path(host_model_dir(req)).display()
                    )
                } else {
                    format!(
                        "{}:/models:ro",
                        absolute_host_path(host_model_dir(req)).display()
                    )
                },
            ];
            // W4-04: accel passthrough is explicit-only, gated to
            // the NPU runner configuration; every other launch
            // (including plain Gufo GPU) never receives it.
            if wants_accel_device(req) {
                args.push("--device=/dev/accel/accel0".to_string());
            }
            if let Some(nvme_dir) = &req.nvme_tier_dir {
                args.push("-v".to_string());
                args.push(format!(
                    "{}:/nvme:ro",
                    absolute_host_path(nvme_dir).display()
                ));
            }
            for (key, value) in &req.env {
                args.push("-e".to_string());
                args.push(format!("{key}={value}"));
            }
            // --entrypoint (not a trailing binary arg): images such
            // as llama.cpp's rocm target already set ENTRYPOINT to
            // the server binary, so a trailing binary would arrive
            // as a stray positional argument.
            args.push(format!("--entrypoint={binary}"));
            args.push(image.clone());
            args.extend(engine_args);
            Ok(LaunchCommand {
                program: req.container_runtime.program().to_string(),
                args,
                env: req.env.clone(),
                mode: ExecutionMode::Container,
                container_image: Some(image),
                container_name: Some(req.slot_name.clone()),
            })
        }
    }
}

/// Model-path argument for adapters: host path native, `/models/<file>`
/// in container mode.
fn model_arg(req: &LaunchRequest) -> Result<String, RuntimeError> {
    match req.mode {
        ExecutionMode::Native => Ok(req.model_path.display().to_string()),
        ExecutionMode::Container => container_model_path(req),
    }
}

/// Component-path argument for adapters: host path native, container
/// path under the already-mounted `/models` (model directory) or
/// `/nvme` (`NVMe` tier) roots.
fn component_arg(req: &LaunchRequest, path: &Path, label: &str) -> Result<String, RuntimeError> {
    match req.mode {
        ExecutionMode::Native => Ok(path.display().to_string()),
        ExecutionMode::Container => {
            let model_dir = host_model_dir(req);
            if let Ok(relative) = path.strip_prefix(model_dir)
                && relative
                    .components()
                    .all(|c| matches!(c, std::path::Component::Normal(_)))
                && !relative.as_os_str().is_empty()
            {
                return Ok(format!("/models/{}", relative.display()));
            }
            if let Some(nvme) = &req.nvme_tier_dir
                && let Ok(relative) = path.strip_prefix(nvme)
                && relative
                    .components()
                    .all(|c| matches!(c, std::path::Component::Normal(_)))
                && !relative.as_os_str().is_empty()
            {
                return Ok(format!("/nvme/{}", relative.display()));
            }
            Err(RuntimeError::InvalidLaunch(format!(
                "{label} component {} is outside the container's mounted Tier Store roots",
                path.display()
            )))
        }
    }
}

fn push_component_flag(
    args: &mut Vec<String>,
    req: &LaunchRequest,
    flag: &str,
    path: &Path,
    label: &str,
) -> Result<(), RuntimeError> {
    args.push(flag.to_string());
    args.push(component_arg(req, path, label)?);
    Ok(())
}

fn append_gufo_component_args(
    args: &mut Vec<String>,
    req: &LaunchRequest,
) -> Result<(), RuntimeError> {
    if req.tune.vision
        && let Some(path) = &req.components.vision_path
    {
        push_component_flag(args, req, "--mmproj", path, "vision")?;
    }
    let mode = req.tune.effective_speculation_mode();
    if mode.is_enabled() {
        let path = req.components.drafter_path.as_ref().ok_or_else(|| {
            RuntimeError::InvalidLaunch(format!(
                "tune {} enables speculation without a resolved drafter path",
                req.tune.id
            ))
        })?;
        args.push("--speculative".to_string());
        args.push(mode.as_str().to_string());
        let flag = match mode {
            SpeculationMode::Dspark => "--dspark-model",
            SpeculationMode::Dflash2 => "--dflash-model",
            SpeculationMode::Mtp => "--mtp-model",
            SpeculationMode::Off | SpeculationMode::Auto => {
                return Err(RuntimeError::InvalidLaunch(format!(
                    "tune {} speculation mode `{}` has no gufo launch flag",
                    req.tune.id,
                    mode.as_str()
                )));
            }
        };
        push_component_flag(args, req, flag, path, "drafter")?;
    }
    for overlay in &req.components.overlays {
        push_component_flag(args, req, "--lora", &overlay.path, "overlay")?;
    }
    Ok(())
}

fn append_llama_cpp_component_args(
    args: &mut Vec<String>,
    req: &LaunchRequest,
) -> Result<(), RuntimeError> {
    if req.tune.vision
        && let Some(path) = &req.components.vision_path
    {
        push_component_flag(args, req, "--mmproj", path, "vision")?;
    }
    if req.tune.effective_speculation_mode().is_enabled() {
        let path = req.components.drafter_path.as_ref().ok_or_else(|| {
            RuntimeError::InvalidLaunch(format!(
                "tune {} enables speculation without a resolved drafter path",
                req.tune.id
            ))
        })?;
        push_component_flag(args, req, "--model-draft", path, "drafter")?;
    }
    for overlay in &req.components.overlays {
        push_component_flag(args, req, "--lora", &overlay.path, "overlay")?;
    }
    Ok(())
}

/// One concrete `Engine` adapter parameterization.
///
/// All five Engines share the trait plumbing (host/port flags,
/// model argument, container wrapping in `finish`); only the binary
/// name, health path, and the engine-specific argv shape differ.
/// Each adapter is a thin struct delegating to the
/// `build_*_args` free function for its Engine (see `docs/NOTES.md`
/// M5 for the verified upstream flags behind each shape).
#[derive(Debug, Clone, Copy)]
pub struct EngineSpec {
    engine: Engine,
    binary: &'static str,
    health_path: &'static str,
    /// Whether this `Engine`'s `/v1/models` route is verified
    /// (S-04 per-`Engine` table in `docs/NOTES.md`): `gufo` and
    /// `llama-cpp` only today.
    models_verified: bool,
    /// Owned-flag spellings injected by `build_args` (S-07); the
    /// single source behind `managed_flags()` screening.
    owned_flags: &'static [&'static str],
    build_args: fn(&LaunchRequest, &str) -> Result<Vec<String>, RuntimeError>,
}

impl EngineAdapter for EngineSpec {
    fn engine(&self) -> Engine {
        self.engine
    }

    fn binary_name(&self) -> &'static str {
        self.binary
    }

    fn managed_flags(&self, _mode: ExecutionMode) -> &'static [&'static str] {
        self.owned_flags
    }

    fn health_url(&self, host: &str, port: u16) -> String {
        health_url_for(host, port, self.health_path)
    }

    fn readiness_probe_kind(&self) -> ReadinessProbeKind {
        if self.models_verified {
            ReadinessProbeKind::ModelsNonEmpty
        } else {
            ReadinessProbeKind::HealthOnly
        }
    }

    fn build_command(&self, req: &LaunchRequest) -> Result<LaunchCommand, RuntimeError> {
        let ctx = validate_request(self.engine, req)?;
        let managed = self.managed_flags(req.mode);
        screen_extra_args(self.engine, managed, &req.tune.launch.extra_args)?;
        let args = (self.build_args)(req, &ctx)?;
        let args = dedupe_owned_flags_last_wins(&args, managed);
        finish(self.binary, args, req)
    }
}

/// `libosmos`: `osmos-api --config <pack> --host --port --ctx [--engine <osmos-serve>]`.
fn build_libosmos_args(req: &LaunchRequest, ctx: &str) -> Result<Vec<String>, RuntimeError> {
    let args = vec![
        "--config".to_string(),
        model_arg(req)?,
        "--host".to_string(),
        req.host.clone(),
        "--port".to_string(),
        req.port.to_string(),
        "--ctx".to_string(),
        ctx.to_string(),
    ];
    Ok(args)
}

/// `project-maya`: the documented HTTP entry point is the `maya.sh`
/// launcher (engine binaries speak stdio `--serve` only);
/// `--model-dir`/`--context` are setup flags saved into the model
/// config, so this shape is best-effort from upstream docs (see
/// `docs/NOTES.md`).
#[allow(clippy::unnecessary_wraps)] // Infallible; uniform fn-pointer shape.
fn build_project_maya_args(req: &LaunchRequest, ctx: &str) -> Result<Vec<String>, RuntimeError> {
    let _ = ctx; // context lives in the installed config (setup flags ignored on start)
    // Installed-config start ONLY: upstream treats a non-empty
    // `--model-dir` as a SETUP request (prompts on null stdin,
    // rewrites maya-<model>.json, can download/build) — never pass
    // it for serving. `model_path` for this Engine IS the
    // `maya-<model>.json` config path (native) or its in-container
    // counterpart under /models (container).
    let config = match req.mode {
        ExecutionMode::Native => model_arg(req)?,
        ExecutionMode::Container => {
            let file_name = req.model_path.file_name().ok_or_else(|| {
                RuntimeError::InvalidLaunch(format!(
                    "model path has no file name: {}",
                    req.model_path.display()
                ))
            })?;
            format!("/models/{}", file_name.to_string_lossy())
        }
    };
    Ok(vec![
        "--config".to_string(),
        config,
        "--host".to_string(),
        req.host.clone(),
        "--port".to_string(),
        req.port.to_string(),
    ])
}

/// `gufo`: `gufo serve --host --port <llm|embedding|rerank|tts|asr|decision|image> --model <path> [--context <ctx>]`.
///
/// Non-LLM modalities (`embedding`, `rerank`, `tts`, `asr`, `decision`,
/// `image`) do not accept `--context`.
fn build_gufo_args(req: &LaunchRequest, ctx: &str) -> Result<Vec<String>, RuntimeError> {
    let mut args = vec![
        "serve".to_string(),
        "--host".to_string(),
        req.host.clone(),
        "--port".to_string(),
        req.port.to_string(),
        req.recipe.task.as_str().to_string(),
        "--model".to_string(),
        model_arg(req)?,
    ];
    if req.recipe.task == RecipeTask::Llm {
        args.push("--context".to_string());
        args.push(ctx.to_string());
    }
    append_gufo_component_args(&mut args, req)?;
    Ok(args)
}

/// `crucible-strix-halo`: `crucible serve <checkpoint> --host --port --ctx`.
fn build_crucible_args(req: &LaunchRequest, ctx: &str) -> Result<Vec<String>, RuntimeError> {
    Ok(vec![
        "serve".to_string(),
        model_arg(req)?,
        "--host".to_string(),
        req.host.clone(),
        "--port".to_string(),
        req.port.to_string(),
        "--ctx".to_string(),
        ctx.to_string(),
    ])
}

/// `llama-cpp`: `llama-server --model <gguf> --host --port --ctx-size`
/// plus `--mmproj`/`--model-draft`/`--lora` when components are enabled.
fn build_llama_cpp_args(req: &LaunchRequest, ctx: &str) -> Result<Vec<String>, RuntimeError> {
    let mut args = vec![
        "--model".to_string(),
        model_arg(req)?,
        "--host".to_string(),
        req.host.clone(),
        "--port".to_string(),
        req.port.to_string(),
        "--ctx-size".to_string(),
        ctx.to_string(),
    ];
    append_llama_cpp_component_args(&mut args, req)?;
    Ok(args)
}

/// Public adapter type for `libosmos` (`osmos-api`).
pub type LibosmosAdapter = EngineSpec;
/// Public adapter type for `project-maya` (`maya.sh`).
pub type ProjectMayaAdapter = EngineSpec;
/// Public adapter type for `gufo`.
pub type GufoAdapter = EngineSpec;
/// Public adapter type for `crucible-strix-halo`.
pub type CrucibleAdapter = EngineSpec;
/// Public adapter type for `llama-cpp` (`llama-server`).
pub type LlamaCppAdapter = EngineSpec;

/// Owned flags injected by `build_libosmos_args` (S-07), in
/// emission order. Verified spellings only (`docs/NOTES.md` M5:
/// `README.md:137-140` flag table); no short spellings are
/// verified for this `Engine`, so none are screened.
const LIBOSMOS_MANAGED_FLAGS: &[&str] = &["--config", "--host", "--port", "--ctx"];

/// Owned flags injected by `build_project_maya_args` (S-07):
/// `--config`/`--host`/`--port` only. `--model-dir` and
/// `--context` are verified upstream (M5: `docs/FLAGS.md:78,108`)
/// but are setup flags the adapter deliberately never injects on
/// a serving launch, so they stay unscreened (documented residual
/// in `docs/NOTES.md`, S-07).
const PROJECT_MAYA_MANAGED_FLAGS: &[&str] = &["--config", "--host", "--port"];

/// Owned flags injected by `build_gufo_args` (S-07). Long forms
/// are emitted after the `serve` subcommand and modality;
/// screening is by token match over the appended `extra_args`
/// regardless of position. Short aliases are the verified alternate
/// spellings of the same flags (M5: `--host`/`-i`, `--port`/`-p` in
/// `docs/cli/serve.md:35-36`; `--model`/`-m`, `--context`/`-c` in
/// `docs/cli/text.md:8-11`).
const GUFO_MANAGED_FLAGS: &[&str] = &[
    "--host",
    "-i",
    "--port",
    "-p",
    "--model",
    "-m",
    "--context",
    "-c",
    "--mmproj",
    "--speculative",
    "--dflash-model",
    "--dspark-model",
    "--mtp-model",
    "--lora",
];

/// Owned flags injected by `build_crucible_args` (S-07). The
/// checkpoint path is positional upstream (M5:
/// `docs/SERVER.md:24`), so there is no model-path flag to own.
const CRUCIBLE_MANAGED_FLAGS: &[&str] = &["--host", "--port", "--ctx"];

/// Owned flags injected by `build_llama_cpp_args` (S-07). Short
/// aliases are the verified alternate spellings (M5:
/// `tools/server/README.md:101` `-m, --model`; `:50`
/// `-c, --ctx-size`).
const LLAMA_CPP_MANAGED_FLAGS: &[&str] = &[
    "--model",
    "-m",
    "--host",
    "--port",
    "--ctx-size",
    "-c",
    "--mmproj",
    "--model-draft",
    "--lora",
];

/// Constructor for [`LibosmosAdapter`].
#[must_use]
pub const fn libosmos_adapter() -> LibosmosAdapter {
    EngineSpec {
        engine: Engine::Libosmos,
        binary: "osmos-api",
        health_path: "/health",
        models_verified: false,
        owned_flags: LIBOSMOS_MANAGED_FLAGS,
        build_args: build_libosmos_args,
    }
}

/// Constructor for [`ProjectMayaAdapter`].
#[must_use]
pub const fn project_maya_adapter() -> ProjectMayaAdapter {
    EngineSpec {
        engine: Engine::ProjectMaya,
        binary: "maya.sh",
        health_path: "/health",
        models_verified: false,
        owned_flags: PROJECT_MAYA_MANAGED_FLAGS,
        build_args: build_project_maya_args,
    }
}

/// Constructor for [`GufoAdapter`].
#[must_use]
pub const fn gufo_adapter() -> GufoAdapter {
    EngineSpec {
        engine: Engine::Gufo,
        binary: "gufo",
        health_path: "/ready",
        models_verified: true,
        owned_flags: GUFO_MANAGED_FLAGS,
        build_args: build_gufo_args,
    }
}

/// Constructor for [`CrucibleAdapter`].
#[must_use]
pub const fn crucible_adapter() -> CrucibleAdapter {
    EngineSpec {
        engine: Engine::CrucibleStrixHalo,
        binary: "crucible",
        health_path: "/health",
        models_verified: false,
        owned_flags: CRUCIBLE_MANAGED_FLAGS,
        build_args: build_crucible_args,
    }
}

/// Constructor for [`LlamaCppAdapter`].
#[must_use]
pub const fn llama_cpp_adapter() -> LlamaCppAdapter {
    EngineSpec {
        engine: Engine::LlamaCpp,
        binary: "llama-server",
        health_path: "/health",
        models_verified: true,
        owned_flags: LLAMA_CPP_MANAGED_FLAGS,
        build_args: build_llama_cpp_args,
    }
}

/// Returns the adapter for `engine`.
#[must_use]
pub fn adapter_for(engine: Engine) -> Box<dyn EngineAdapter> {
    match engine {
        Engine::Libosmos => Box::new(libosmos_adapter()),
        Engine::ProjectMaya => Box::new(project_maya_adapter()),
        Engine::Gufo => Box::new(gufo_adapter()),
        Engine::CrucibleStrixHalo => Box::new(crucible_adapter()),
        Engine::LlamaCpp => Box::new(llama_cpp_adapter()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use strixd_core::{FootprintSource, RecipeMemory, Tune, TuneLaunch};

    fn recipe(engine: Engine) -> Recipe {
        Recipe {
            schema: strixd_core::RECIPE_SCHEMA.to_string(),
            id: "test/model".to_string(),
            name: "Test Model".to_string(),
            engine,
            task: strixd_core::RecipeTask::Llm,
            revision: None,
            sha256: None,
            memory: RecipeMemory {
                estimated_ram_gib: 10.0,
                min_host_ram_gib: 32,
                context_assumption: None,
                kv_mib_per_1k_tokens: None,
                source: FootprintSource::default(),
                measured_on: None,
            },
            artifacts: Vec::new(),
            overlays: Vec::new(),
            drafter: None,
            vision: None,
        }
    }

    fn tune(extra_args: Vec<String>) -> Tune {
        Tune {
            schema: strixd_core::TUNE_SCHEMA.to_string(),
            id: "test-model-tune".to_string(),
            name: "Test Tune".to_string(),
            engine: None,
            context_length: 32_768,
            launch: TuneLaunch {
                extra_args,
                sentinel: false,
                runner_configuration: None,
            },
            vision: false,
            speculation: false,
            speculation_mode: None,
            kv_cache_quant: None,
            enable_thinking: false,
        }
    }

    fn request(engine: Engine, mode: ExecutionMode) -> LaunchRequest {
        let mut req = LaunchRequest::new(
            recipe(engine),
            tune(vec!["--extra-test".to_string()]),
            PathBuf::from("/host/tier/test-model.gguf"),
            "127.0.0.1".to_string(),
            8811,
        );
        req.mode = mode;
        req.slot_name = "strixd-slot-test".to_string();
        req.nvme_tier_dir = Some(PathBuf::from("/host/nvme"));
        if mode == ExecutionMode::Container {
            req.container_image = Some("example.test/runner:1".to_string());
        }
        req
    }

    fn adapter(engine: Engine) -> LibosmosAdapter {
        match engine {
            Engine::Libosmos => libosmos_adapter(),
            Engine::ProjectMaya => project_maya_adapter(),
            Engine::Gufo => gufo_adapter(),
            Engine::CrucibleStrixHalo => crucible_adapter(),
            Engine::LlamaCpp => llama_cpp_adapter(),
        }
    }

    fn request_with_extra(
        engine: Engine,
        mode: ExecutionMode,
        extra_args: &[&str],
    ) -> LaunchRequest {
        let mut req = request(engine, mode);
        req.tune.launch.extra_args = extra_args.iter().map(ToString::to_string).collect();
        req
    }

    #[test]
    fn accel_device_only_for_npu_configuration() {
        // W4-04: /dev/accel/accel0 passthrough is explicit-only,
        // gated to the NPU runner configuration. Plain Gufo GPU,
        // unset configuration, and unknown values never get it.
        let mut npu = request(Engine::Gufo, ExecutionMode::Container);
        npu.runner_configuration = Some(NPU_RUNNER_CONFIGURATION.to_string());
        let command = gufo_adapter()
            .build_command(&npu)
            .expect("npu container command");
        assert!(
            command
                .args
                .iter()
                .any(|arg| arg == "--device=/dev/accel/accel0"),
            "npu config must pass accel: {:?}",
            command.args
        );
        assert!(
            command.args.iter().any(|arg| arg == "--device=/dev/kfd"),
            "gpu devices still pass alongside: {:?}",
            command.args
        );

        for configuration in [
            None,
            Some("rocm-gfx1151".to_string()),
            Some("rocm-gfx1151-npu2".to_string()),
            Some(String::new()),
        ] {
            let mut plain = request(Engine::Gufo, ExecutionMode::Container);
            plain.runner_configuration = configuration.clone();
            let command = gufo_adapter()
                .build_command(&plain)
                .expect("plain container command");
            assert!(
                !command.args.iter().any(|arg| arg.contains("accel")),
                "configuration {configuration:?} must never pass accel: {:?}",
                command.args
            );
        }
    }

    #[test]
    fn accel_device_never_in_native_mode() {
        // Native mode has no container devices at all; the NPU
        // configuration changes nothing there.
        let mut npu = request(Engine::Gufo, ExecutionMode::Native);
        npu.runner_configuration = Some(NPU_RUNNER_CONFIGURATION.to_string());
        let command = gufo_adapter()
            .build_command(&npu)
            .expect("npu native command");
        assert_eq!(command.mode, ExecutionMode::Native);
        assert!(
            !command.args.iter().any(|arg| arg.contains("accel")),
            "native argv must not mention accel: {:?}",
            command.args
        );
    }

    fn strings(args: &[&str]) -> Vec<String> {
        args.iter().map(ToString::to_string).collect()
    }

    fn assert_no_shell(command: &LaunchCommand) {
        assert_ne!(command.program, "sh");
        assert_ne!(command.program, "bash");
        assert!(
            command.args.iter().all(|arg| arg != "sh" && arg != "-c"),
            "argv must not contain a shell invocation: {:?}",
            command.args
        );
        assert_eq!(
            command.args.last().expect("extra args last"),
            "--extra-test",
            "recipe extra_args must be appended last"
        );
    }

    fn assert_container(command: &LaunchCommand, binary: &str, inner_model: &str) {
        // project-maya needs a writable --model-dir (upstream docs).
        let models_mount = if binary == "maya.sh" {
            "/host/tier:/models:rw"
        } else {
            "/host/tier:/models:ro"
        };
        assert!(
            matches!(command.program.as_str(), "podman" | "docker"),
            "container program must be podman/docker, got {}",
            command.program
        );
        assert_eq!(command.mode, ExecutionMode::Container);
        assert_eq!(
            command.container_image.as_deref(),
            Some("example.test/runner:1")
        );
        for expected in [
            "run",
            "--rm",
            "--name",
            "strixd-slot-test",
            "--network=host",
            "--device=/dev/kfd",
            "--device=/dev/dri",
            "-v",
            models_mount,
            "/host/nvme:/nvme:ro",
            &format!("--entrypoint={binary}"),
            "example.test/runner:1",
        ] {
            assert!(
                command.args.iter().any(|arg| arg == expected),
                "container args missing {expected}: {:?}",
                command.args
            );
        }
        assert!(
            command.args.iter().any(|arg| arg == inner_model),
            "container args missing inner model path {inner_model}: {:?}",
            command.args
        );
        let image_at = command
            .args
            .iter()
            .position(|arg| arg == "example.test/runner:1")
            .expect("image present");
        assert_eq!(
            command.args[image_at - 1],
            format!("--entrypoint={binary}"),
            "binary must be passed via --entrypoint before the image"
        );
    }

    #[test]
    fn adapter_for_covers_all_engines_and_anthropic_mirror() {
        for (engine, binary) in [
            (Engine::Libosmos, "osmos-api"),
            (Engine::ProjectMaya, "maya.sh"),
            (Engine::Gufo, "gufo"),
            (Engine::CrucibleStrixHalo, "crucible"),
            (Engine::LlamaCpp, "llama-server"),
        ] {
            let adapter = adapter_for(engine);
            assert_eq!(adapter.engine(), engine);
            assert_eq!(adapter.binary_name(), binary);
            assert_eq!(
                adapter.supports_anthropic(),
                crate::supports_native_anthropic(engine),
                "{engine:?} supports_anthropic must mirror supports_native_anthropic"
            );
            assert_eq!(
                adapter.supports_responses(),
                crate::supports_native_responses(engine),
                "{engine:?} supports_responses must mirror supports_native_responses"
            );
        }
    }

    #[test]
    fn readiness_probe_kind_matches_verified_models_table() {
        // S-04 per-Engine table (docs/NOTES.md): verified
        // `/v1/models` only for gufo + llama-cpp; the rest stay
        // health-only (zero change).
        for (adapter, expected) in [
            (
                libosmos_adapter().readiness_probe_kind(),
                ReadinessProbeKind::HealthOnly,
            ),
            (
                project_maya_adapter().readiness_probe_kind(),
                ReadinessProbeKind::HealthOnly,
            ),
            (
                gufo_adapter().readiness_probe_kind(),
                ReadinessProbeKind::ModelsNonEmpty,
            ),
            (
                crucible_adapter().readiness_probe_kind(),
                ReadinessProbeKind::HealthOnly,
            ),
            (
                llama_cpp_adapter().readiness_probe_kind(),
                ReadinessProbeKind::ModelsNonEmpty,
            ),
        ] {
            assert_eq!(adapter, expected);
        }
        assert_eq!(
            gufo_adapter().readiness_url("127.0.0.1", 8080),
            Some("http://127.0.0.1:8080/v1/models".to_string())
        );
        assert_eq!(
            llama_cpp_adapter().readiness_url("::1", 8080),
            Some("http://[::1]:8080/v1/models".to_string())
        );
        assert_eq!(libosmos_adapter().readiness_url("127.0.0.1", 8091), None);
        assert_eq!(
            project_maya_adapter().readiness_url("127.0.0.1", 8080),
            None
        );
        assert_eq!(crucible_adapter().readiness_url("127.0.0.1", 8790), None);
    }

    #[test]
    fn health_urls_match_verified_paths() {
        assert_eq!(
            libosmos_adapter().health_url("127.0.0.1", 8091),
            "http://127.0.0.1:8091/health"
        );
        assert_eq!(
            project_maya_adapter().health_url("127.0.0.1", 8080),
            "http://127.0.0.1:8080/health"
        );
        assert_eq!(
            gufo_adapter().health_url("127.0.0.1", 8080),
            "http://127.0.0.1:8080/ready"
        );
        assert_eq!(
            crucible_adapter().health_url("127.0.0.1", 8790),
            "http://127.0.0.1:8790/health"
        );
        assert_eq!(
            llama_cpp_adapter().health_url("::1", 8080),
            "http://[::1]:8080/health"
        );
    }

    #[test]
    fn libosmos_native_and_container_commands() {
        let native = libosmos_adapter()
            .build_command(&request(Engine::Libosmos, ExecutionMode::Native))
            .expect("native libosmos");
        assert_eq!(native.program, "osmos-api");
        assert_eq!(native.mode, ExecutionMode::Native);
        assert_eq!(
            native.args,
            [
                "--config",
                "/host/tier/test-model.gguf",
                "--host",
                "127.0.0.1",
                "--port",
                "8811",
                "--ctx",
                "32768",
                "--extra-test",
            ]
        );
        assert_no_shell(&native);

        let container = libosmos_adapter()
            .build_command(&request(Engine::Libosmos, ExecutionMode::Container))
            .expect("container libosmos");
        assert_container(&container, "osmos-api", "/models/test-model.gguf");
        assert_no_shell(&container);
    }

    #[test]
    fn project_maya_native_and_container_commands() {
        let native = project_maya_adapter()
            .build_command(&request(Engine::ProjectMaya, ExecutionMode::Native))
            .expect("native maya");
        assert_eq!(native.program, "maya.sh");
        assert_eq!(
            native.args,
            [
                "--config",
                "/host/tier/test-model.gguf",
                "--host",
                "127.0.0.1",
                "--port",
                "8811",
                "--extra-test",
            ]
        );
        assert_no_shell(&native);

        let container = project_maya_adapter()
            .build_command(&request(Engine::ProjectMaya, ExecutionMode::Container))
            .expect("container maya");
        assert_container(&container, "maya.sh", "/models/test-model.gguf");
        assert_no_shell(&container);
    }

    #[test]
    fn gufo_native_and_container_commands() {
        let native = gufo_adapter()
            .build_command(&request(Engine::Gufo, ExecutionMode::Native))
            .expect("native gufo");
        assert_eq!(native.program, "gufo");
        assert_eq!(
            native.args,
            [
                "serve",
                "--host",
                "127.0.0.1",
                "--port",
                "8811",
                "llm",
                "--model",
                "/host/tier/test-model.gguf",
                "--context",
                "32768",
                "--extra-test",
            ]
        );
        assert_no_shell(&native);

        let container = gufo_adapter()
            .build_command(&request(Engine::Gufo, ExecutionMode::Container))
            .expect("container gufo");
        assert_container(&container, "gufo", "/models/test-model.gguf");
        assert_no_shell(&container);
    }

    #[test]
    fn crucible_native_and_container_commands() {
        let native = crucible_adapter()
            .build_command(&request(Engine::CrucibleStrixHalo, ExecutionMode::Native))
            .expect("native crucible");
        assert_eq!(native.program, "crucible");
        assert_eq!(
            native.args,
            [
                "serve",
                "/host/tier/test-model.gguf",
                "--host",
                "127.0.0.1",
                "--port",
                "8811",
                "--ctx",
                "32768",
                "--extra-test",
            ]
        );
        assert_no_shell(&native);

        let container = crucible_adapter()
            .build_command(&request(
                Engine::CrucibleStrixHalo,
                ExecutionMode::Container,
            ))
            .expect("container crucible");
        assert_container(&container, "crucible", "/models/test-model.gguf");
        assert_no_shell(&container);
    }

    #[test]
    fn llama_cpp_native_and_container_commands() {
        let native = llama_cpp_adapter()
            .build_command(&request(Engine::LlamaCpp, ExecutionMode::Native))
            .expect("native llama");
        assert_eq!(native.program, "llama-server");
        assert_eq!(
            native.args,
            [
                "--model",
                "/host/tier/test-model.gguf",
                "--host",
                "127.0.0.1",
                "--port",
                "8811",
                "--ctx-size",
                "32768",
                "--extra-test",
            ]
        );
        assert_no_shell(&native);

        let mut docker_req = request(Engine::LlamaCpp, ExecutionMode::Container);
        docker_req.container_runtime = ContainerRuntime::Docker;
        let container = llama_cpp_adapter()
            .build_command(&docker_req)
            .expect("docker llama");
        assert_eq!(container.program, "docker");
        assert_container(&container, "llama-server", "/models/test-model.gguf");
        // assert_container checks podman; docker program checked above.
        assert_no_shell(&container);
    }

    #[test]
    fn container_without_image_and_engine_mismatch_are_rejected() {
        let mut req = request(Engine::LlamaCpp, ExecutionMode::Container);
        req.container_image = None;
        let error = llama_cpp_adapter()
            .build_command(&req)
            .expect_err("container without image must fail");
        assert!(
            matches!(error, RuntimeError::InvalidLaunch(_)),
            "got {error:?}"
        );

        let mismatched = request(Engine::Gufo, ExecutionMode::Native);
        let error = llama_cpp_adapter()
            .build_command(&mismatched)
            .expect_err("engine mismatch must fail");
        assert!(
            matches!(error, RuntimeError::InvalidLaunch(_)),
            "got {error:?}"
        );
    }

    #[test]
    fn managed_flags_tables_match_verified_owned_flags() {
        // S-07 per-Engine tables (docs/NOTES.md, S-07 provenance):
        // identical in native and container mode.
        for (engine, expected) in [
            (
                Engine::Libosmos,
                &["--config", "--host", "--port", "--ctx"][..],
            ),
            (Engine::ProjectMaya, &["--config", "--host", "--port"][..]),
            (
                Engine::Gufo,
                &[
                    "--host",
                    "-i",
                    "--port",
                    "-p",
                    "--model",
                    "-m",
                    "--context",
                    "-c",
                    "--mmproj",
                    "--speculative",
                    "--dflash-model",
                    "--dspark-model",
                    "--mtp-model",
                    "--lora",
                ][..],
            ),
            (
                Engine::CrucibleStrixHalo,
                &["--host", "--port", "--ctx"][..],
            ),
            (
                Engine::LlamaCpp,
                &[
                    "--model",
                    "-m",
                    "--host",
                    "--port",
                    "--ctx-size",
                    "-c",
                    "--mmproj",
                    "--model-draft",
                    "--lora",
                ][..],
            ),
        ] {
            for mode in [ExecutionMode::Native, ExecutionMode::Container] {
                assert_eq!(
                    adapter(engine).managed_flags(mode),
                    expected,
                    "{engine:?} managed flags in {mode:?} mode"
                );
            }
        }
    }

    #[test]
    fn universal_managed_flags_match_adapter_union() {
        // Core's save-time universal set is the union of the five
        // adapter tables; pin the two so they cannot drift.
        let mut union: Vec<&str> = [
            Engine::Libosmos,
            Engine::ProjectMaya,
            Engine::Gufo,
            Engine::CrucibleStrixHalo,
            Engine::LlamaCpp,
        ]
        .iter()
        .flat_map(|engine| {
            adapter(*engine)
                .managed_flags(ExecutionMode::Native)
                .iter()
                .copied()
        })
        .collect();
        union.sort_unstable();
        union.dedup();
        let mut universal = strixd_core::UNIVERSAL_MANAGED_FLAGS.to_vec();
        universal.sort_unstable();
        assert_eq!(union, universal);
    }

    #[test]
    fn extra_args_owned_flags_rejected_at_launch_all_spellings() {
        // S-07 launch screen, table-driven per Engine: every owned
        // flag in every spelling (`--flag`, `--flag=value`, `-f`,
        // `-f=value`, attached `-fvalue`, `_`/`-` folding) must
        // fail with `InvalidLaunch` naming the declared flag and
        // the owning Engine — in native AND container mode.
        let cases: &[(Engine, &[&str], &str)] = &[
            (Engine::Libosmos, &["--config", "/tmp/pack"], "--config"),
            (Engine::Libosmos, &["--config=/tmp/pack"], "--config"),
            (Engine::Libosmos, &["--host", "0.0.0.0"], "--host"),
            (Engine::Libosmos, &["--port=9999"], "--port"),
            (Engine::Libosmos, &["--ctx", "8192"], "--ctx"),
            (
                Engine::ProjectMaya,
                &["--config=/tmp/maya.json"],
                "--config",
            ),
            (Engine::ProjectMaya, &["--host=0.0.0.0"], "--host"),
            (Engine::ProjectMaya, &["--port", "9999"], "--port"),
            (Engine::Gufo, &["--host", "0.0.0.0"], "--host"),
            (Engine::Gufo, &["-i", "0.0.0.0"], "-i"),
            (Engine::Gufo, &["-i0.0.0.0"], "-i"),
            (Engine::Gufo, &["-i=0.0.0.0"], "-i"),
            (Engine::Gufo, &["--port=8080"], "--port"),
            (Engine::Gufo, &["-p8080"], "-p"),
            (Engine::Gufo, &["-p=8080"], "-p"),
            (Engine::Gufo, &["--model=/tmp/m.gguf"], "--model"),
            (Engine::Gufo, &["-m/tmp/m.gguf"], "-m"),
            (Engine::Gufo, &["--context=8192"], "--context"),
            (Engine::Gufo, &["-c8192"], "-c"),
            (Engine::CrucibleStrixHalo, &["--host=0.0.0.0"], "--host"),
            (Engine::CrucibleStrixHalo, &["--port", "8791"], "--port"),
            (Engine::CrucibleStrixHalo, &["--ctx=8192"], "--ctx"),
            (Engine::LlamaCpp, &["--model", "/tmp/m.gguf"], "--model"),
            (Engine::LlamaCpp, &["-m/tmp/m.gguf"], "-m"),
            (Engine::LlamaCpp, &["-m=/tmp/m.gguf"], "-m"),
            (Engine::LlamaCpp, &["--host=0.0.0.0"], "--host"),
            (Engine::LlamaCpp, &["--port=9932"], "--port"),
            (Engine::LlamaCpp, &["--ctx-size", "8192"], "--ctx-size"),
            (Engine::LlamaCpp, &["--ctx_size=8192"], "--ctx-size"),
            (Engine::LlamaCpp, &["-c8192"], "-c"),
            // A bare owned flag matches even in value position of
            // a preceding non-owned flag (token scan, no value
            // consumption).
            (Engine::LlamaCpp, &["--flash-attn", "--port"], "--port"),
        ];
        for (engine, extra_args, declared) in cases {
            for mode in [ExecutionMode::Native, ExecutionMode::Container] {
                let req = request_with_extra(*engine, mode, extra_args);
                let err = adapter(*engine)
                    .build_command(&req)
                    .expect_err("owned flag in extra_args must be rejected at launch");
                let message = err.to_string();
                assert!(
                    matches!(err, RuntimeError::InvalidLaunch(_)),
                    "{engine:?} {extra_args:?} must be InvalidLaunch, got {err:?}"
                );
                assert!(
                    message.contains(declared)
                        && message.contains(&format!("owned by Engine {}", engine.as_str())),
                    "{engine:?} {extra_args:?} must name {declared} + owning Engine, got {message}"
                );
            }
        }
    }

    #[test]
    fn extra_args_non_owned_and_post_terminator_pass_at_launch() {
        // S-07 pass-throughs at launch: sibling-catalog flags,
        // near-miss names (`--ports` is not `--port`), case
        // variants, malformed tokens, anything after `--`, and
        // flags owned by OTHER Engines (the launch screen is
        // per-Engine; the broader save-time union lives in core).
        let generic_pass: &[&[&str]] = &[
            &["--speculative-legacy"],
            &["--dflash2"],
            &["--flash-attn", "on"],
            &["--ports"],
            &["--Port=9999"],
            &["=x", "-", "--=x"],
            &["--", "--port", "-p8080", "--model"],
        ];
        let engines = [
            Engine::Libosmos,
            Engine::ProjectMaya,
            Engine::Gufo,
            Engine::CrucibleStrixHalo,
            Engine::LlamaCpp,
        ];
        for engine in engines {
            for extra_args in generic_pass {
                let req = request_with_extra(engine, ExecutionMode::Native, extra_args);
                let command = adapter(engine)
                    .build_command(&req)
                    .unwrap_or_else(|err| panic!("{engine:?} {extra_args:?} must pass, got {err}"));
                assert!(
                    command.args.ends_with(&strings(extra_args)),
                    "{engine:?} {extra_args:?} must be appended untouched: {:?}",
                    command.args
                );
            }
        }
        // Cross-Engine flags this adapter does not inject pass the
        // launch screen (per-Engine authoritative tables).
        for (engine, extra_args) in [
            (Engine::Libosmos, &["--model"][..]),
            (Engine::ProjectMaya, &["--ctx", "8192"][..]),
            (Engine::Gufo, &["--ctx"][..]),
            (Engine::CrucibleStrixHalo, &["--config", "/tmp/pack"][..]),
            (Engine::LlamaCpp, &["--config"][..]),
            // Documented residual (docs/NOTES.md, S-07):
            // project-maya's verified-but-not-injected setup flags
            // stay unscreened at launch.
            (Engine::ProjectMaya, &["--model-dir", "/tmp/models"][..]),
            (Engine::ProjectMaya, &["--context", "8192"][..]),
        ] {
            let req = request_with_extra(engine, ExecutionMode::Native, extra_args);
            adapter(engine).build_command(&req).unwrap_or_else(|err| {
                panic!("{engine:?} {extra_args:?} must pass launch, got {err}")
            });
        }
    }

    #[test]
    fn dedupe_owned_flags_last_wins_deterministically() {
        // S-07 shared helper: duplicate owned flags in
        // adapter-assembled argv keep only the last occurrence (at
        // its last position); non-owned duplicates pass through.
        let managed = llama_cpp_adapter().managed_flags(ExecutionMode::Native);
        assert_eq!(
            dedupe_owned_flags_last_wins(
                &strings(&[
                    "--host",
                    "127.0.0.1",
                    "--port",
                    "1111",
                    "--model",
                    "/tmp/m.gguf",
                    "--port",
                    "2222",
                    "--other",
                    "x",
                    "--other",
                    "y",
                ]),
                managed,
            ),
            strings(&[
                "--host",
                "127.0.0.1",
                "--model",
                "/tmp/m.gguf",
                "--port",
                "2222",
                "--other",
                "x",
                "--other",
                "y",
            ])
        );
        // Joined and attached forms group with no following value.
        assert_eq!(
            dedupe_owned_flags_last_wins(&strings(&["--port=1111", "--port=2222"]), managed),
            strings(&["--port=2222"])
        );
        assert_eq!(
            dedupe_owned_flags_last_wins(&strings(&["-c1111", "-c2222"]), managed),
            strings(&["-c2222"])
        );
        // `_`/`-` folding keys duplicates onto the declared flag.
        assert_eq!(
            dedupe_owned_flags_last_wins(
                &strings(&["--ctx-size", "1111", "--ctx_size", "2222"]),
                managed,
            ),
            strings(&["--ctx_size", "2222"])
        );
        // No duplicates: argv unchanged.
        let clean = strings(&["serve", "--host", "127.0.0.1", "--port", "8080"]);
        assert_eq!(dedupe_owned_flags_last_wins(&clean, managed), clean);
    }

    #[test]
    fn same_recipe_under_two_tunes_builds_different_argv() {
        // S-26 acceptance: one Recipe + two Tunes -> different
        // adapter argv (context + extra_args come from the Tune,
        // never the Recipe).
        let recipe = recipe(Engine::LlamaCpp);
        let tune_a = Tune {
            context_length: 8192,
            launch: TuneLaunch {
                extra_args: vec!["--flash-attn".to_string()],
                sentinel: false,
                runner_configuration: None,
            },
            ..tune(Vec::new())
        };
        let tune_b = Tune {
            context_length: 131_072,
            launch: TuneLaunch {
                extra_args: vec!["--speculative".to_string()],
                sentinel: false,
                runner_configuration: None,
            },
            ..tune(Vec::new())
        };
        let build = |tune: Tune| {
            let mut req = LaunchRequest::new(
                recipe.clone(),
                tune,
                PathBuf::from("/host/tier/test-model.gguf"),
                "127.0.0.1".to_string(),
                8811,
            );
            req.slot_name = "strixd-slot-test".to_string();
            llama_cpp_adapter()
                .build_command(&req)
                .expect("valid launch")
        };
        let command_a = build(tune_a);
        let command_b = build(tune_b);
        assert_ne!(command_a.args, command_b.args);
        assert!(
            command_a
                .args
                .windows(2)
                .any(|pair| pair == ["--ctx-size", "8192"]),
            "tune A context in argv: {:?}",
            command_a.args
        );
        assert!(
            command_b
                .args
                .windows(2)
                .any(|pair| pair == ["--ctx-size", "131072"]),
            "tune B context in argv: {:?}",
            command_b.args
        );
        assert_eq!(
            command_a.args.last().map(String::as_str),
            Some("--flash-attn")
        );
        assert_eq!(
            command_b.args.last().map(String::as_str),
            Some("--speculative")
        );
    }

    #[test]
    fn non_gufo_adapters_reject_non_llm_tasks_fail_closed() {
        for engine in [
            Engine::Libosmos,
            Engine::ProjectMaya,
            Engine::CrucibleStrixHalo,
            Engine::LlamaCpp,
        ] {
            for task in [
                RecipeTask::Embedding,
                RecipeTask::Rerank,
                RecipeTask::Tts,
                RecipeTask::Asr,
                RecipeTask::Decision,
                RecipeTask::Image,
            ] {
                let mut req = request(engine, ExecutionMode::Native);
                req.recipe.task = task;
                let error = adapter(engine)
                    .build_command(&req)
                    .expect_err("non-gufo adapter must reject non-LLM task");
                assert!(
                    matches!(error, RuntimeError::InvalidLaunch(_)),
                    "{engine:?} task {}: {error:?}",
                    task.as_str()
                );
                let message = error.to_string();
                assert!(
                    message.contains(task.as_str()) && message.contains(engine.as_str()),
                    "error names task and engine: {message}"
                );
            }
            // The LLM default stays supported for every engine.
            let llm = request(engine, ExecutionMode::Native);
            adapter(engine)
                .build_command(&llm)
                .expect("LLM task remains supported");
        }
    }

    #[test]
    fn gufo_companion_tasks_omit_context() {
        for (wire, subcmd) in [
            ("embedding", "embedding"),
            ("rerank", "rerank"),
            ("tts", "tts"),
            ("asr", "asr"),
            ("decision", "decision"),
            ("image", "image"),
        ] {
            let task: RecipeTask = serde_json::from_str(&format!("\"{wire}\""))
                .expect("modality task must deserialize");
            let mut req = request(Engine::Gufo, ExecutionMode::Native);
            req.recipe.task = task;
            let cmd = gufo_adapter().build_command(&req).expect("build command");
            assert!(cmd.args.iter().any(|a| a == subcmd), "{:?}", cmd.args);
            assert!(
                !cmd.args.iter().any(|a| a == "--context"),
                "companion task {subcmd} must not pass --context: {:?}",
                cmd.args
            );
        }
    }

    fn temp_component_dir(tag: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |duration| duration.as_nanos());
        let dir = std::env::temp_dir().join(format!(
            "strixd-adapters-{tag}-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("create temp component dir");
        dir
    }

    fn write_component(dir: &std::path::Path, name: &str) -> PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, b"component bytes").expect("write component fixture");
        path
    }

    fn component_recipe(engine: Engine, dir: &std::path::Path) -> Recipe {
        let mut recipe = recipe(engine);
        recipe.drafter = Some(strixd_core::RecipeComponent {
            tier: Some(strixd_core::ArtifactTier::ModelDir),
            source: "local://drafter.gguf".to_string(),
            revision: None,
            sha256: None,
        });
        recipe.vision = Some(strixd_core::RecipeComponent {
            tier: Some(strixd_core::ArtifactTier::ModelDir),
            source: "local://mmproj.gguf".to_string(),
            revision: None,
            sha256: None,
        });
        let _ = dir;
        recipe
    }

    fn component_request(
        engine: Engine,
        mode: ExecutionMode,
        dir: &std::path::Path,
    ) -> LaunchRequest {
        let recipe = component_recipe(engine, dir);
        let mut tune = tune(Vec::new());
        tune.vision = true;
        tune.speculation_mode = Some(SpeculationMode::Dflash2);
        let mut req = LaunchRequest::new(
            recipe,
            tune,
            dir.join("model.gguf"),
            "127.0.0.1".to_string(),
            8811,
        );
        req.mode = mode;
        if mode == ExecutionMode::Container {
            req.container_image = Some("ghcr.io/example/runner:test".to_string());
        }
        req.components = LaunchComponents {
            drafter_path: Some(dir.join("drafter.gguf")),
            vision_path: Some(dir.join("mmproj.gguf")),
            overlays: vec![ResolvedOverlay {
                kind: "overlay".to_string(),
                path: dir.join("overlay.gguf"),
            }],
        };
        req.runner_draft_kinds = Some(vec!["dflash2".to_string()]);
        req
    }

    #[test]
    fn gufo_component_flags_native_and_container_snapshots() {
        let dir = temp_component_dir("gufo");
        for name in ["model.gguf", "drafter.gguf", "mmproj.gguf", "overlay.gguf"] {
            write_component(&dir, name);
        }
        let native = gufo_adapter()
            .build_command(&component_request(
                Engine::Gufo,
                ExecutionMode::Native,
                &dir,
            ))
            .expect("native gufo components");
        let native_args: Vec<&str> = native.args.iter().map(String::as_str).collect();
        assert!(
            native_args
                .windows(2)
                .any(|w| w == ["--mmproj", dir.join("mmproj.gguf").to_str().expect("utf8")]),
            "{native_args:?}"
        );
        assert!(
            native_args
                .windows(3)
                .any(|w| w == ["--speculative", "dflash2", "--dflash-model"]),
            "{native_args:?}"
        );
        assert!(
            native_args.windows(2).any(|w| w
                == [
                    "--dflash-model",
                    dir.join("drafter.gguf").to_str().expect("utf8")
                ]),
            "{native_args:?}"
        );
        assert!(
            native_args
                .windows(2)
                .any(|w| w == ["--lora", dir.join("overlay.gguf").to_str().expect("utf8")]),
            "{native_args:?}"
        );

        let container = gufo_adapter()
            .build_command(&component_request(
                Engine::Gufo,
                ExecutionMode::Container,
                &dir,
            ))
            .expect("container gufo components");
        let container_args: Vec<&str> = container.args.iter().map(String::as_str).collect();
        assert!(
            container_args
                .windows(2)
                .any(|w| w == ["--mmproj", "/models/mmproj.gguf"]),
            "{container_args:?}"
        );
        assert!(
            container_args
                .windows(3)
                .any(|w| w == ["--speculative", "dflash2", "--dflash-model"]),
            "{container_args:?}"
        );
        assert!(
            container_args
                .windows(2)
                .any(|w| w == ["--dflash-model", "/models/drafter.gguf"]),
            "{container_args:?}"
        );
        assert!(
            container_args
                .windows(2)
                .any(|w| w == ["--lora", "/models/overlay.gguf"]),
            "{container_args:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn llama_cpp_component_flags_and_mode_specific_gufo_flags() {
        let dir = temp_component_dir("llama");
        for name in ["model.gguf", "drafter.gguf", "mmproj.gguf", "overlay.gguf"] {
            write_component(&dir, name);
        }
        let command = llama_cpp_adapter()
            .build_command(&component_request(
                Engine::LlamaCpp,
                ExecutionMode::Native,
                &dir,
            ))
            .expect("llama components");
        let args: Vec<&str> = command.args.iter().map(String::as_str).collect();
        assert!(
            args.windows(2)
                .any(|w| w == ["--mmproj", dir.join("mmproj.gguf").to_str().expect("utf8")]),
            "{args:?}"
        );
        assert!(
            args.windows(2).any(|w| w
                == [
                    "--model-draft",
                    dir.join("drafter.gguf").to_str().expect("utf8")
                ]),
            "{args:?}"
        );
        assert!(
            args.windows(2)
                .any(|w| w == ["--lora", dir.join("overlay.gguf").to_str().expect("utf8")]),
            "{args:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);

        // Mode-specific path flags on gufo: mtp -> --mtp-model,
        // dspark -> --dspark-model.
        for (mode, expected_flag) in [
            (SpeculationMode::Mtp, "--mtp-model"),
            (SpeculationMode::Dspark, "--dspark-model"),
        ] {
            let dir = temp_component_dir("modes");
            for name in ["model.gguf", "drafter.gguf", "mmproj.gguf", "overlay.gguf"] {
                write_component(&dir, name);
            }
            let mut req = component_request(Engine::Gufo, ExecutionMode::Native, &dir);
            req.tune.vision = false;
            req.components.overlays.clear();
            req.tune.speculation_mode = Some(mode);
            req.runner_draft_kinds = Some(vec![mode.as_str().to_string()]);
            let cmd = gufo_adapter().build_command(&req).expect("mode command");
            let args: Vec<&str> = cmd.args.iter().map(String::as_str).collect();
            assert!(
                args.windows(2).any(|w| w[0] == expected_flag),
                "{mode:?}: {args:?}"
            );
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    #[test]
    fn component_preflight_rejects_missing_unsupported_quant_and_draft_gates() {
        let dir = temp_component_dir("preflight");
        for name in ["model.gguf", "drafter.gguf", "mmproj.gguf", "overlay.gguf"] {
            write_component(&dir, name);
        }
        // Missing component file is a named preflight error.
        let mut missing = component_request(Engine::Gufo, ExecutionMode::Native, &dir);
        missing.components.drafter_path = Some(dir.join("gone.gguf"));
        let err = gufo_adapter()
            .build_command(&missing)
            .expect_err("missing drafter must fail");
        assert!(matches!(err, RuntimeError::InvalidLaunch(_)), "{err:?}");
        assert!(
            err.to_string().contains("drafter") && err.to_string().contains("missing"),
            "{err}"
        );

        // gufo 0.45 rejects --kv-quant, so typed KV precision fails closed.
        let mut quant = request(Engine::Gufo, ExecutionMode::Native);
        quant.tune.kv_cache_quant = Some(strixd_core::KvCacheQuant::Q8);
        let err = gufo_adapter()
            .build_command(&quant)
            .expect_err("kv quant unsupported");
        assert!(
            err.to_string().contains("kv_cache_quant") && err.to_string().contains("--kv-quant"),
            "{err}"
        );
        let mut llama_quant = request(Engine::LlamaCpp, ExecutionMode::Native);
        llama_quant.tune.kv_cache_quant = Some(strixd_core::KvCacheQuant::Q4);
        assert!(llama_cpp_adapter().build_command(&llama_quant).is_err());

        // RunnerSupports.draft_kinds gates typed speculation mode.
        let mut gate = component_request(Engine::Gufo, ExecutionMode::Native, &dir);
        gate.runner_draft_kinds = Some(vec!["mtp".to_string()]);
        let err = gufo_adapter()
            .build_command(&gate)
            .expect_err("draft kind gate");
        assert!(
            err.to_string().contains("draft_kinds") && err.to_string().contains("dflash2"),
            "{err}"
        );

        // Legacy bool speculation=true maps to Auto and is rejected
        // with guidance to pick an explicit mode.
        let mut legacy = component_request(Engine::Gufo, ExecutionMode::Native, &dir);
        legacy.tune.speculation = true;
        legacy.tune.speculation_mode = None;
        let err = gufo_adapter()
            .build_command(&legacy)
            .expect_err("auto needs explicit mode");
        assert!(err.to_string().contains("speculation_mode"), "{err}");

        // Unsupported engines fail closed for requested components.
        let mut maya = request(Engine::ProjectMaya, ExecutionMode::Native);
        maya.tune.vision = true;
        maya.recipe.vision = Some(strixd_core::RecipeComponent {
            tier: Some(strixd_core::ArtifactTier::ModelDir),
            source: "local://mmproj.gguf".to_string(),
            revision: None,
            sha256: None,
        });
        maya.components.vision_path = Some(dir.join("mmproj.gguf"));
        let err = project_maya_adapter()
            .build_command(&maya)
            .expect_err("maya components");
        assert!(err.to_string().contains("does not support recipe"), "{err}");

        // Declared overlays whose resolution failed must not be
        // silently dropped at launch (fail closed).
        let mut unresolved = component_request(Engine::Gufo, ExecutionMode::Native, &dir);
        unresolved
            .recipe
            .overlays
            .push(strixd_core::RecipeComponent {
                tier: Some(strixd_core::ArtifactTier::ModelDir),
                source: "local://overlay.gguf".to_string(),
                revision: None,
                sha256: None,
            });
        unresolved.components.overlays.clear();
        let err = gufo_adapter()
            .build_command(&unresolved)
            .expect_err("unresolved overlay must fail closed");
        assert!(
            err.to_string().contains("overlay") && err.to_string().contains("resolved"),
            "{err}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
