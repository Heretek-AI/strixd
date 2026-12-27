//! Settings changeset seam + atomic locked config writes (S-28,
//! issue #52).
//!
//! One pure computation ([`compute_changeset`]) serves both the
//! gateway preview and apply routes, so preview cannot show a
//! different plan than apply computes (the Hal0
//! `_settings_changeset.py` precedent). [`ConfigStore`] is the
//! single serialized write path: process mutex + cross-process
//! sidecar lockfile, fresh disk read inside the lock with a
//! conflict check against the caller's expected-before config,
//! then same-dir temp file -> fsync -> rename -> dir fsync.
//!
//! Scope (S-28 decision, see `docs/NOTES.md`): this seam covers
//! the existing `StrixdConfig` TOML surface only. S-25
//! (Assignments) is blocked by the ADR-0005 gate; when it lands
//! it reuses this engine (field table with `Owner::Other` rows
//! naming the assignment route) instead of growing a second
//! write path. No `strixd-store` schema change: the SQLite
//! transaction boundary for config writes is none — the file
//! lock + atomic rename is the boundary.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::Serialize;
use serde_json::Value as JsonValue;
use thiserror::Error;

use crate::{CoreError, StrixdConfig};

/// When a settings change takes effect (S-28 attribute table).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum ApplyClass {
    /// Read live on every use; no restart needed.
    Immediate,
    /// Read once at boot / serve construction; the running
    /// process keeps the old value until restarted.
    RestartRequired,
}

/// Who owns a settings leaf (S-28). A patch naming a leaf owned
/// elsewhere is refused with a typed error naming the owning
/// route, never silently applied here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Owner {
    /// Owned by the settings surface (`/api/v1/config*`).
    Settings,
    /// Owned by another route; the payload is that route's
    /// `METHOD path` hint (e.g. a future assignment route).
    Other(&'static str),
}

/// One row of [`SETTINGS_FIELDS`]: a `StrixdConfig` leaf path
/// (dot-separated), its apply class, and its owner.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SettingField {
    pub path: &'static str,
    pub apply_class: ApplyClass,
    pub owned_by: Owner,
}

const fn settings_field(path: &'static str) -> SettingField {
    SettingField {
        path,
        apply_class: ApplyClass::RestartRequired,
        owned_by: Owner::Settings,
    }
}

/// Every `StrixdConfig` leaf, classified (S-28).
///
/// Boot/serve configuration leaves are `RestartRequired`
/// (consumed at serve bind, backend build, catalog load,
/// scheduler build or serve/catalog maps). `mcp.tool_defaults`
/// is `Immediate`: operator per-model tool defaults are read on
/// the next MCP tool call and updated through the runtime overlay
/// by `PUT /api/v1/tool-defaults` / config apply without restart.
/// `startup_models` is read at boot and is `RestartRequired`.
/// The completeness ratchet test in this module flattens a
/// fully-populated config and asserts set equality with this
/// table, so a new `StrixdConfig` field without a row fails CI.
pub const SETTINGS_FIELDS: &[SettingField] = &[
    settings_field("bind_addr"),
    settings_field("default_channel"),
    settings_field("execution_mode"),
    settings_field("catalog_path"),
    settings_field("container_image"),
    settings_field("memory_budget.max_bytes"),
    settings_field("memory_budget.reserve_bytes"),
    settings_field("host_guard.reserve_bytes"),
    settings_field("host_guard.buddy_margin_bytes"),
    settings_field("tier_store.model_dir"),
    settings_field("tier_store.nvme_tier_dir"),
    settings_field("idle_ttl_secs"),
    settings_field("stream_idle_timeout_secs"),
    settings_field("stream_total_timeout_secs"),
    settings_field("mcp.enabled"),
    settings_field("mcp.expose_organ_tools"),
    SettingField {
        path: "mcp.tool_defaults",
        apply_class: ApplyClass::Immediate,
        owned_by: Owner::Settings,
    },
    settings_field("startup_models"),
];

/// Leaves whose JSON `null` means "remove" (the `Option` fields).
/// `null` on any other leaf is a validation error, not a silent
/// reset to the serde default.
const OPTIONAL_SETTING_PATHS: &[&str] = &[
    "catalog_path",
    "container_image",
    "tier_store.nvme_tier_dir",
];

/// How one leaf changed between before and after configs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ChangeKind {
    Added,
    Removed,
    Changed,
}

/// One leaf-level change in a [`ChangeSet`]. `before`/`after`
/// are `None` (JSON `null`) on the absent side: `Added` has no
/// before, `Removed` has no after.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct FieldChange {
    pub path: String,
    pub kind: ChangeKind,
    pub before: Option<JsonValue>,
    pub after: Option<JsonValue>,
    pub apply_class: ApplyClass,
}

/// The diff one patch produces (S-28): the single computation
/// preview and PUT share. `merged` is the validated config the
/// patch produces; it is carried in-process for the writer and
/// intentionally not serialized (the wire changeset is
/// `changes` + `noop_dropped` + `requires_restart`).
#[derive(Debug, Clone, PartialEq)]
pub struct ChangeSet {
    pub changes: Vec<FieldChange>,
    pub noop_dropped: usize,
    merged: StrixdConfig,
}

impl ChangeSet {
    /// The validated config after applying the patch.
    #[must_use]
    pub fn merged(&self) -> &StrixdConfig {
        &self.merged
    }

    /// Whether any change needs a restart to take effect.
    #[must_use]
    pub fn requires_restart(&self) -> bool {
        self.changes
            .iter()
            .any(|change| change.apply_class == ApplyClass::RestartRequired)
    }
}

impl Serialize for ChangeSet {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;
        let mut state = serializer.serialize_struct("ChangeSet", 3)?;
        state.serialize_field("changes", &self.changes)?;
        state.serialize_field("noop_dropped", &self.noop_dropped)?;
        state.serialize_field("requires_restart", &self.requires_restart())?;
        state.end()
    }
}

fn settings_invalid(
    path: &str,
    message: impl Into<String>,
    hint: Option<&'static str>,
) -> CoreError {
    CoreError::SettingsInvalid {
        path: path.to_string(),
        message: message.into(),
        hint: hint.map(str::to_string),
    }
}

/// Flattens a JSON object into dotted leaf paths. Objects
/// recurse; every non-object (scalar, array, `null`) is a leaf.
/// Arrays are leaves: replaced wholesale, never element-merged.
fn flatten_leaves(value: &JsonValue, prefix: &str, out: &mut BTreeMap<String, JsonValue>) {
    match value {
        JsonValue::Object(map) => {
            for (key, child) in map {
                let path = if prefix.is_empty() {
                    key.clone()
                } else {
                    format!("{prefix}.{key}")
                };
                flatten_leaves(child, &path, out);
            }
        }
        leaf => {
            out.insert(prefix.to_string(), leaf.clone());
        }
    }
}

