use std::collections::HashSet;
use std::fs;
use std::net::SocketAddr;
use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Schema identifier stamped on every `runners.json` manifest.
pub const RUNNERS_SCHEMA: &str = "strixd.runners.v1";

/// Schema identifier stamped on every `Recipe` (`TOML`) file.
pub const RECIPE_SCHEMA: &str = "strixd.recipe.v1";

/// Schema identifier stamped on a compiled recipe catalog
/// (`dist/catalog.json` in the sibling `strixd-recipes` repo).
pub const CATALOG_SCHEMA: &str = "strixd.catalog.v1";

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

impl Engine {
    /// Kebab-case name used in `runners.json` and `strixd.recipe.v1` files.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Libosmos => "libosmos",
            Self::ProjectMaya => "project-maya",
            Self::Gufo => "gufo",
            Self::CrucibleStrixHalo => "crucible-strix-halo",
            Self::LlamaCpp => "llama-cpp",
        }
    }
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
#[serde(deny_unknown_fields)]
pub struct TierStore {
    #[serde(default = "default_model_dir")]
    pub model_dir: PathBuf,
    #[serde(default)]
    pub nvme_tier_dir: Option<PathBuf>,
}

fn default_model_dir() -> PathBuf {
    PathBuf::from(".local/share/strixd/models")
}

/// Unified-RAM ceiling governing concurrent `Slot` lifecycle.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MemoryBudget {
    #[serde(default = "default_max_bytes")]
    pub max_bytes: u64,
    #[serde(default = "default_reserve_bytes")]
    pub reserve_bytes: u64,
}

const fn default_max_bytes() -> u64 {
    110 * 1024 * 1024 * 1024
}

const fn default_reserve_bytes() -> u64 {
    8 * 1024 * 1024 * 1024
}

const fn default_memory_budget() -> MemoryBudget {
    MemoryBudget {
        max_bytes: default_max_bytes(),
        reserve_bytes: default_reserve_bytes(),
    }
}

impl MemoryBudget {
    /// Available unified-RAM bytes for active `Slots` after system reserve.
    #[must_use]
    pub const fn allocatable_bytes(self) -> u64 {
        self.max_bytes.saturating_sub(self.reserve_bytes)
    }
}

fn default_bind_addr() -> String {
    "127.0.0.1:8080".to_string()
}

fn default_tier_store() -> TierStore {
    TierStore {
        model_dir: default_model_dir(),
        nvme_tier_dir: None,
    }
}

/// Declarative daemon configuration (`~/.config/strixd/config.toml`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StrixdConfig {
    #[serde(default = "default_bind_addr")]
    pub bind_addr: String,
    #[serde(default)]
    pub default_channel: Channel,
    #[serde(default)]
    pub execution_mode: ExecutionMode,
    /// Path to a compiled recipe catalog (`strixd.catalog.v1` JSON
    /// file, or a directory containing `catalog.json`). `None`
    /// keeps the historical empty-catalog boot. A configured path
    /// that is missing or invalid is a boot error, never a silent
    /// fallback to an empty catalog.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub catalog_path: Option<PathBuf>,
    /// `OCI` image for `ExecutionMode::Container` `Slot` launches.
    /// Required when `execution_mode = "container"`: `serve`
    /// refuses to boot without it (fail-loud) instead of failing
    /// every load per-Route. The `runners.json` manifest carries
    /// no image field (`RunnerRelease` is version/url/sha256), so
    /// the operator names the image here. Ignored in native mode.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub container_image: Option<String>,
    #[serde(default = "default_memory_budget")]
    pub memory_budget: MemoryBudget,
    #[serde(default = "default_tier_store")]
    pub tier_store: TierStore,
}

impl Default for StrixdConfig {
    fn default() -> Self {
        Self {
            bind_addr: default_bind_addr(),
            default_channel: Channel::Nightly,
            execution_mode: ExecutionMode::Native,
            catalog_path: None,
            container_image: None,
            memory_budget: default_memory_budget(),
            tier_store: default_tier_store(),
        }
    }
}

#[derive(Debug, Error)]
pub enum CoreError {
    #[error("failed to parse strixd config: {0}")]
    ConfigParse(#[from] toml::de::Error),
    #[error("failed to parse recipe: {0}")]
    RecipeParse(toml::de::Error),
    #[error("failed to parse runners manifest: {0}")]
    RunnerParse(#[from] serde_json::Error),
    #[error("failed to read strixd config at {path}: {source}")]
    ConfigIo {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("failed to read recipe catalog at {path}: {source}")]
    CatalogIo {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("failed to parse recipe catalog: {0}")]
    CatalogParse(String),
    #[error("invalid config path: {0}")]
    InvalidPath(PathBuf),
    #[error("validation failed: {0}")]
    Validation(String),
}

fn validation(message: String) -> CoreError {
    CoreError::Validation(message)
}

fn is_blank_or_whitespace(value: &str) -> bool {
    value.is_empty() || value.chars().any(char::is_whitespace)
}

fn is_sha256_hex(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn is_sha256_hex_ci(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// Checks whether `value` is a valid Hub `revision` name.
///
/// Mirrors `$defs/revision` in `recipe.schema.json` and `_valid_revision` in
/// the sibling `validate-recipes.py`: `ASCII` grammar of one or more
/// slash-separated components, each starting with an alphanumeric and
/// continuing with alphanumerics, `.`, `_` or `-`; rejects empty values,
/// whitespace or control characters, `..`, a trailing `.`, and a trailing
/// `.lock`.
fn is_valid_revision(value: &str) -> bool {
    // Byte suffix, not a path extension: the schema bans exactly lowercase
    // `.lock` at the end (`x.LOCK` stays valid), unlike file extensions.
    if value.is_empty()
        || value.contains("..")
        || value.ends_with('.')
        || value.as_bytes().ends_with(b".lock")
    {
        return false;
    }
    if value.chars().any(|ch| {
        ch.is_whitespace() || u32::from(ch) < 32 || u32::from(ch) == 127 || !ch.is_ascii()
    }) {
        return false;
    }
    value.split('/').all(|component| {
        let mut bytes = component.bytes();
        matches!(bytes.next(), Some(byte) if byte.is_ascii_alphanumeric())
            && bytes.all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
    })
}

fn is_valid_https_url(value: &str) -> bool {
    let Some(rest) = value.strip_prefix("https://") else {
        return false;
    };
    if rest.is_empty() || value.chars().any(char::is_whitespace) {
        return false;
    }
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    let host = if let Some(after_bracket) = authority.strip_prefix('[') {
        after_bracket.split(']').next().unwrap_or_default()
    } else {
        authority.split(':').next().unwrap_or_default()
    };
    !host.is_empty()
}

fn is_valid_upstream_repo(value: &str) -> bool {
    if is_blank_or_whitespace(value) {
        return false;
    }
    let mut parts = value.split('/');
    matches!(
        (parts.next(), parts.next(), parts.next()),
        (Some(owner), Some(repo), None) if !owner.is_empty() && !repo.is_empty()
    )
}

fn normalize_path(path: &Path) -> PathBuf {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            other => normalized.push(other.as_os_str()),
        }
    }
    if normalized.as_os_str().is_empty() && !path.as_os_str().is_empty() {
        normalized.push(Component::CurDir.as_os_str());
    }
    normalized
}

fn has_parent_component(path: &Path) -> bool {
    path.components()
        .any(|component| matches!(component, Component::ParentDir))
}

fn validate_tier_dir(path: &Path, field: &str) -> Result<(), CoreError> {
    if path.as_os_str().is_empty() {
        return Err(validation(format!("{field} must not be empty")));
    }
    if has_parent_component(path) {
        return Err(validation(format!(
            "{field} must not contain a `..` component: {}",
            path.display()
        )));
    }
    Ok(())
}

impl StrixdConfig {
    /// Parses `TOML` config text and validates every field.
    pub fn from_toml(raw: &str) -> Result<Self, CoreError> {
        let config: Self = toml::from_str(raw)?;
        config.validate()?;
        Ok(config)
    }

    /// Loads config from `path`, falling back to defaults when the file does
    /// not exist. An existing but unreadable, unparseable, or invalid file is
    /// an error rather than a silent fallback to defaults.
    pub fn load_or_default(path: &Path) -> Result<Self, CoreError> {
        if path.as_os_str().is_empty() {
            return Err(CoreError::InvalidPath(path.to_path_buf()));
        }
        let metadata = match fs::metadata(path) {
            Ok(metadata) => metadata,
            Err(source) if source.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Self::default());
            }
            Err(source) => {
                return Err(CoreError::ConfigIo {
                    path: path.to_path_buf(),
                    source,
                });
            }
        };
        if !metadata.is_file() {
            return Err(validation(format!(
                "config path is not a file: {}",
                path.display()
            )));
        }
        let raw = fs::read_to_string(path).map_err(|source| CoreError::ConfigIo {
            path: path.to_path_buf(),
            source,
        })?;
        Self::from_toml(&raw)
    }

