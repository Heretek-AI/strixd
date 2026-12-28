//! Shared doctor report assembly for the CLI `doctor` command and
//! `GET /api/v1/doctor` (#237).
//!
//! The sysfs crate owns the host-check primitives; this module owns
//! the shared composition that adds the config-error, store-schema,
//! context-envelope, and managed-path permission checks so CLI and
//! HTTP surfaces cannot drift in their check set or classification.

use std::ffi::OsString;
use std::path::PathBuf;

use strixd_core::{RecipeCatalog, StrixdConfig};
use strixd_sysfs::{DoctorCheck, DoctorReport, DoctorStatus, HostMemoryReader};

use crate::SysfsRoots;

/// Injectable filesystem paths for the CLI-appended doctor checks
/// (`permissions` and `schema_version`). Defaults are the real host
/// paths; tests point them at a temp fixture root.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DoctorPaths {
    /// Audit root for managed-path permissions (`/` in production).
    pub audit_root: PathBuf,
    /// `passwd` file used to resolve the `strixd` service account.
    pub passwd: PathBuf,
    /// systemd dynamic-user directory used as identity fallback.
    pub dynamic_uid_dir: PathBuf,
    /// Store database path override for the schema check (`None`
    /// resolves `STATE_DIRECTORY` / `XDG_DATA_HOME` / `HOME`).
    pub data_db_path: Option<PathBuf>,
}

impl Default for DoctorPaths {
    fn default() -> Self {
        Self {
            audit_root: PathBuf::from("/"),
            passwd: PathBuf::from("/etc/passwd"),
            dynamic_uid_dir: PathBuf::from("/run/systemd/dynamic-uid"),
            data_db_path: None,
        }
    }
}

/// Inputs for [`assemble_doctor_report`]. `config_error` carries a
/// CLI config-load failure (the API serves only valid configs); a
/// `None` `data_db_path` resolves the environment the same way the
/// CLI `doctor` / `serve` commands do.
#[derive(Debug, Clone)]
pub struct DoctorRequest {
    pub roots: SysfsRoots,
    pub config: StrixdConfig,
    pub config_error: Option<String>,
    pub paths: DoctorPaths,
    pub path_dirs: Vec<PathBuf>,
}

/// First entry of a systemd directory environment variable, matching
/// the CLI `serve`/`doctor` path precedence.
fn first_path_entry(value: Option<&OsString>) -> Option<PathBuf> {
    value.and_then(|raw| std::env::split_paths(raw).find(|entry| !entry.as_os_str().is_empty()))
}

/// Resolves the store database path from `STATE_DIRECTORY`,
/// `XDG_DATA_HOME`, and `HOME`. Shared by CLI `doctor`, `serve`, and
/// the gateway API so the schema check probes the same database.
#[must_use]
pub fn data_db_path_from(
    state_directory: Option<&OsString>,
    xdg_data_home: Option<&OsString>,
    home: Option<&OsString>,
) -> Option<PathBuf> {
    if let Some(dir) = first_path_entry(state_directory) {
        return Some(dir.join("strixd.db"));
    }
    if let Some(dir) = xdg_data_home.filter(|value| !value.is_empty()) {
        return Some(PathBuf::from(dir).join("strixd").join("strixd.db"));
    }
    home.filter(|home| !home.is_empty())
        .map(|home| PathBuf::from(home).join(".local/share/strixd/strixd.db"))
}

/// Environment-derived store database path (same precedence as
/// [`data_db_path_from`]).
#[must_use]
pub fn env_data_db_path() -> Option<PathBuf> {
    data_db_path_from(
        std::env::var_os("STATE_DIRECTORY").as_ref(),
        std::env::var_os("XDG_DATA_HOME").as_ref(),
        std::env::var_os("HOME").as_ref(),
    )
}

async fn schema_check(data_db_path: Option<&PathBuf>) -> DoctorCheck {
    let embedded = strixd_store::schema_version();
    let floor = strixd_store::MIN_SCHEMA_VERSION;
    match data_db_path {
        Some(db_path) => match strixd_store::applied_schema_version_at(db_path).await {
            Ok(applied) => DoctorCheck::schema_version(applied, embedded, floor),
            Err(error) => DoctorCheck::schema_version_unreadable(
                format!("{}: {error}", db_path.display()),
                embedded,
                floor,
            ),
        },
        None => DoctorCheck::schema_version_unreadable(
            "no data directory resolvable: STATE_DIRECTORY, XDG_DATA_HOME and \
             HOME are all unset or empty (serve refuses this environment)"
                .to_string(),
            embedded,
            floor,
        ),
    }
}

/// Builds the complete doctor report shared by CLI and API.
///
/// Appends, in order: optional `config` error, `schema_version`,
/// `context_envelope`, `permissions` — the exact CLI-appended check
/// sequence.
pub async fn assemble_doctor_report(request: DoctorRequest) -> DoctorReport {
    let DoctorRequest {
        roots,
        config,
        config_error,
        paths,
        path_dirs,
    } = request;
    let mut report = strixd_sysfs::doctor(
        &roots.sys,
        &roots.dev,
        &roots.opt,
        &roots.proc_status,
        &roots.group,
        &path_dirs,
        config.tier_store.nvme_tier_dir.as_deref(),
    );
    if let Some(detail) = config_error {
        report.checks.push(DoctorCheck::config_error(format!(
            "invalid config (using defaults): {detail}"
        )));
        report.ok = false;
    }
    let db_path = paths.data_db_path.or_else(env_data_db_path);
    let schema = schema_check(db_path.as_ref()).await;
    if matches!(schema.status, DoctorStatus::Fail) {
        report.ok = false;
    }
    report.checks.push(schema);
    let live_pool = HostMemoryReader::live().read().live_pool_bytes();
    let envelope = config.memory_budget.allocatable_capped(live_pool);
    let (worst_detail, checked) = match &config.catalog_path {
        Some(path) => match RecipeCatalog::load_from_path(path) {
            Ok(catalog) => (
                strixd_core::worst_context_advisory(&catalog.recipes, &catalog.tunes, envelope)
                    .map(|(recipe_id, advisory)| format!("{recipe_id}: {}", advisory.reason())),
                true,
            ),
            Err(_) => (None, false),
        },
        None => (None, false),
    };
    report.checks.push(DoctorCheck::context_envelope(
        worst_detail,
        checked,
        envelope,
    ));
    let identity = strixd_sysfs::PermIdentity::resolve(&paths.passwd, &paths.dynamic_uid_dir);
    let permissions = strixd_sysfs::audit_permissions(&paths.audit_root, &identity);
    report
        .checks
        .push(strixd_sysfs::permission_check(&permissions));
    report
}