fn object_leaves(value: &JsonValue) -> BTreeMap<String, JsonValue> {
    let mut out = BTreeMap::new();
    flatten_leaves(value, "", &mut out);
    out
}

/// Leaf map of a serialized config: a serialized `None` option
/// (`tier_store.nvme_tier_dir` has no `skip_serializing_if`)
/// appears as a JSON `null` leaf and must read as absent, not
/// as a present null value.
fn config_leaves(value: &JsonValue) -> BTreeMap<String, JsonValue> {
    let mut out = object_leaves(value);
    out.retain(|_, leaf| !leaf.is_null());
    out
}

/// Removes `null`-valued object entries recursively (the
/// serialized-`None` artifact above) before TOML conversion.
fn strip_null_leaves(value: &mut JsonValue) {
    if let JsonValue::Object(map) = value {
        map.retain(|_, child| !child.is_null());
        for child in map.values_mut() {
            strip_null_leaves(child);
        }
    }
}

/// Deep-merge `patch` onto `base` (JSON objects): nested objects
/// merge recursively, arrays and scalars replace wholesale, and
/// a `null` patch value removes the key (removal semantics for
/// optional leaves; enforced by the caller).
fn deep_merge_json(base: &mut JsonValue, patch: &JsonValue) {
    let (JsonValue::Object(base_map), JsonValue::Object(patch_map)) = (&mut *base, patch) else {
        *base = patch.clone();
        return;
    };
    for (key, patch_value) in patch_map {
        if patch_value.is_null() {
            base_map.remove(key);
        } else if patch_value.is_object() && matches!(base_map.get(key), Some(JsonValue::Object(_)))
        {
            if let Some(base_value) = base_map.get_mut(key) {
                deep_merge_json(base_value, patch_value);
            }
        } else {
            base_map.insert(key.clone(), patch_value.clone());
        }
    }
}

/// The table row owning `path`, if any: an exact row, or an
/// `Other` row that is an ancestor of (or descendant of) the
/// patch leaf — patching a parent object of an owned-elsewhere
/// subtree is still owned elsewhere.
fn owning_row<'a>(table: &'a [SettingField], path: &str) -> Option<&'a SettingField> {
    table.iter().find(|row| {
        row.path == path
            || (matches!(row.owned_by, Owner::Other(_))
                && (path.starts_with(&format!("{}.", row.path))
                    || row.path.starts_with(&format!("{path}."))))
    })
}

/// Converts a JSON value to the canonical TOML value space the
/// config file lives in. `null` has no TOML form (removals are
/// resolved before conversion, so a `null` here — e.g. inside an
/// array — is a validation error at `path`).
fn json_to_toml(value: &JsonValue, path: &str) -> Result<toml::Value, CoreError> {
    match value {
        JsonValue::Null => Err(settings_invalid(
            path,
            "null is not a valid settings value here",
            None,
        )),
        JsonValue::Bool(flag) => Ok(toml::Value::Boolean(*flag)),
        JsonValue::Number(number) => {
            if let Some(int) = number.as_i64() {
                Ok(toml::Value::Integer(int))
            } else if let Some(uint) = number.as_u64() {
                i64::try_from(uint).map(toml::Value::Integer).map_err(|_| {
                    settings_invalid(path, "integer out of range for a settings field", None)
                })
            } else if let Some(float) = number.as_f64() {
                Ok(toml::Value::Float(float))
            } else {
                Err(settings_invalid(
                    path,
                    "number is not a valid settings value",
                    None,
                ))
            }
        }
        JsonValue::String(text) => Ok(toml::Value::String(text.clone())),
        JsonValue::Array(items) => items
            .iter()
            .map(|item| json_to_toml(item, path))
            .collect::<Result<Vec<_>, _>>()
            .map(toml::Value::Array),
        JsonValue::Object(map) => {
            let mut table = toml::map::Map::new();
            for (key, child) in map {
                let child_path = if path.is_empty() {
                    key.clone()
                } else {
                    format!("{path}.{key}")
                };
                table.insert(key.clone(), json_to_toml(child, &child_path)?);
            }
            Ok(toml::Value::Table(table))
        }
    }
}

/// Computes the changeset one patch produces against `current`
/// using [`SETTINGS_FIELDS`]. See
/// [`compute_changeset_with_table`] for the algorithm.
pub fn compute_changeset(
    current: &StrixdConfig,
    patch: &JsonValue,
) -> Result<ChangeSet, CoreError> {
    compute_changeset_with_table(current, patch, SETTINGS_FIELDS)
}

/// Classifies every touched patch leaf before merging:
/// unknown and owned-elsewhere leaves are refused up front so
/// the merge only ever sees settings-owned leaves.
fn classify_touched_leaves(
    patch: &JsonValue,
    table: &[SettingField],
) -> Result<BTreeMap<String, JsonValue>, CoreError> {
    let touched = object_leaves(patch);
    for leaf in touched.keys() {
        match owning_row(table, leaf) {
            Some(row) => {
                if let Owner::Other(hint) = row.owned_by {
                    return Err(settings_invalid(
                        leaf,
                        "settings field is owned elsewhere",
                        Some(hint),
                    ));
                }
            }
            None => {
                return Err(settings_invalid(leaf, "unknown settings field", None));
            }
        }
        if touched[leaf].is_null() && !OPTIONAL_SETTING_PATHS.contains(&leaf.as_str()) {
            return Err(settings_invalid(
                leaf,
                "null cannot clear a required settings field",
                None,
            ));
        }
    }
    Ok(touched)
}