    /// Checks the invariants a loaded config must satisfy before use.
    pub fn validate(&self) -> Result<(), CoreError> {
        if self.bind_addr.parse::<SocketAddr>().is_err() {
            return Err(validation(format!(
                "bind_addr is not a valid socket address: {}",
                self.bind_addr
            )));
        }
        if self.memory_budget.max_bytes == 0 {
            return Err(validation(
                "memory_budget.max_bytes must be greater than 0".to_string(),
            ));
        }
        if self.memory_budget.reserve_bytes >= self.memory_budget.max_bytes {
            return Err(validation(
                "memory_budget.reserve_bytes must be less than max_bytes".to_string(),
            ));
        }
        if let Some(catalog_path) = &self.catalog_path {
            validate_tier_dir(catalog_path, "catalog_path")?;
        }
        // Container mode without an image can only fail later,
        // per-Route, with an adapter error — refuse the config at
        // validation so boot fails loud (finding: CodeRabbit #93).
        if self.execution_mode == ExecutionMode::Container {
            let image_ok = self.container_image.as_deref().is_some_and(|image| {
                !image.trim().is_empty() && !image.chars().any(char::is_whitespace)
            });
            if !image_ok {
                return Err(validation(
                    "execution_mode = \"container\" requires a non-empty container_image \
                     (runners.json carries no image field; name the OCI image in config)"
                        .to_string(),
                ));
            }
        }
        validate_tier_dir(&self.tier_store.model_dir, "tier_store.model_dir")?;
        if let Some(nvme_tier_dir) = &self.tier_store.nvme_tier_dir {
            validate_tier_dir(nvme_tier_dir, "tier_store.nvme_tier_dir")?;
            if normalize_path(nvme_tier_dir) == normalize_path(&self.tier_store.model_dir) {
                return Err(validation(
                    "tier_store.nvme_tier_dir must differ from tier_store.model_dir".to_string(),
                ));
            }
        }
        Ok(())
    }
}

/// One populated `Channel` entry in `runners.json`. Entries are `null` in
/// the registry until a `Runner` build is published to that `Channel`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct RunnerRelease {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
}

impl RunnerRelease {
    fn validate(&self, context: &str) -> Result<(), CoreError> {
        if let Some(version) = &self.version
            && is_blank_or_whitespace(version)
        {
            return Err(validation(format!(
                "{context}.version must be a non-empty string without whitespace"
            )));
        }
        if let Some(url) = &self.url
            && !is_valid_https_url(url)
        {
            return Err(validation(format!(
                "{context}.url must be an `https://` URL: {url}"
            )));
        }
        if let Some(sha256) = &self.sha256
            && !is_sha256_hex(sha256)
        {
            return Err(validation(format!(
                "{context}.sha256 must be 64 lowercase hex characters"
            )));
        }
        Ok(())
    }
}

/// The `nightly` and `verified` promotion tiers of one registry entry.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct RunnerChannels {
    #[serde(default)]
    pub nightly: Option<RunnerRelease>,
    #[serde(default)]
    pub verified: Option<RunnerRelease>,
}

impl RunnerChannels {
    fn validate(&self, context: &str) -> Result<(), CoreError> {
        if let Some(release) = &self.nightly {
            release.validate(&format!("{context}.channels.nightly"))?;
        }
        if let Some(release) = &self.verified {
            release.validate(&format!("{context}.channels.verified"))?;
        }
        Ok(())
    }
}

/// Shared `ROCm` nightly base described at the top of `runners.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RocmBase {
    pub target: String,
    pub source_index: String,
    #[serde(default)]
    pub channels: RunnerChannels,
}

/// One `Runner` entry in `runners.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunnerEntry {
    pub id: String,
    pub engine: Engine,
    pub upstream_repo: String,
    pub configuration: String,
    pub recipe_dir: PathBuf,
    #[serde(default)]
    pub channels: RunnerChannels,
}

/// Parsed `strixd.runners.v1` registry manifest (`runners.json`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunnerManifest {
    pub schema: String,
    pub rocm_base: RocmBase,
    pub runners: Vec<RunnerEntry>,
}

impl RunnerManifest {
    /// Parses `runners.json` text and validates every entry.
    pub fn from_json(raw: &str) -> Result<Self, CoreError> {
        let manifest: Self = serde_json::from_str(raw)?;
        manifest.validate()?;
        Ok(manifest)
    }