/// Merges `patch` onto the serialized `current`, then
/// validates through the canonical TOML value space (the
/// config file is TOML; the merged result must deserialize
/// from it) and the core config validator.
fn merge_patch(
    current: &StrixdConfig,
    patch: &JsonValue,
    table: &[SettingField],
    touched: &BTreeMap<String, JsonValue>,
) -> Result<StrixdConfig, CoreError> {
    let mut merged_json = serde_json::to_value(current)
        .map_err(|_| settings_invalid("", "current settings could not be serialized", None))?;
    deep_merge_json(&mut merged_json, patch);
    strip_null_leaves(&mut merged_json);
    let merged_toml = json_to_toml(&merged_json, "")?;
    let merged: StrixdConfig = merged_toml.try_into().map_err(|error: toml::de::Error| {
        let text = error.to_string();
        let matched_leaf = table
            .iter()
            .map(|row| row.path)
            .filter(|known| text.contains(known))
            .max_by_key(|known| known.len())
            .or_else(|| touched.keys().next().map(String::as_str))
            .unwrap_or_default()
            .to_string();
        settings_invalid(
            &matched_leaf,
            "settings patch does not match the config schema",
            None,
        )
    })?;
    merged.validate().map_err(|error| {
        let message = error.to_string();
        let matched_leaf = table
            .iter()
            .map(|row| row.path)
            .find(|known| message.contains(known))
            .unwrap_or_default()
            .to_string();
        // The core validator's message is internal-only: it can
        // embed the submitted value (e.g. a bad bind address).
        // Keep the leaf, drop the value-bearing text.
        settings_invalid(
            &matched_leaf,
            "settings patch fails config validation",
            None,
        )
    })?;
    Ok(merged)
}

/// Deep-merges `patch` onto `current`, validates the result as a
/// `StrixdConfig` (serde `deny_unknown_fields` + `validate()`),
/// and diffs leaf-by-leaf. No-op leaves (patch value deep-equal
/// to current) are dropped and counted in `noop_dropped`;
/// changes are sorted by path.
///
/// Errors are typed ([`CoreError::SettingsInvalid`]) naming the
/// offending leaf path: unknown leaves, leaves owned elsewhere
/// (with the owning route as hint), `null` on a non-optional
/// leaf, and merged-config validation failures. Messages never
/// embed submitted values.
pub fn compute_changeset_with_table(
    current: &StrixdConfig,
    patch: &JsonValue,
    table: &[SettingField],
) -> Result<ChangeSet, CoreError> {
    let JsonValue::Object(_) = patch else {
        return Err(settings_invalid(
            "",
            "settings patch must be a JSON object",
            None,
        ));
    };
    let touched = classify_touched_leaves(patch, table)?;
    let merged = merge_patch(current, patch, table, &touched)?;

    // Diff the leaf maps. Before/after come from serialized
    // configs (absent `Option` leaves are simply missing keys).
    let before_map = config_leaves(
        &serde_json::to_value(current)
            .map_err(|_| settings_invalid("", "current settings could not be serialized", None))?,
    );
    let after_map = config_leaves(
        &serde_json::to_value(&merged)
            .map_err(|_| settings_invalid("", "merged settings could not be serialized", None))?,
    );
    // `idle_ttl_secs` serializes absent when zero
    // (`skip_serializing_if`): normalize absent to 0 on both
    // sides so a patch to/from zero reports Changed, not
    // Added/Removed with a misleading null side.
    let mut before_map = before_map;
    let mut after_map = after_map;
    for map in [&mut before_map, &mut after_map] {
        map.entry("idle_ttl_secs".to_string())
            .or_insert_with(|| JsonValue::from(0_u64));
    }
    let mut all_paths: BTreeSet<&str> = BTreeSet::new();
    all_paths.extend(before_map.keys().map(String::as_str));
    all_paths.extend(after_map.keys().map(String::as_str));

    let mut changes = Vec::new();
    let mut noop_dropped = 0usize;
    for leaf_path in all_paths {
        let before = before_map.get(leaf_path).cloned();
        let after = after_map.get(leaf_path).cloned();
        if before == after {
            if touched.contains_key(leaf_path) {
                noop_dropped += 1;
            }
            continue;
        }
        let Some(row) = owning_row(table, leaf_path).filter(|row| row.path == leaf_path) else {
            return Err(settings_invalid(
                leaf_path,
                "settings field is not classified in the field table",
                None,
            ));
        };
        let kind = match (&before, &after) {
            (None, Some(_)) => ChangeKind::Added,
            (Some(_), None) => ChangeKind::Removed,
            _ => ChangeKind::Changed,
        };
        changes.push(FieldChange {
            path: leaf_path.to_string(),
            kind,
            before,
            after,
            apply_class: row.apply_class,
        });
    }
    changes.sort_by(|left, right| left.path.cmp(&right.path));

    Ok(ChangeSet {
        changes,
        noop_dropped,
        merged,
    })
}

/// Failure modes of a [`ConfigStore`] write.
#[derive(Debug, Error)]
pub enum ConfigWriteError {
    /// Filesystem failure at `path` (lockfile, temp file, rename,
    /// read-back).
    #[error("config write failed at {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    /// The on-disk config (or the to-be-written config) does not
    /// parse/validate. Nothing was written.
    #[error("config at {path} is invalid: {source}")]
    Invalid {
        path: PathBuf,
        #[source]
        source: Box<CoreError>,
    },
    /// The on-disk config no longer matches the caller's
    /// expected-before config (a concurrent or external edit);
    /// `paths` names the diverging leaves. Nothing was written.
    #[error("config changed on disk at: {}", .paths.join(", "))]
    Conflict { paths: Vec<String> },
    /// The cross-process lock could not be taken within the
    /// timeout. Nothing was written.
    #[error("config lock busy at {path}")]
    LockBusy { path: PathBuf },
}

/// How long a writer spins for the sidecar lock before
/// [`ConfigWriteError::LockBusy`].
const LOCK_TIMEOUT: Duration = Duration::from_secs(5);
/// A sidecar lockfile older than this is treated as abandoned
/// (its holder was killed) and stolen.
const LOCK_STALE_AFTER: Duration = Duration::from_secs(30);

fn process_locks() -> &'static Mutex<HashMap<PathBuf, Arc<Mutex<()>>>> {
    static LOCKS: OnceLock<Mutex<HashMap<PathBuf, Arc<Mutex<()>>>>> = OnceLock::new();
    LOCKS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn process_lock_for(path: &Path) -> Arc<Mutex<()>> {
    let mut locks = process_locks()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    locks
        .entry(path.to_path_buf())
        .or_insert_with(|| Arc::new(Mutex::new(())))
        .clone()
}

fn lock_sidecar_path(path: &Path) -> PathBuf {
    let mut sidecar = path.as_os_str().to_os_string();
    sidecar.push(".lock");
    PathBuf::from(sidecar)
}

/// RAII sidecar lockfile: removed on drop (best-effort).
struct FileLockGuard {
    sidecar: PathBuf,
}

impl Drop for FileLockGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.sidecar);
    }
}

/// Acquires the cross-process sidecar lock for `path`:
/// `O_EXCL` create with an owner stamp, spinning until
/// `timeout`. A lockfile whose mtime is older than
/// [`LOCK_STALE_AFTER`] is stolen by renaming it aside first
/// (so a racing stealer that loses the rename keeps the live
/// lock). Honest risk: a holder legitimately running longer
/// than the stale window gets its lock stolen — writes are
/// short (one small file), so in practice the window is never
/// approached by a live holder.
fn acquire_file_lock(path: &Path, timeout: Duration) -> Result<FileLockGuard, ConfigWriteError> {
    let sidecar = lock_sidecar_path(path);
    let deadline = Instant::now() + timeout;
    loop {
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&sidecar)
        {
            Ok(mut file) => {
                let stamp = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map_or(0, |duration| duration.as_millis());
                let _ = writeln!(file, "{} {stamp}", std::process::id());
                let _ = file.flush();
                return Ok(FileLockGuard { sidecar });
            }
            Err(source) if source.kind() == ErrorKind::AlreadyExists => {
                if let Ok(metadata) = std::fs::metadata(&sidecar)
                    && let Ok(modified) = metadata.modified()
                    && modified.elapsed().is_ok_and(|age| age > LOCK_STALE_AFTER)
                {
                    let aside = {
                        let mut name = sidecar.as_os_str().to_os_string();
                        name.push(format!(".stale.{}", std::process::id()));
                        PathBuf::from(name)
                    };
                    let _ = std::fs::remove_file(&aside);
                    if std::fs::rename(&sidecar, &aside).is_ok() {
                        let _ = std::fs::remove_file(&aside);
                        continue;
                    }
                }
                if Instant::now() >= deadline {
                    return Err(ConfigWriteError::LockBusy {
                        path: path.to_path_buf(),
                    });
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(source) => {
                return Err(ConfigWriteError::Io {
                    path: sidecar,
                    source,
                });
            }
        }
    }
}

/// Unique temp-file counter (same-dir temp names must collide
/// neither within nor across writers).
static TEMP_COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn temp_path_for(target: &Path) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_nanos());
    let count = TEMP_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let file_name = target.file_name().map_or_else(
        || "config.toml".to_string(),
        |name| name.to_string_lossy().into_owned(),
    );
    target.with_file_name(format!(
        ".{file_name}.tmp.{}-{nanos}-{count}",
        std::process::id()
    ))
}

/// Removes the temp file on drop unless disarmed (post-rename).
struct TempGuard {
    path: PathBuf,
    armed: bool,
}