    /// Checks the invariants a runner manifest must satisfy before use.
    pub fn validate(&self) -> Result<(), CoreError> {
        if self.schema != RUNNERS_SCHEMA {
            return Err(validation(format!(
                "runners schema must be `{RUNNERS_SCHEMA}`: {}",
                self.schema
            )));
        }
        if is_blank_or_whitespace(&self.rocm_base.target) {
            return Err(validation(
                "rocm_base.target must be a non-empty string without whitespace".to_string(),
            ));
        }
        if !is_valid_https_url(&self.rocm_base.source_index) {
            return Err(validation(format!(
                "rocm_base.source_index must be an `https://` URL: {}",
                self.rocm_base.source_index
            )));
        }
        self.rocm_base.channels.validate("rocm_base")?;
        if self.runners.is_empty() {
            return Err(validation("runners must not be empty".to_string()));
        }
        let mut seen_ids: HashSet<&str> = HashSet::new();
        for entry in &self.runners {
            let context = format!("runners[{}]", entry.id);
            if is_blank_or_whitespace(&entry.id) {
                return Err(validation(
                    "runner id must be a non-empty string without whitespace".to_string(),
                ));
            }
            if !seen_ids.insert(entry.id.as_str()) {
                return Err(validation(format!("duplicate runner id: {}", entry.id)));
            }
            if !is_valid_upstream_repo(&entry.upstream_repo) {
                return Err(validation(format!(
                    "{context}.upstream_repo must have `owner/repo` shape: {}",
                    entry.upstream_repo
                )));
            }
            if is_blank_or_whitespace(&entry.configuration) {
                return Err(validation(format!(
                    "{context}.configuration must be a non-empty string without whitespace"
                )));
            }
            if entry.recipe_dir.as_os_str().is_empty()
                || entry.recipe_dir.is_absolute()
                || has_parent_component(&entry.recipe_dir)
            {
                return Err(validation(format!(
                    "{context}.recipe_dir must be a relative path without a `..` component: {}",
                    entry.recipe_dir.display()
                )));
            }
            entry.channels.validate(&context)?;
        }
        Ok(())
    }
}

/// Which half of the `Tier Store` a `Recipe` artifact lives in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ArtifactTier {
    ModelDir,
    NvmeTierDir,
}

/// One weights, overlay, drafter, encoder, or offload artifact of a `Recipe`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RecipeArtifact {
    pub kind: String,
    pub tier: ArtifactTier,
    pub source: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
}

/// Optional overlay, drafter, or vision encoder component of a `Recipe`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RecipeComponent {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tier: Option<ArtifactTier>,
    pub source: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
}

impl RecipeComponent {
    fn validate(&self, context: &str) -> Result<(), CoreError> {
        if is_blank_or_whitespace(&self.source) || self.source.contains("..") {
            return Err(validation(format!(
                "{context}.source must be a non-empty string without whitespace or `..`: {}",
                self.source
            )));
        }
        if let Some(sha256) = &self.sha256
            && !is_sha256_hex_ci(sha256)
        {
            return Err(validation(format!(
                "{context}.sha256 must be 64 hex characters"
            )));
        }
        if let Some(revision) = &self.revision
            && !is_valid_revision(revision)
        {
            return Err(validation(format!(
                "{context}.revision must be a valid Hub revision name"
            )));
        }
        Ok(())
    }
}

/// Expected unified-RAM footprint of a `Recipe`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RecipeMemory {
    pub estimated_ram_gib: f64,
    pub min_host_ram_gib: u64,
    /// Optional context length in tokens the `estimated_ram_gib`
    /// footprint was budgeted at (KV headroom included). Advisory
    /// only: never clamps `context_length`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_assumption: Option<u64>,
}

/// Launch flags handed to the `Engine` serving a `Recipe`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RecipeLaunch {
    #[serde(default)]
    pub extra_args: Vec<String>,
}

/// Declarative model definition binding weights to an `Engine`
/// (`strixd.recipe.v1`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Recipe {
    pub schema: String,
    pub id: String,
    pub name: String,
    pub engine: Engine,
    pub context_length: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    pub memory: RecipeMemory,
    #[serde(default)]
    pub launch: RecipeLaunch,
    pub artifacts: Vec<RecipeArtifact>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub overlays: Vec<RecipeComponent>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub drafter: Option<RecipeComponent>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vision: Option<RecipeComponent>,
}

impl Recipe {
    /// Parses `strixd.recipe.v1` `TOML` text and validates every field.
    pub fn from_toml(raw: &str) -> Result<Self, CoreError> {
        let recipe: Self = toml::from_str(raw).map_err(CoreError::RecipeParse)?;
        recipe.validate()?;
        Ok(recipe)
    }

    /// Checks the invariants a `Recipe` must satisfy before it can load.
    pub fn validate(&self) -> Result<(), CoreError> {
        if self.schema != RECIPE_SCHEMA {
            return Err(validation(format!(
                "recipe schema must be `{RECIPE_SCHEMA}`: {}",
                self.schema
            )));
        }
        if is_blank_or_whitespace(&self.id) || self.id.starts_with('/') {
            return Err(validation(format!(
                "recipe id must be a non-empty string without whitespace: {}",
                self.id
            )));
        }
        if self.name.is_empty() {
            return Err(validation("recipe name must not be empty".to_string()));
        }
        if self.context_length == 0 {
            return Err(validation(
                "recipe context_length must be greater than 0".to_string(),
            ));
        }
        if !self.memory.estimated_ram_gib.is_finite() || self.memory.estimated_ram_gib <= 0.0 {
            return Err(validation(
                "recipe memory.estimated_ram_gib must be a positive finite number".to_string(),
            ));
        }
        if self.memory.min_host_ram_gib == 0 {
            return Err(validation(
                "recipe memory.min_host_ram_gib must be greater than 0".to_string(),
            ));
        }
        if self.memory.context_assumption == Some(0) {
            return Err(validation(
                "recipe memory.context_assumption must be greater than 0".to_string(),
            ));
        }
        for arg in &self.launch.extra_args {
            if arg.is_empty() {
                return Err(validation(format!(
                    "recipe {} launch.extra_args must not contain empty strings",
                    self.id
                )));
            }
        }
        if let Some(sha256) = &self.sha256
            && !is_sha256_hex_ci(sha256)
        {
            return Err(validation(format!(
                "recipe {} sha256 must be 64 hex characters",
                self.id
            )));
        }
        if let Some(revision) = &self.revision
            && !is_valid_revision(revision)
        {
            return Err(validation(
                "recipe revision must be a valid Hub revision name".to_string(),
            ));
        }
        if self.artifacts.is_empty() {
            return Err(validation("recipe artifacts must not be empty".to_string()));
        }
        for (index, artifact) in self.artifacts.iter().enumerate() {
            let context = format!("recipe artifacts[{index}]");
            if is_blank_or_whitespace(&artifact.kind) {
                return Err(validation(format!(
                    "{context}.kind must be a non-empty string without whitespace"
                )));
            }
            if is_blank_or_whitespace(&artifact.source) || artifact.source.contains("..") {
                return Err(validation(format!(
                    "{context}.source must be a non-empty string without whitespace or `..`: {}",
                    artifact.source
                )));
            }
            if let Some(sha256) = &artifact.sha256
                && !is_sha256_hex_ci(sha256)
            {
                return Err(validation(format!(
                    "{context}.sha256 must be 64 hex characters"
                )));
            }
            if let Some(revision) = &artifact.revision
                && !is_valid_revision(revision)
            {
                return Err(validation(format!(
                    "{context}.revision must be a valid Hub revision name"
                )));
            }
        }
        for (index, overlay) in self.overlays.iter().enumerate() {
            overlay.validate(&format!("recipe overlays[{index}]"))?;
        }
        if let Some(drafter) = &self.drafter {
            drafter.validate("recipe drafter")?;
        }
        if let Some(vision) = &self.vision {
            vision.validate("recipe vision")?;
        }
        Ok(())
    }
}