impl Drop for TempGuard {
    fn drop(&mut self) {
        if self.armed {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

fn toml_edit_table(map: &toml::map::Map<String, toml::Value>) -> toml_edit::Table {
    let mut table = toml_edit::Table::new();
    for (key, value) in map {
        table.insert(key, toml_edit_item(value));
    }
    table
}

fn toml_edit_item(value: &toml::Value) -> toml_edit::Item {
    match value {
        toml::Value::String(text) => toml_edit::Item::Value(text.clone().into()),
        toml::Value::Integer(int) => toml_edit::Item::Value((*int).into()),
        toml::Value::Float(float) => toml_edit::Item::Value(toml_edit::Value::from(*float)),
        toml::Value::Boolean(flag) => toml_edit::Item::Value((*flag).into()),
        toml::Value::Datetime(stamp) => toml_edit::Item::Value(toml_edit::Value::from(*stamp)),
        toml::Value::Array(items)
            if items
                .iter()
                .any(|item| matches!(item, toml::Value::Table(_))) =>
        {
            let mut tables = toml_edit::ArrayOfTables::new();
            for item in items {
                if let toml::Value::Table(map) = item {
                    tables.push(toml_edit_table(map));
                }
            }
            toml_edit::Item::ArrayOfTables(tables)
        }
        toml::Value::Array(items) => toml_edit::Item::Value(toml_edit::Value::Array(
            items
                .iter()
                .filter_map(|item| match toml_edit_item(item) {
                    toml_edit::Item::Value(inner) => Some(inner),
                    _ => None,
                })
                .collect(),
        )),
        toml::Value::Table(map) => toml_edit::Item::Table(toml_edit_table(map)),
    }
}

/// Sets (`Some`) or removes (`None`) one dotted leaf in a
/// `toml_edit` document, creating implicit parent tables as
/// needed and descending through inline tables when the
/// existing file wrote them inline. Comments and key order
/// outside the touched leaf are preserved.
fn apply_leaf_to_table(
    table: &mut toml_edit::Table,
    parts: &[&str],
    new_value: Option<toml::Value>,
) {
    let Some((head, rest)) = parts.split_first() else {
        return;
    };
    if rest.is_empty() {
        match new_value {
            Some(value) => {
                let new_item = toml_edit_item(&value);
                // Mutate an existing value item in place: the
                // key (and its leading comment decor) lives
                // beside the item, so replacing via `insert`
                // would strip the operator's comment.
                match table.get_mut(head) {
                    Some(item @ toml_edit::Item::Value(_))
                        if !matches!(new_item, toml_edit::Item::ArrayOfTables(_)) =>
                    {
                        *item = new_item;
                    }
                    _ => {
                        table.insert(head, new_item);
                    }
                }
            }
            None => {
                table.remove(head);
            }
        }
        return;
    }
    if matches!(table.get(head), None | Some(toml_edit::Item::None)) {
        table.insert(head, toml_edit::Item::Table(toml_edit::Table::new()));
    }
    let child = table
        .get_mut(head)
        .expect("child table present after ensure");
    apply_leaf_to_item(child, rest, new_value);
}

fn apply_leaf_to_item(item: &mut toml_edit::Item, parts: &[&str], new_value: Option<toml::Value>) {
    // An inline table written inline in the existing file is
    // converted to a standard table in place (content and
    // comments survive; only the inline style changes) so one
    // traversal handles both shapes.
    if matches!(
        item,
        toml_edit::Item::Value(toml_edit::Value::InlineTable(_))
    ) {
        let taken = std::mem::replace(item, toml_edit::Item::None);
        if let toml_edit::Item::Value(toml_edit::Value::InlineTable(table)) = taken {
            *item = toml_edit::Item::Table(table.into_table());
        }
    }
    if let toml_edit::Item::Table(table) = item {
        apply_leaf_to_table(table, parts, new_value);
    } else {
        *item = toml_edit::Item::Table(toml_edit::Table::new());
        if let toml_edit::Item::Table(table) = item {
            apply_leaf_to_table(table, parts, new_value);
        }
    }
}

/// Renders `after` onto the raw on-disk text via `toml_edit`,
/// preserving comments and untouched key order (the file is a
/// user-edited TOML document; a serde rewrite would strip its
/// comments). Only leaves diverging from `disk_current` are
/// touched — set when present in `after`, removed when absent
/// (a cleared `Option` leaf). Falls back to a fresh document
/// when the file does not exist yet.
fn render_config(
    raw: &str,
    disk_current: &StrixdConfig,
    after: &StrixdConfig,
) -> Result<String, ConfigWriteError> {
    let mut document: toml_edit::DocumentMut =
        raw.parse().map_err(|error| ConfigWriteError::Invalid {
            path: PathBuf::new(),
            source: Box::new(CoreError::Validation(format!("toml_edit parse: {error}"))),
        })?;
    let after_toml = toml::Value::try_from(after.clone()).map_err(|error: toml::ser::Error| {
        ConfigWriteError::Invalid {
            path: PathBuf::new(),
            source: Box::new(CoreError::Validation(format!("config serialize: {error}"))),
        }
    })?;
    let after_map = config_leaves(&serde_json::to_value(&after_toml).unwrap_or(JsonValue::Null));
    let disk_map = config_leaves(&serde_json::to_value(disk_current).unwrap_or(JsonValue::Null));
    for field in SETTINGS_FIELDS {
        if disk_map.get(field.path) == after_map.get(field.path) {
            continue;
        }
        let parts: Vec<&str> = field.path.split('.').collect();
        let new_value = after_map
            .get(field.path)
            .and_then(|value| json_to_toml(value, field.path).ok());
        apply_leaf_to_table(document.as_table_mut(), &parts, new_value);
    }
    Ok(document.to_string())
}

/// Leaf paths where the on-disk config diverged from the
/// caller's expected-before config (sorted; empty = unchanged).
fn diverged_paths(
    config_path: &Path,
    disk_current: &StrixdConfig,
    expected_before: &StrixdConfig,
) -> Result<Vec<String>, ConfigWriteError> {
    let stern = |what: &str| ConfigWriteError::Invalid {
        path: config_path.to_path_buf(),
        source: Box::new(CoreError::Validation(format!(
            "{what} config could not be serialized"
        ))),
    };
    let disk_map = config_leaves(&serde_json::to_value(disk_current).map_err(|_| stern("disk"))?);
    let expected_map =
        config_leaves(&serde_json::to_value(expected_before).map_err(|_| stern("expected"))?);
    let mut all_paths: BTreeSet<&str> = BTreeSet::new();
    all_paths.extend(disk_map.keys().map(String::as_str));
    all_paths.extend(expected_map.keys().map(String::as_str));
    Ok(all_paths
        .into_iter()
        .filter(|leaf| disk_map.get(*leaf) != expected_map.get(*leaf))
        .map(str::to_string)
        .collect())
}

/// Atomic replace: same-dir temp -> write -> fsync -> rename ->
/// dir fsync. Any failure before the rename removes the temp
/// and leaves the original byte-identical.
fn atomic_replace(target: &Path, rendered: &str) -> Result<(), ConfigWriteError> {
    let temp_path = temp_path_for(target);
    let mut temp_guard = TempGuard {
        path: temp_path.clone(),
        armed: true,
    };
    {
        let mut temp = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp_path)
            .map_err(|source| ConfigWriteError::Io {
                path: temp_path.clone(),
                source,
            })?;
        // Preserve an existing target's permissions across the
        // rename (the temp carries umask defaults).
        if let Ok(metadata) = std::fs::metadata(target) {
            let _ = temp.set_permissions(metadata.permissions());
        }
        temp.write_all(rendered.as_bytes())
            .map_err(|source| ConfigWriteError::Io {
                path: temp_path.clone(),
                source,
            })?;
        temp.flush().map_err(|source| ConfigWriteError::Io {
            path: temp_path.clone(),
            source,
        })?;
        temp.sync_all().map_err(|source| ConfigWriteError::Io {
            path: temp_path.clone(),
            source,
        })?;
    }
    std::fs::rename(&temp_path, target).map_err(|source| ConfigWriteError::Io {
        path: target.to_path_buf(),
        source,
    })?;
    temp_guard.armed = false;
    // Dir fsync makes the rename itself durable. Best effort:
    // the rename already happened, so a failure here cannot
    // roll anything back — report success.
    if let Some(parent) = target
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        && let Ok(dir) = std::fs::File::open(parent)
    {
        let _ = dir.sync_all();
    }
    Ok(())
}

/// Atomic locked writer for one TOML config file (S-28).
///
/// Locking is two-layer, mirroring the process-registry guard
/// precedent (`DestinationGuard` in the runtime downloader) plus
/// a cross-process sidecar: writers in other processes (an
/// operator's editor script, a second daemon) are serialized by
/// the sidecar lockfile, not just by the in-process mutex.
///
/// Atomicity is structural and holds under `kill -9`
/// mid-write: the new content lands in a same-dir temp file,
/// is fsynced, then `rename(2)`d over the target (atomic on
/// POSIX same-mount), then the directory is fsynced. A kill
/// before the rename leaves the old file byte-identical (plus
/// an orphan temp the loader never reads); a kill after leaves
/// the new file complete. The core tests prove the structural
/// halves achievable in-process (leftover temp ignored by load,
/// fault-injection failure leaves the original intact); a
/// literal kill-9 of the test process is not asserted.
#[derive(Debug, Clone)]
pub struct ConfigStore {
    path: PathBuf,
}

impl ConfigStore {
    /// A writer for the config file at `path`. The path need
    /// not exist yet: [`Self::write_if_unchanged`] creates
    /// parent directories and the file.
    #[must_use]
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    /// The config file this store writes.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Loads the current on-disk config (defaults when the file
    /// is missing — the same rule as boot).
    pub fn load(&self) -> Result<StrixdConfig, ConfigWriteError> {
        StrixdConfig::load_or_default(&self.path).map_err(|source| ConfigWriteError::Invalid {
            path: self.path.clone(),
            source: Box::new(source),
        })
    }

    /// Writes `after` iff the on-disk config still equals
    /// `expected_before` (compared leaf-by-leaf inside the
    /// lock). A concurrent or external edit between the
    /// caller's preview and this write surfaces as
    /// [`ConfigWriteError::Conflict`] naming the diverging
    /// leaves instead of a blind overwrite (no lost update).
    /// A missing file counts as the default config.
    pub fn write_if_unchanged(
        &self,
        expected_before: &StrixdConfig,
        after: &StrixdConfig,
    ) -> Result<StrixdConfig, ConfigWriteError> {
        self.write_if_unchanged_with_timeout(expected_before, after, LOCK_TIMEOUT)
    }

    fn write_if_unchanged_with_timeout(
        &self,
        expected_before: &StrixdConfig,
        after: &StrixdConfig,
        timeout: Duration,
    ) -> Result<StrixdConfig, ConfigWriteError> {
        after
            .validate()
            .map_err(|source| ConfigWriteError::Invalid {
                path: self.path.clone(),
                source: Box::new(source),
            })?;
        if let Some(parent) = self
            .path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
        {
            std::fs::create_dir_all(parent).map_err(|source| ConfigWriteError::Io {
                path: parent.to_path_buf(),
                source,
            })?;
        }
        // Process lock first (cheap, in-process), then the
        // cross-process sidecar. Held for the whole
        // read-check-write sequence.
        let process_lock = process_lock_for(&self.path);
        let _process_guard = process_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let _file_guard = acquire_file_lock(&self.path, timeout)?;

        // Fresh read inside the locks: parse failure means no
        // write (the broken file stays byte-identical for the
        // operator to repair).
        let raw = match std::fs::read_to_string(&self.path) {
            Ok(raw) => raw,
            Err(source) if source.kind() == ErrorKind::NotFound => String::new(),
            Err(source) => {
                return Err(ConfigWriteError::Io {
                    path: self.path.clone(),
                    source,
                });
            }
        };
        let disk_current = if raw.trim().is_empty() && !self.path.exists() {
            StrixdConfig::default()
        } else {
            StrixdConfig::from_toml(&raw).map_err(|source| ConfigWriteError::Invalid {
                path: self.path.clone(),
                source: Box::new(source),
            })?
        };

        // Conflict check: leaf-by-leaf, disk vs expected-before.
        let diverged = diverged_paths(&self.path, &disk_current, expected_before)?;
        if !diverged.is_empty() {
            return Err(ConfigWriteError::Conflict { paths: diverged });
        }

        let rendered = render_config(&raw, &disk_current, after).map_err(|error| match error {
            ConfigWriteError::Invalid { source, .. } => ConfigWriteError::Invalid {
                path: self.path.clone(),
                source,
            },
            other => other,
        })?;

        atomic_replace(&self.path, &rendered)?;
        Ok(after.clone())
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;

    use serde_json::json;

    use super::*;
    use crate::{Channel, ExecutionMode, MemoryBudget, TierStore};

    fn unique_temp_dir(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |duration| duration.as_nanos());
        let dir = std::env::temp_dir().join(format!(
            "strixd-configstore-test-{label}-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    fn populated_config() -> StrixdConfig {
        StrixdConfig {
            catalog_path: Some(PathBuf::from("/tmp/catalog.json")),
            container_image: Some("example/image:v1".to_string()),
            tier_store: TierStore {
                model_dir: PathBuf::from(".local/share/strixd/models"),
                nvme_tier_dir: Some(PathBuf::from("/nvme/models")),
            },
            idle_ttl_secs: 900,
            stream_idle_timeout_secs: 240,
            stream_total_timeout_secs: 900,
            mcp: crate::McpConfig {
                enabled: true,
                expose_organ_tools: true,
                tool_defaults: vec![crate::ToolDefaultsEntry {
                    capability: crate::ToolCapability::Embedding,
                    model_id: "embed".to_string(),
                    params: BTreeMap::from([(
                        "dimensions".to_string(),
                        crate::tool_defaults::ParamValue::Int(512),
                    )]),
                }],
            },
            startup_models: vec![crate::StartupModel {
                model: "fast-chat".to_string(),
                primary: true,
            }],
            ..StrixdConfig::default()
        }
    }

    #[test]
    fn field_table_covers_every_populated_leaf() {
        // Drift ratchet: flatten a fully-populated config (all
        // Option leaves Some) and require set equality with the
        // table. A new StrixdConfig field without a table row —
        // or a stale row — fails here.
        let leaves = config_leaves(&serde_json::to_value(populated_config()).expect("serialize"));
        let leaf_paths: BTreeSet<&str> = leaves.keys().map(String::as_str).collect();
        let table_paths: BTreeSet<&str> = SETTINGS_FIELDS.iter().map(|row| row.path).collect();
        assert_eq!(leaf_paths, table_paths);
        for row in SETTINGS_FIELDS {
            if row.path == "mcp.tool_defaults" {
                assert_eq!(row.apply_class, ApplyClass::Immediate, "{}", row.path);
            } else {
                assert_eq!(row.apply_class, ApplyClass::RestartRequired, "{}", row.path);
            }
            assert!(matches!(row.owned_by, Owner::Settings), "{}", row.path);
        }
        for optional in OPTIONAL_SETTING_PATHS {
            assert!(
                table_paths.contains(optional),
                "{optional} must be a table row"
            );
        }
    }

    #[test]
    fn compute_changes_add_change_remove_and_noop() {
        let current = populated_config();
        let patch = json!({
            "bind_addr": "127.0.0.1:9090",
            "catalog_path": null,
            "container_image": "example/image:v1",
            "tier_store": { "nvme_tier_dir": "/nvme/other" },
        });
        let changeset = compute_changeset(&current, &patch).expect("valid patch");
        let paths: Vec<&str> = changeset.changes.iter().map(|c| c.path.as_str()).collect();
        assert_eq!(
            paths,
            vec!["bind_addr", "catalog_path", "tier_store.nvme_tier_dir"]
        );
        assert_eq!(changeset.changes[0].kind, ChangeKind::Changed);
        assert_eq!(changeset.changes[1].kind, ChangeKind::Removed);
        assert_eq!(changeset.changes[1].after, None);
        assert_eq!(changeset.changes[2].kind, ChangeKind::Changed);
        // container_image was patched to its current value.
        assert_eq!(changeset.noop_dropped, 1);
        assert!(changeset.requires_restart());
        assert_eq!(changeset.merged().bind_addr, "127.0.0.1:9090");
        assert_eq!(changeset.merged().catalog_path, None);
    }

    #[test]
    fn compute_adds_previously_absent_optional_leaf() {
        let changeset = compute_changeset(
            &StrixdConfig::default(),
            &json!({ "tier_store": { "nvme_tier_dir": "/nvme/models" } }),
        )
        .expect("valid patch");
        assert_eq!(changeset.changes.len(), 1);
        assert_eq!(changeset.changes[0].kind, ChangeKind::Added);
        assert_eq!(changeset.changes[0].before, None);
        assert_eq!(changeset.changes[0].after, Some(json!("/nvme/models")));
    }

    #[test]
    fn compute_deep_merges_partial_nested_object() {
        let patch = json!({ "memory_budget": { "max_bytes": 300_000_000_000_u64 } });
        let changeset = compute_changeset(&StrixdConfig::default(), &patch).expect("valid");
        assert_eq!(changeset.changes.len(), 1);
        assert_eq!(changeset.changes[0].path, "memory_budget.max_bytes");
        // reserve_bytes untouched by the partial merge.
        assert_eq!(
            changeset.merged().memory_budget.reserve_bytes,
            StrixdConfig::default().memory_budget.reserve_bytes
        );
    }

    #[test]
    fn compute_empty_patch_is_valid_and_empty() {
        let changeset = compute_changeset(&StrixdConfig::default(), &json!({})).expect("valid");
        assert_eq!(changeset.changes, Vec::<FieldChange>::new());
        assert_eq!(changeset.noop_dropped, 0);
        assert!(!changeset.requires_restart());
        assert_eq!(changeset.merged(), &StrixdConfig::default());
    }

    #[test]
    fn compute_rejects_unknown_leaf_naming_path() {
        let error = compute_changeset(&StrixdConfig::default(), &json!({ "bogus": 1 }))
            .expect_err("unknown leaf");
        match error {
            CoreError::SettingsInvalid { path, hint, .. } => {
                assert_eq!(path, "bogus");
                assert_eq!(hint, None);
            }
            other => panic!("unexpected error: {other}"),
        }
    }

    #[test]
    fn compute_rejects_null_on_required_leaf() {
        let error = compute_changeset(&StrixdConfig::default(), &json!({ "bind_addr": null }))
            .expect_err("null on required field");
        match error {
            CoreError::SettingsInvalid { path, .. } => assert_eq!(path, "bind_addr"),
            other => panic!("unexpected error: {other}"),
        }
    }

    #[test]
    fn compute_rejects_owned_elsewhere_via_custom_table() {
        // The mechanism S-25 will use: a table row owned by
        // another route refuses this surface's patch, naming
        // the owning route. (No such row exists in the real
        // table today — this proves the refusal with a
        // test-only table.)
        let mut table: Vec<SettingField> = SETTINGS_FIELDS.to_vec();
        table.push(SettingField {
            path: "assignments",
            apply_class: ApplyClass::Immediate,
            owned_by: Owner::Other("PUT /api/v1/assignments"),
        });
        let error = compute_changeset_with_table(
            &StrixdConfig::default(),
            &json!({ "assignments": { "model": "x" } }),
            &table,
        )
        .expect_err("owned elsewhere");
        match error {
            CoreError::SettingsInvalid { path, hint, .. } => {
                assert_eq!(path, "assignments.model");
                assert_eq!(hint.as_deref(), Some("PUT /api/v1/assignments"));
            }
            other => panic!("unexpected error: {other}"),
        }
    }

    #[test]
    fn compute_rejects_invalid_merged_values() {
        // Container mode without an image: validate() refuses.
        let error = compute_changeset(
            &StrixdConfig::default(),
            &json!({ "execution_mode": "container" }),
        )
        .expect_err("container without image");
        match error {
            CoreError::SettingsInvalid { path, .. } => assert_eq!(path, "execution_mode"),
            other => panic!("unexpected error: {other}"),
        }
        // Bad bind address.
        let error = compute_changeset(
            &StrixdConfig::default(),
            &json!({ "bind_addr": "not-an-addr" }),
        )
        .expect_err("bad bind");
        assert!(matches!(error, CoreError::SettingsInvalid { .. }));
        // Bad enum value.
        let error = compute_changeset(
            &StrixdConfig::default(),
            &json!({ "default_channel": "bogus" }),
        )
        .expect_err("bad enum");
        assert!(matches!(error, CoreError::SettingsInvalid { .. }));
        // Non-object patch.
        let error =
            compute_changeset(&StrixdConfig::default(), &json!(42)).expect_err("non-object");
        assert!(matches!(error, CoreError::SettingsInvalid { .. }));
    }

    #[test]
    fn deep_merge_replaces_arrays_wholesale() {
        let mut base = json!({ "items": [1, 2, 3], "nested": { "a": 1, "b": 2 } });
        deep_merge_json(&mut base, &json!({ "items": [9], "nested": { "b": 20 } }));
        assert_eq!(base, json!({ "items": [9], "nested": { "a": 1, "b": 20 } }));
    }

    #[test]
    fn writer_round_trips_and_preserves_comments() {
        let dir = unique_temp_dir("roundtrip");
        let path = dir.join("config.toml");
        // The comment sits on the SAME line-table entry being
        // changed (max_bytes) — the hardest decor case: the
        // writer must mutate the value item in place so the
        // leading comment decor on that key survives.
        let original = "# operator comment\nbind_addr = \"127.0.0.1:8080\"\n\n[memory_budget]\n# sized for this host\nmax_bytes = 1000\nreserve_bytes = 100\n";
        fs::write(&path, original).expect("seed config");
        let store = ConfigStore::new(&path);
        let current = store.load().expect("load seed");
        let changeset =
            compute_changeset(&current, &json!({ "memory_budget": { "max_bytes": 2000 } }))
                .expect("changeset");
        let written = store
            .write_if_unchanged(&current, changeset.merged())
            .expect("write");
        assert_eq!(written.memory_budget.max_bytes, 2000);
        let text = fs::read_to_string(&path).expect("read back");
        assert!(text.contains("# operator comment"), "comment lost: {text}");
        assert!(
            text.contains("# sized for this host"),
            "changed-leaf comment lost: {text}"
        );
        assert!(
            text.contains("max_bytes = 2000"),
            "new value missing: {text}"
        );
        assert_eq!(store.load().expect("reload").memory_budget.max_bytes, 2000);
        // No temp or lock leftovers.
        let leftovers: Vec<_> = fs::read_dir(&dir)
            .expect("dir")
            .filter_map(Result::ok)
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| {
                name.contains(".tmp.")
                    || name
                        .rsplit('.')
                        .next()
                        .is_some_and(|extension| extension.eq_ignore_ascii_case("lock"))
            })
            .collect();
        assert!(leftovers.is_empty(), "leftovers: {leftovers:?}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn writer_creates_missing_file_and_parent_dirs() {
        let dir = unique_temp_dir("create");
        let path = dir.join("sub").join("config.toml");
        let store = ConfigStore::new(&path);
        let after = StrixdConfig {
            memory_budget: MemoryBudget {
                max_bytes: 4242,
                reserve_bytes: 42,
            },
            ..StrixdConfig::default()
        };
        store
            .write_if_unchanged(&StrixdConfig::default(), &after)
            .expect("write");
        assert_eq!(store.load().expect("load").memory_budget.max_bytes, 4242);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn writer_conflicts_on_external_edit_between_preview_and_write() {
        let dir = unique_temp_dir("conflict");
        let path = dir.join("config.toml");
        fs::write(&path, "bind_addr = \"127.0.0.1:8080\"\n").expect("seed");
        let store = ConfigStore::new(&path);
        let previewed = store.load().expect("load");
        let changeset = compute_changeset(&previewed, &json!({ "bind_addr": "127.0.0.1:9090" }))
            .expect("changeset");
        // External edit lands after the preview.
        fs::write(&path, "bind_addr = \"127.0.0.1:7070\"\n").expect("external edit");
        let error = store
            .write_if_unchanged(&previewed, changeset.merged())
            .expect_err("must conflict");
        match error {
            ConfigWriteError::Conflict { paths } => assert_eq!(paths, vec!["bind_addr"]),
            other => panic!("unexpected error: {other}"),
        }
        // The external version is intact (no lost update).
        assert_eq!(store.load().expect("load").bind_addr, "127.0.0.1:7070");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn writer_concurrent_threads_one_wins_one_conflicts() {
        let dir = unique_temp_dir("concurrent");
        let path = dir.join("config.toml");
        fs::write(&path, "bind_addr = \"127.0.0.1:8080\"\n").expect("seed");
        let expected = ConfigStore::new(&path).load().expect("load");
        let mut after_a = expected.clone();
        after_a.bind_addr = "127.0.0.1:9001".to_string();
        let mut after_b = expected.clone();
        after_b.bind_addr = "127.0.0.1:9002".to_string();
        let results = std::thread::scope(|scope| {
            let mut handles = Vec::new();
            for after in [after_a, after_b] {
                let store = ConfigStore::new(&path);
                let expected_ref = &expected;
                handles.push(scope.spawn(move || store.write_if_unchanged(expected_ref, &after)));
            }
            handles
                .into_iter()
                .map(|handle| handle.join().expect("thread"))
                .collect::<Vec<_>>()
        });
        let oks = results.iter().filter(|r| r.is_ok()).count();
        let conflicts = results
            .iter()
            .filter(|r| matches!(r, Err(ConfigWriteError::Conflict { .. })))
            .count();
        assert_eq!((oks, conflicts), (1, 1), "{results:?}");
        let on_disk = ConfigStore::new(&path).load().expect("load");
        assert!(["127.0.0.1:9001", "127.0.0.1:9002"].contains(&on_disk.bind_addr.as_str()));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn writer_lock_busy_on_fresh_sidecar_and_steals_stale_sidecar() {
        let dir = unique_temp_dir("locking");
        let path = dir.join("config.toml");
        let store = ConfigStore::new(&path);
        let after = StrixdConfig {
            bind_addr: "127.0.0.1:9090".to_string(),
            ..StrixdConfig::default()
        };

        // Fresh sidecar held by "another process": busy, no write.
        let sidecar = lock_sidecar_path(&path);
        fs::write(&sidecar, "999999 0\n").expect("plant fresh lock");
        let error = store
            .write_if_unchanged_with_timeout(
                &StrixdConfig::default(),
                &after,
                Duration::from_millis(50),
            )
            .expect_err("fresh lock is busy");
        assert!(
            matches!(error, ConfigWriteError::LockBusy { .. }),
            "{error}"
        );
        assert!(!path.exists(), "busy write must not create the file");

        // Stale sidecar (holder killed): stolen, write lands.
        let stale = SystemTime::now() - Duration::from_secs(120);
        fs::File::open(&sidecar)
            .expect("open sidecar")
            .set_times(std::fs::FileTimes::new().set_modified(stale))
            .expect("age the lockfile");
        store
            .write_if_unchanged_with_timeout(
                &StrixdConfig::default(),
                &after,
                Duration::from_secs(2),
            )
            .expect("stale lock stolen");
        assert_eq!(store.load().expect("load").bind_addr, "127.0.0.1:9090");
        assert!(!sidecar.exists(), "lock released on drop");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn writer_readonly_dir_failure_leaves_original_byte_identical() {
        #[cfg(unix)]
        use std::os::unix::fs::PermissionsExt;
        // Fault injection: the directory becomes unwritable after
        // seeding, so the same-dir temp cannot be created. The
        // original file must survive byte-identical.
        let dir = unique_temp_dir("readonly");
        let path = dir.join("config.toml");
        let original = "bind_addr = \"127.0.0.1:8080\"\n";
        fs::write(&path, original).expect("seed");
        let store = ConfigStore::new(&path);
        let current = store.load().expect("load");
        let mut after = current.clone();
        after.bind_addr = "127.0.0.1:9090".to_string();
        #[cfg(unix)]
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o500)).expect("chmod ro");
        let result = store.write_if_unchanged(&current, &after);
        #[cfg(unix)]
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).expect("chmod back");
        // Sidecar acquisition is also in the dir, so the failure
        // surfaces there (Io or LockBusy-adjacent) — it must be an
        // error and must not touch the original.
        assert!(result.is_err(), "readonly dir write must fail");
        assert_eq!(fs::read_to_string(&path).expect("read"), original);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn writer_round_trips_startup_models_array_of_tables() {
        let dir = unique_temp_dir("startup-models");
        let path = dir.join("config.toml");
        fs::write(&path, "bind_addr = \"127.0.0.1:8080\"\n").expect("seed");
        let current = StrixdConfig::load_or_default(&path).expect("load");
        let after = StrixdConfig {
            startup_models: vec![
                crate::StartupModel {
                    model: "primary-model".to_string(),
                    primary: true,
                },
                crate::StartupModel {
                    model: "extra-model".to_string(),
                    primary: false,
                },
            ],
            ..current.clone()
        };
        let store = ConfigStore::new(&path);
        store.write_if_unchanged(&current, &after).expect("write");
        let loaded = StrixdConfig::load_or_default(&path).expect("reload");
        assert_eq!(loaded.startup_models, after.startup_models);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn leftover_temp_file_does_not_affect_load() {
        // Structural kill-9 proof: a writer killed after creating
        // its temp but before rename leaves old-or-new complete
        // files; the loader reads only the target. Simulate the
        // leftover and assert load is unaffected.
        let dir = unique_temp_dir("leftover");
        let path = dir.join("config.toml");
        fs::write(&path, "bind_addr = \"127.0.0.1:8080\"\n").expect("seed");
        let orphan = dir.join(".config.toml.tmp.999999.1-2-3");
        fs::write(&orphan, "bind_addr = \"127.0.0.1:").expect("partial temp");
        let loaded = ConfigStore::new(&path).load().expect("load ignores temp");
        assert_eq!(loaded.bind_addr, "127.0.0.1:8080");
        assert_eq!(loaded.default_channel, Channel::Nightly);
        assert_eq!(loaded.execution_mode, ExecutionMode::Native);
        let _ = fs::remove_dir_all(&dir);
    }
}