/// Compiled recipe catalog (`strixd.catalog.v1`): the `JSON`
/// document the sibling `strixd-recipes` repo builds from its
/// `TOML` recipes (`scripts/build-catalog.py`). It carries
/// `Recipe`s only — no `Route`s and no model paths; `Route`s are
/// persisted in the `SQLite` store (migration `0002`) and model
/// paths are derived from each `Recipe`'s primary artifact inside
/// the configured `Tier Store` at boot.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RecipeCatalog {
    pub schema: String,
    #[serde(default)]
    pub recipes: Vec<Recipe>,
}

impl RecipeCatalog {
    /// Parses `strixd.catalog.v1` `JSON` text and validates every
    /// entry (schema, duplicate ids, per-`Recipe` invariants).
    pub fn from_json(raw: &str) -> Result<Self, CoreError> {
        let catalog: Self = serde_json::from_str(raw)
            .map_err(|error| CoreError::CatalogParse(error.to_string()))?;
        catalog.validate()?;
        Ok(catalog)
    }

    /// Loads a catalog from `path`: a `catalog.json` file, or a
    /// directory containing `catalog.json` (the sibling recipes
    /// repo `dist/` layout). A missing or unreadable path is an
    /// error — a configured catalog must never degrade silently
    /// to an empty one.
    pub fn load_from_path(path: &Path) -> Result<Self, CoreError> {
        if path.as_os_str().is_empty() {
            return Err(CoreError::InvalidPath(path.to_path_buf()));
        }
        let metadata = fs::metadata(path).map_err(|source| CoreError::CatalogIo {
            path: path.to_path_buf(),
            source,
        })?;
        let file = if metadata.is_dir() {
            path.join("catalog.json")
        } else if metadata.is_file() {
            path.to_path_buf()
        } else {
            return Err(validation(format!(
                "catalog path is neither a file nor a directory: {}",
                path.display()
            )));
        };
        let raw = fs::read_to_string(&file).map_err(|source| CoreError::CatalogIo {
            path: file.clone(),
            source,
        })?;
        Self::from_json(&raw)
    }

    /// Checks the invariants a recipe catalog must satisfy.
    pub fn validate(&self) -> Result<(), CoreError> {
        if self.schema != CATALOG_SCHEMA {
            return Err(validation(format!(
                "catalog schema must be `{CATALOG_SCHEMA}`: {}",
                self.schema
            )));
        }
        if self.recipes.is_empty() {
            return Err(validation("catalog recipes must not be empty".to_string()));
        }
        let mut seen_ids: HashSet<&str> = HashSet::new();
        for recipe in &self.recipes {
            recipe.validate()?;
            if !seen_ids.insert(recipe.id.as_str()) {
                return Err(validation(format!(
                    "duplicate recipe id in catalog: {}",
                    recipe.id
                )));
            }
        }
        Ok(())
    }
}

/// Lifecycle state of a supervised `Slot`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SlotState {
    #[default]
    Pending,
    Starting,
    Running,
    Stopping,
    Stopped,
    Failed,
}

impl SlotState {
    /// `snake_case` name used in persisted `Slot` rows.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Starting => "starting",
            Self::Running => "running",
            Self::Stopping => "stopping",
            Self::Stopped => "stopped",
            Self::Failed => "failed",
        }
    }
}

/// A live, supervised `Engine` process or container serving a loaded
/// `Recipe`. Timestamps are Unix epoch milliseconds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Slot {
    pub id: String,
    pub recipe_id: String,
    pub engine: Engine,
    #[serde(default)]
    pub state: SlotState,
    #[serde(default)]
    pub pinned: bool,
    pub estimated_ram_bytes: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    pub last_used_at_unix_ms: i64,
}

impl Slot {
    /// Checks the invariants a `Slot` record must satisfy.
    pub fn validate(&self) -> Result<(), CoreError> {
        if is_blank_or_whitespace(&self.id) {
            return Err(validation(
                "slot id must be a non-empty string without whitespace".to_string(),
            ));
        }
        if is_blank_or_whitespace(&self.recipe_id) {
            return Err(validation(format!(
                "slot {} recipe_id must be a non-empty string without whitespace",
                self.id
            )));
        }
        if self.estimated_ram_bytes == 0 {
            return Err(validation(format!(
                "slot {} estimated_ram_bytes must be greater than 0",
                self.id
            )));
        }
        if self.pid == Some(0) {
            return Err(validation(format!("slot {} pid must not be 0", self.id)));
        }
        if self.last_used_at_unix_ms < 0 {
            return Err(validation(format!(
                "slot {} last_used_at_unix_ms must not be negative",
                self.id
            )));
        }
        Ok(())
    }
}

/// A stable API model alias on the `/v1/*` gateway mapping to one or more
/// `Recipes`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Route {
    pub alias: String,
    pub recipe_ids: Vec<String>,
}

impl Route {
    /// Checks the invariants a `Route` must satisfy before it can serve.
    pub fn validate(&self) -> Result<(), CoreError> {
        if is_blank_or_whitespace(&self.alias) {
            return Err(validation(
                "route alias must be a non-empty string without whitespace".to_string(),
            ));
        }
        if self.recipe_ids.is_empty() {
            return Err(validation(format!(
                "route {} must reference at least one recipe",
                self.alias
            )));
        }
        let mut seen: HashSet<&str> = HashSet::new();
        for recipe_id in &self.recipe_ids {
            if is_blank_or_whitespace(recipe_id) {
                return Err(validation(format!(
                    "route {} recipe ids must be non-empty strings without whitespace",
                    self.alias
                )));
            }
            if !seen.insert(recipe_id.as_str()) {
                return Err(validation(format!(
                    "route {} has duplicate recipe id: {recipe_id}",
                    self.alias
                )));
            }
        }
        Ok(())
    }
}

/// One managed bearer credential for the `/v1/*` gateway. `key_hash` is the
/// lowercase hex `SHA-256` digest of the bearer key, never the plaintext.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApiKeyConfig {
    pub id: String,
    #[serde(default)]
    pub label: String,
    pub key_hash: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_at_unix_ms: Option<i64>,
    #[serde(default)]
    pub disabled: bool,
}

impl ApiKeyConfig {
    /// Checks the invariants an API key record must satisfy.
    pub fn validate(&self) -> Result<(), CoreError> {
        if is_blank_or_whitespace(&self.id) {
            return Err(validation(
                "api key id must be a non-empty string without whitespace".to_string(),
            ));
        }
        if !is_sha256_hex(&self.key_hash) {
            return Err(validation(format!(
                "api key {} key_hash must be 64 lowercase hex characters",
                self.id
            )));
        }
        if self
            .created_at_unix_ms
            .is_some_and(|created_at| created_at < 0)
        {
            return Err(validation(format!(
                "api key {} created_at_unix_ms must not be negative",
                self.id
            )));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const VALID_CONFIG_TOML: &str = r#"
bind_addr = "127.0.0.1:9090"
default_channel = "verified"
execution_mode = "container"
catalog_path = "/opt/strixd/catalog.json"
container_image = "ghcr.io/example/strixd-runner:test"

[memory_budget]
max_bytes = 137438953472
reserve_bytes = 8589934592

[tier_store]
model_dir = "/opt/strixd/models"
nvme_tier_dir = "/opt/strixd/nvme-tier"
"#;

    const LIBOSMOS_RECIPE_TOML: &str = r#"
schema = "strixd.recipe.v1"
id = "libosmos/muse-glimmer-1.5"
name = "Meta Muse-Glimmer-1.5-30B (libosmos)"
engine = "libosmos"
context_length = 1048576

[memory]
estimated_ram_gib = 23.1
min_host_ram_gib = 32

[launch]
extra_args = ["--dflash2"]

[[artifacts]]
kind = "weights"
tier = "model_dir"
source = "hf://mrsirg97-rgb/osmos-packs/muse-glimmer-1.5"
"#;

    const CRUCIBLE_RECIPE_TOML: &str = r#"
schema = "strixd.recipe.v1"
id = "crucible-strix-halo/qwen4-exl3"
name = "Qwen4 EXL3 (crucible-strix-halo)"
engine = "crucible-strix-halo"
context_length = 262144

[memory]
estimated_ram_gib = 28.0
min_host_ram_gib = 64

[launch]
extra_args = ["--speculative"]

[[artifacts]]
kind = "weights"
tier = "model_dir"
source = "hf://jaedync/qwen4-exl3"

[[artifacts]]
kind = "kv-pool"
tier = "nvme_tier_dir"
source = "local://crucible-kv/qwen4-exl3"
"#;

    const RUNNERS_JSON: &str = r#"{
  "schema": "strixd.runners.v1",
  "rocm_base": {
    "target": "gfx1151",
    "source_index": "https://nightly.repo.amd.com/rocm/core/tarball/",
    "channels": {"nightly": null, "verified": null}
  },
  "runners": [
    {
      "id": "libosmos-rocm-gfx1151",
      "engine": "libosmos",
      "upstream_repo": "mrsirg97-rgb/libosmos",
      "configuration": "rocm-gfx1151",
      "recipe_dir": "runners/libosmos",
      "channels": {"nightly": null, "verified": null}
    },
    {
      "id": "project-maya-vulkan",
      "engine": "project-maya",
      "upstream_repo": "mw00/project-maya",
      "configuration": "vulkan",
      "recipe_dir": "runners/project-maya",
      "channels": {"nightly": null, "verified": null}
    }
  ]
}"#;

    fn sample_sha256() -> String {
        "0123456789abcdef".repeat(4)
    }

    fn recipe_toml_with_all_revisions() -> String {
        r#"
schema = "strixd.recipe.v1"
id = "libosmos/muse-glimmer-1.5"
name = "Meta Muse-Glimmer-1.5-30B (libosmos)"
engine = "libosmos"
context_length = 1048576
revision = "4.05bpw_h6_ng6"

[memory]
estimated_ram_gib = 23.1
min_host_ram_gib = 32

[drafter]
tier = "model_dir"
source = "hf://mrsirg97-rgb/osmos-packs/dflash2"
revision = "drafter_v2"

[vision]
source = "hf://mrsirg97-rgb/osmos-packs/vit"
revision = "vision.2026"

[[overlays]]
tier = "model_dir"
source = "hf://mrsirg97-rgb/osmos-packs/q5k-dense"
revision = "overlay-1"

[[artifacts]]
kind = "weights"
tier = "model_dir"
source = "hf://mrsirg97-rgb/osmos-packs/muse-glimmer-1.5"
revision = "art/1.0"
"#
        .to_string()
    }

    fn unique_temp_dir(label: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |duration| duration.as_nanos());
        let dir = std::env::temp_dir().join(format!(
            "strixd-core-test-{label}-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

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
        assert_eq!(cfg.catalog_path, None);
    }

    #[test]
    fn config_parses_valid_toml() {
        let cfg = StrixdConfig::from_toml(VALID_CONFIG_TOML).expect("valid config");
        assert_eq!(cfg.bind_addr, "127.0.0.1:9090");
        assert_eq!(cfg.default_channel, Channel::Verified);
        assert_eq!(cfg.execution_mode, ExecutionMode::Container);
        assert_eq!(
            cfg.container_image.as_deref(),
            Some("ghcr.io/example/strixd-runner:test")
        );
        assert_eq!(
            cfg.catalog_path,
            Some(PathBuf::from("/opt/strixd/catalog.json"))
        );
        assert_eq!(cfg.memory_budget.allocatable_bytes(), 128_849_018_880);
        assert_eq!(
            cfg.tier_store.nvme_tier_dir,
            Some(PathBuf::from("/opt/strixd/nvme-tier"))
        );
    }

    #[test]
    fn config_rejects_container_mode_without_image() {
        // Regression (CodeRabbit #93 finding 1): container mode
        // with no image source must fail validation (boot-loud),
        // never degrade to per-Route 503s. Native stays lenient.
        let missing = VALID_CONFIG_TOML.replace(
            "container_image = \"ghcr.io/example/strixd-runner:test\"\n",
            "",
        );
        let err =
            StrixdConfig::from_toml(&missing).expect_err("container mode without image must fail");
        assert!(
            err.to_string().contains("container_image"),
            "error must name the missing key: {err}"
        );

        let blank = VALID_CONFIG_TOML.replace("ghcr.io/example/strixd-runner:test", "  ");
        assert!(StrixdConfig::from_toml(&blank).is_err());

        let native_ok = missing.replace(
            "execution_mode = \"container\"",
            "execution_mode = \"native\"",
        );
        assert!(
            StrixdConfig::from_toml(&native_ok).is_ok(),
            "native mode needs no image"
        );
    }

    #[test]
    fn config_rejects_invalid_bind_addr() {
        let raw = VALID_CONFIG_TOML.replace("127.0.0.1:9090", "not-an-address");
        assert!(StrixdConfig::from_toml(&raw).is_err());
    }

    #[test]
    fn config_rejects_reserve_not_less_than_max() {
        let raw = VALID_CONFIG_TOML.replace("8589934592", "137438953472");
        assert!(StrixdConfig::from_toml(&raw).is_err());
    }

    #[test]
    fn config_rejects_parent_dir_model_path() {
        let raw = VALID_CONFIG_TOML.replace("/opt/strixd/models", "models/../../etc/models");
        assert!(StrixdConfig::from_toml(&raw).is_err());
    }

    #[test]
    fn config_rejects_unknown_field() {
        let raw = format!("{VALID_CONFIG_TOML}\nunknown_key = true\n");
        assert!(StrixdConfig::from_toml(&raw).is_err());
    }

    #[test]
    fn config_load_or_default_missing_file_returns_default() {
        let dir = unique_temp_dir("missing");
        let missing = dir.join("does-not-exist.toml");
        let cfg = StrixdConfig::load_or_default(&missing).expect("missing file defaults");
        assert_eq!(cfg, StrixdConfig::default());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn config_load_or_default_reads_existing_file() {
        let dir = unique_temp_dir("load-valid");
        let path = dir.join("config.toml");
        fs::write(&path, VALID_CONFIG_TOML).expect("write config");
        let cfg = StrixdConfig::load_or_default(&path).expect("load valid config");
        assert_eq!(cfg.bind_addr, "127.0.0.1:9090");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn config_load_or_default_rejects_corrupt_file() {
        let dir = unique_temp_dir("load-corrupt");
        let path = dir.join("config.toml");
        fs::write(&path, "bind_addr = [\n").expect("write corrupt config");
        assert!(StrixdConfig::load_or_default(&path).is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn config_load_or_default_rejects_empty_and_directory_paths() {
        assert!(matches!(
            StrixdConfig::load_or_default(Path::new("")),
            Err(CoreError::InvalidPath(_))
        ));
        assert!(StrixdConfig::load_or_default(&std::env::temp_dir()).is_err());
    }

    #[test]
    fn recipe_parses_libosmos_fixture() {
        let recipe = Recipe::from_toml(LIBOSMOS_RECIPE_TOML).expect("valid recipe");
        assert_eq!(recipe.engine, Engine::Libosmos);
        assert_eq!(recipe.engine.as_str(), "libosmos");
        assert_eq!(recipe.context_length, 1_048_576);
        assert_eq!(recipe.artifacts.len(), 1);
        assert_eq!(recipe.artifacts[0].tier, ArtifactTier::ModelDir);
        assert_eq!(recipe.launch.extra_args, ["--dflash2"]);
    }

    #[test]
    fn recipe_parses_nvme_tier_artifacts() {
        let recipe = Recipe::from_toml(CRUCIBLE_RECIPE_TOML).expect("valid recipe");
        assert_eq!(recipe.engine, Engine::CrucibleStrixHalo);
        assert_eq!(recipe.artifacts.len(), 2);
        assert_eq!(recipe.artifacts[1].kind, "kv-pool");
        assert_eq!(recipe.artifacts[1].tier, ArtifactTier::NvmeTierDir);
    }

    #[test]
    fn recipe_rejects_wrong_schema() {
        let raw = LIBOSMOS_RECIPE_TOML.replace("strixd.recipe.v1", "strixd.recipe.v2");
        assert!(Recipe::from_toml(&raw).is_err());
    }

    #[test]
    fn recipe_rejects_unknown_tier() {
        let raw = LIBOSMOS_RECIPE_TOML.replace("\"model_dir\"", "\"scratch_dir\"");
        assert!(Recipe::from_toml(&raw).is_err());
    }

    #[test]
    fn recipe_rejects_empty_artifacts_and_zero_context() {
        let no_artifacts = LIBOSMOS_RECIPE_TOML
            .replace(
                "[memory]\n",
                "artifacts = []\n\n[memory]\n",
            )
            .replace(
                "\n[[artifacts]]\nkind = \"weights\"\ntier = \"model_dir\"\nsource = \"hf://mrsirg97-rgb/osmos-packs/muse-glimmer-1.5\"\n",
                "\n",
            );
        let err = Recipe::from_toml(&no_artifacts).expect_err("empty artifacts should fail");
        assert!(
            err.to_string()
                .contains("recipe artifacts must not be empty"),
            "unexpected error: {err}"
        );
        let zero_context = LIBOSMOS_RECIPE_TOML.replace("1048576", "0");
        assert!(Recipe::from_toml(&zero_context).is_err());
    }

    #[test]
    fn config_rejects_equivalent_tier_store_paths() {
        let raw = VALID_CONFIG_TOML
            .replace("/opt/strixd/models", "models")
            .replace("/opt/strixd/nvme-tier", "./models");
        let err = StrixdConfig::from_toml(&raw).expect_err("equivalent tier paths should fail");
        assert!(
            err.to_string().contains("must differ"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn runner_manifest_rejects_hostless_url_and_extra_repo_segment() {
        let hostless_index = RUNNERS_JSON.replace(
            "https://nightly.repo.amd.com/rocm/core/tarball/",
            "https://",
        );
        assert!(RunnerManifest::from_json(&hostless_index).is_err());

        let hostless_release = RUNNERS_JSON.replace(
            "\"nightly\": null, \"verified\": null}\n    },\n    {\n      \"id\": \"project-maya-vulkan\"",
            "\"nightly\": {\"url\": \"https://\"}, \"verified\": null}\n    },\n    {\n      \"id\": \"project-maya-vulkan\"",
        );
        assert!(RunnerManifest::from_json(&hostless_release).is_err());

        let extra_segment = RUNNERS_JSON.replace("mrsirg97-rgb/libosmos", "owner/repo/extra");
        assert!(RunnerManifest::from_json(&extra_segment).is_err());
    }

    #[test]
    fn recipe_parses_optional_sha256_overlays_drafter_and_vision() {
        let sha = sample_sha256();
        let raw = format!(
            r#"
schema = "strixd.recipe.v1"
id = "libosmos/muse-glimmer-1.5"
name = "Meta Muse-Glimmer-1.5-30B (libosmos)"
engine = "libosmos"
context_length = 1048576
sha256 = "{sha}"

[memory]
estimated_ram_gib = 23.1
min_host_ram_gib = 32

[drafter]
tier = "model_dir"
source = "hf://mrsirg97-rgb/osmos-packs/dflash2"
sha256 = "{sha}"

[vision]
source = "hf://mrsirg97-rgb/osmos-packs/vit"

[[overlays]]
tier = "model_dir"
source = "hf://mrsirg97-rgb/osmos-packs/q5k-dense"

[[artifacts]]
kind = "weights"
tier = "model_dir"
source = "hf://mrsirg97-rgb/osmos-packs/muse-glimmer-1.5"
sha256 = "{sha}"
"#
        );
        let recipe = Recipe::from_toml(&raw).expect("recipe with optional components");
        assert_eq!(recipe.sha256.as_deref(), Some(sha.as_str()));
        assert_eq!(recipe.overlays.len(), 1);
        assert!(recipe.drafter.is_some());
        assert!(recipe.vision.is_some());
        assert_eq!(recipe.artifacts[0].sha256.as_deref(), Some(sha.as_str()));
    }

    #[test]
    fn recipe_parses_optional_revision_at_all_levels_and_round_trips() {
        let recipe = Recipe::from_toml(&recipe_toml_with_all_revisions()).expect("valid revisions");
        assert_eq!(recipe.revision.as_deref(), Some("4.05bpw_h6_ng6"));
        assert_eq!(recipe.artifacts[0].revision.as_deref(), Some("art/1.0"));
        assert_eq!(recipe.overlays[0].revision.as_deref(), Some("overlay-1"));
        assert_eq!(
            recipe.drafter.as_ref().and_then(|d| d.revision.as_deref()),
            Some("drafter_v2")
        );
        assert_eq!(
            recipe.vision.as_ref().and_then(|v| v.revision.as_deref()),
            Some("vision.2026")
        );
        let serialized = toml::to_string(&recipe).expect("recipe serializes");
        assert!(
            serialized.contains("revision = \"4.05bpw_h6_ng6\""),
            "serialized recipe missing top-level revision: {serialized}"
        );
        let reparsed = Recipe::from_toml(&serialized).expect("round-tripped recipe");
        assert_eq!(reparsed, recipe);
        // The schema ban is case-sensitive: only lowercase `.lock` is barred.
        let upper = recipe_toml_with_all_revisions().replace("4.05bpw_h6_ng6", "x.LOCK");
        let recipe = Recipe::from_toml(&upper).expect("uppercase LOCK revision");
        assert_eq!(recipe.revision.as_deref(), Some("x.LOCK"));
    }

    #[test]
    fn recipe_absent_revision_parses_as_none() {
        let recipe = Recipe::from_toml(LIBOSMOS_RECIPE_TOML).expect("valid recipe");
        assert!(recipe.revision.is_none());
        assert!(recipe.artifacts[0].revision.is_none());
    }

    #[test]
    fn recipe_parses_present_context_assumption_and_round_trips() {
        let raw = LIBOSMOS_RECIPE_TOML.replace(
            "min_host_ram_gib = 32",
            "min_host_ram_gib = 32\ncontext_assumption = 131072",
        );
        let recipe = Recipe::from_toml(&raw).expect("valid context_assumption");
        assert_eq!(recipe.memory.context_assumption, Some(131_072));
        recipe
            .validate()
            .expect("present context_assumption validates");
        let serialized = toml::to_string(&recipe).expect("recipe serializes");
        assert!(
            serialized.contains("context_assumption = 131072"),
            "serialized recipe missing context_assumption: {serialized}"
        );
        let reparsed = Recipe::from_toml(&serialized).expect("round-tripped recipe");
        assert_eq!(reparsed, recipe);
    }

    #[test]
    fn recipe_rejects_zero_context_assumption_via_validate() {
        let mut recipe = Recipe::from_toml(LIBOSMOS_RECIPE_TOML).expect("valid recipe");
        recipe.memory.context_assumption = Some(0);
        let err = recipe
            .validate()
            .expect_err("zero context_assumption should fail");
        assert!(
            matches!(err, CoreError::Validation(_)),
            "zero context_assumption should fail validation, got: {err}"
        );
        assert!(
            err.to_string()
                .contains("recipe memory.context_assumption must be greater than 0"),
            "unexpected error: {err}"
        );
        let raw = LIBOSMOS_RECIPE_TOML.replace(
            "min_host_ram_gib = 32",
            "min_host_ram_gib = 32\ncontext_assumption = 0",
        );
        let err = Recipe::from_toml(&raw).expect_err("zero context_assumption should fail parsing");
        assert!(
            err.to_string()
                .contains("recipe memory.context_assumption must be greater than 0"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn recipe_absent_context_assumption_parses_validates_and_is_omitted() {
        let recipe = Recipe::from_toml(LIBOSMOS_RECIPE_TOML).expect("valid recipe");
        assert_eq!(recipe.memory.context_assumption, None);
        recipe
            .validate()
            .expect("absent context_assumption validates");
        let serialized = toml::to_string(&recipe).expect("recipe serializes");
        assert!(
            !serialized.contains("context_assumption"),
            "absent context_assumption must be omitted: {serialized}"
        );
        let reparsed = Recipe::from_toml(&serialized).expect("round-tripped recipe");
        assert_eq!(reparsed, recipe);
    }

    #[test]
    fn recipe_rejects_invalid_top_level_revision() {
        // Values are TOML-escaped contents, so every case is structurally
        // valid TOML that must reach `validate()` and fail there. The
        // control-char case uses the TOML `\uXXXX` escape.
        let invalid = [
            "",
            "has space",
            "..",
            "a..b",
            "trailing.",
            "x.lock",
            "/leading-slash",
            "trailing/",
            "a//b",
            "-leading-dash",
            "ünïcode",
            r"a\u0001b",
        ];
        for value in invalid {
            let raw = LIBOSMOS_RECIPE_TOML.replace(
                "context_length = 1048576",
                &format!("context_length = 1048576\nrevision = \"{value}\""),
            );
            let err =
                Recipe::from_toml(&raw).expect_err(&format!("revision {value:?} should fail"));
            assert!(
                matches!(err, CoreError::Validation(_)),
                "revision {value:?} should fail validation, got: {err}"
            );
            assert!(
                err.to_string()
                    .contains("recipe revision must be a valid Hub revision name"),
                "revision {value:?} unexpected error: {err}"
            );
        }
    }

    #[test]
    fn recipe_rejects_invalid_artifact_and_component_revision() {
        let artifact_raw = format!("{LIBOSMOS_RECIPE_TOML}revision = \"a..b\"\n");
        let err =
            Recipe::from_toml(&artifact_raw).expect_err("invalid artifact revision should fail");
        assert!(
            matches!(err, CoreError::Validation(_)),
            "artifact revision should fail validation, got: {err}"
        );
        assert!(
            err.to_string()
                .contains("recipe artifacts[0].revision must be a valid Hub revision name"),
            "unexpected error: {err}"
        );

        let valid = recipe_toml_with_all_revisions();
        for (from, context) in [
            ("drafter_v2", "recipe drafter.revision"),
            ("overlay-1", "recipe overlays[0].revision"),
            ("vision.2026", "recipe vision.revision"),
        ] {
            let raw = valid.replace(from, "..");
            let err = Recipe::from_toml(&raw).expect_err("invalid component revision");
            assert!(
                matches!(err, CoreError::Validation(_)),
                "{context} should fail validation, got: {err}"
            );
            assert!(
                err.to_string()
                    .contains(&format!("{context} must be a valid Hub revision name")),
                "unexpected error: {err}"
            );
        }
    }

    #[test]
    fn runner_manifest_parses_sibling_fixture() {
        let manifest = RunnerManifest::from_json(RUNNERS_JSON).expect("valid manifest");
        assert_eq!(manifest.schema, RUNNERS_SCHEMA);
        assert_eq!(manifest.rocm_base.target, "gfx1151");
        assert_eq!(manifest.runners.len(), 2);
        assert_eq!(manifest.runners[0].engine, Engine::Libosmos);
        assert_eq!(manifest.runners[1].configuration, "vulkan");
        assert!(manifest.runners[0].channels.nightly.is_none());
        assert!(manifest.runners[0].channels.verified.is_none());
    }

    #[test]
    fn runner_manifest_parses_populated_channel_release() {
        let sha256 = sample_sha256();
        let raw = RUNNERS_JSON.replace(
            "\"nightly\": null, \"verified\": null}\n    },\n    {\n      \"id\": \"project-maya-vulkan\"",
            &format!(
                "\"nightly\": {{\"version\": \"1.2.3\", \"url\": \"https://example.invalid/libosmos.deb\", \"sha256\": \"{sha256}\"}}, \"verified\": null}}\n    }},\n    {{\n      \"id\": \"project-maya-vulkan\""
            ),
        );
        let manifest = RunnerManifest::from_json(&raw).expect("populated release");
        let release = manifest.runners[0]
            .channels
            .nightly
            .as_ref()
            .expect("nightly release present");
        assert_eq!(release.version.as_deref(), Some("1.2.3"));
        assert_eq!(release.sha256.as_deref(), Some(sha256.as_str()));
    }

    #[test]
    fn runner_manifest_rejects_wrong_schema() {
        let raw = RUNNERS_JSON.replace("strixd.runners.v1", "strixd.runners.v2");
        assert!(RunnerManifest::from_json(&raw).is_err());
    }

    #[test]
    fn runner_manifest_rejects_duplicate_ids_and_bad_sha256() {
        let duplicate = RUNNERS_JSON.replace("project-maya-vulkan", "libosmos-rocm-gfx1151");
        assert!(RunnerManifest::from_json(&duplicate).is_err());

        let bad_sha = RUNNERS_JSON.replace(
            "\"nightly\": null, \"verified\": null}\n    },\n    {\n      \"id\": \"project-maya-vulkan\"",
            "\"nightly\": {\"sha256\": \"not-hex\"}, \"verified\": null}\n    },\n    {\n      \"id\": \"project-maya-vulkan\"",
        );
        assert!(RunnerManifest::from_json(&bad_sha).is_err());
    }

    #[test]
    fn slot_route_and_api_key_validate() {
        let mut slot = Slot {
            id: "slot-1".to_string(),
            recipe_id: "libosmos/muse-glimmer-1.5".to_string(),
            engine: Engine::Libosmos,
            state: SlotState::Running,
            pinned: true,
            estimated_ram_bytes: 24 * 1024 * 1024 * 1024,
            pid: Some(4242),
            last_used_at_unix_ms: 1_700_000_000_000,
        };
        assert!(slot.validate().is_ok());
        slot.estimated_ram_bytes = 0;
        assert!(slot.validate().is_err());

        let mut route = Route {
            alias: "strixd/muse-glimmer".to_string(),
            recipe_ids: vec!["libosmos/muse-glimmer-1.5".to_string()],
        };
        assert!(route.validate().is_ok());
        route.recipe_ids.clear();
        assert!(route.validate().is_err());
        route.recipe_ids = vec!["a/b".to_string(), "a/b".to_string()];
        assert!(route.validate().is_err());

        let mut api_key = ApiKeyConfig {
            id: "laptop".to_string(),
            label: "Laptop".to_string(),
            key_hash: sample_sha256(),
            created_at_unix_ms: Some(1_700_000_000_000),
            disabled: false,
        };
        assert!(api_key.validate().is_ok());
        api_key.key_hash = "plaintext-secret".to_string();
        assert!(api_key.validate().is_err());
    }

    /// Fixture modeled byte-shape on the sibling recipes repo
    /// `dist/catalog.json` (`strixd.catalog.v1`): sorted keys,
    /// `Recipe` fields only, optional `revision`/`sha256`.
    const CATALOG_JSON: &str = r#"{
  "recipes": [
    {
      "artifacts": [
        {"kind": "weights", "revision": "4.05bpw_h6_ng6", "source": "hf://turboderp/Qwen3.8-Flash-Next-exl3", "tier": "model_dir"}
      ],
      "context_length": 524288,
      "engine": "crucible-strix-halo",
      "id": "crucible-strix-halo/flash-next-exl3-4.05bpw",
      "launch": {"extra_args": ["--speculative"]},
      "memory": {"estimated_ram_gib": 108.0, "min_host_ram_gib": 128},
      "name": "Qwen3.8-Flash-Next EXL3 4.05bpw (crucible-strix-halo)",
      "revision": "4.05bpw_h6_ng6",
      "schema": "strixd.recipe.v1"
    }
  ],
  "schema": "strixd.catalog.v1"
}"#;

    #[test]
    fn catalog_parses_fixture_and_loads_from_file_and_dir() {
        let catalog = RecipeCatalog::from_json(CATALOG_JSON).expect("valid catalog");
        assert_eq!(catalog.schema, CATALOG_SCHEMA);
        assert_eq!(catalog.recipes.len(), 1);
        let recipe = &catalog.recipes[0];
        assert_eq!(recipe.id, "crucible-strix-halo/flash-next-exl3-4.05bpw");
        assert_eq!(recipe.engine, Engine::CrucibleStrixHalo);
        assert_eq!(recipe.revision.as_deref(), Some("4.05bpw_h6_ng6"));
        assert_eq!(recipe.memory.min_host_ram_gib, 128);

        let dir = unique_temp_dir("catalog");
        let file = dir.join("catalog.json");
        fs::write(&file, CATALOG_JSON).expect("write catalog");
        // Both the file path and its containing directory load.
        assert_eq!(
            RecipeCatalog::load_from_path(&file).expect("load by file"),
            catalog
        );
        assert_eq!(
            RecipeCatalog::load_from_path(&dir).expect("load by dir"),
            catalog
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn catalog_rejects_wrong_schema_duplicates_and_bad_recipe() {
        let wrong = CATALOG_JSON.replace("strixd.catalog.v1", "strixd.catalog.v2");
        assert!(RecipeCatalog::from_json(&wrong).is_err());

        let one = RecipeCatalog::from_json(CATALOG_JSON).expect("valid catalog");
        let duplicated = RecipeCatalog {
            schema: CATALOG_SCHEMA.to_string(),
            recipes: vec![one.recipes[0].clone(), one.recipes[0].clone()],
        };
        assert!(duplicated.validate().is_err(), "duplicate ids must fail");

        let bad_recipe = CATALOG_JSON.replace("524288", "0");
        assert!(RecipeCatalog::from_json(&bad_recipe).is_err());
        let empty = r#"{"recipes": [], "schema": "strixd.catalog.v1"}"#;
        assert!(RecipeCatalog::from_json(empty).is_err());
    }

    #[test]
    fn catalog_load_missing_path_and_config_catalog_validation() {
        let dir = unique_temp_dir("catalog-missing");
        let missing = dir.join("no-such-catalog.json");
        let err = RecipeCatalog::load_from_path(&missing).expect_err("missing catalog");
        assert!(
            matches!(err, CoreError::CatalogIo { .. }),
            "missing catalog must be an IO error, got: {err}"
        );
        assert!(matches!(
            RecipeCatalog::load_from_path(Path::new("")),
            Err(CoreError::InvalidPath(_))
        ));
        let _ = fs::remove_dir_all(&dir);

        // Config-level: empty or `..` catalog paths never validate.
        for bad in ["", "../catalog.json", "a/../../catalog.json"] {
            let raw = format!("catalog_path = \"{bad}\"\n");
            assert!(
                StrixdConfig::from_toml(&raw).is_err(),
                "catalog_path {bad:?} must be rejected"
            );
        }
        let ok = StrixdConfig::from_toml("catalog_path = \"catalogs/dist/catalog.json\"\n")
            .expect("relative catalog path");
        assert_eq!(
            ok.catalog_path,
            Some(PathBuf::from("catalogs/dist/catalog.json"))
        );
    }

    #[test]
    fn slot_state_as_str_matches_persisted_names() {
        assert_eq!(SlotState::Pending.as_str(), "pending");
        assert_eq!(SlotState::Starting.as_str(), "starting");
        assert_eq!(SlotState::Running.as_str(), "running");
        assert_eq!(SlotState::Stopping.as_str(), "stopping");
        assert_eq!(SlotState::Stopped.as_str(), "stopped");
        assert_eq!(SlotState::Failed.as_str(), "failed");
    }
}
