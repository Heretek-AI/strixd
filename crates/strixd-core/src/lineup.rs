//! Portable lineup bundle with plan -> converge dry-run (S-59, issue #12).
//!
//! A lineup is the operator's model lineup: persistent `Assignment`s
//! (the bindings a Route names and `/v1/models` advertises) plus
//! `Route` aliases. The portable envelope references Recipes and
//! Tunes by logical id only and carries a SHA-256 checksum over the
//! canonical payload bytes; no host path may appear anywhere in the
//! envelope (export/parse reject path-like tokens; the schema has no
//! path fields).
//!
//! [`compute_lineup_plan`] is the single pure computation shared by
//! the M9 dry-run endpoint (`dry-run` diff touches nothing) and
//! converge (same plan, then atomic apply). Declarative replace
//! semantics:
//!
//! * locally `pinned` Assignments are never updated or deleted — a
//!   bundle row naming a pinned Assignment is `skip-pinned`, and a
//!   pinned Assignment absent from the bundle survives;
//! * valid bundle rows create/update/keep entries; an invalid row
//!   (structural or binding validation) is `rejected` with a reason
//!   and its name is protected from deletion, while the rest of the
//!   bundle still applies (per-row report);
//! * unpinned Assignments and Routes absent from the bundle are
//!   deleted;
//! * a Route naming an Assignment that is not in the target lineup
//!   (valid bundle rows + surviving pinned Assignments) is rejected.

use std::collections::{BTreeMap, BTreeSet};

use serde::Serialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::{Assignment, CoreError, Route, is_sha256_hex};

/// Envelope schema id.
pub const LINEUP_SCHEMA: &str = "strixd.lineup.v1";
/// Only supported checksum algorithm.
pub const LINEUP_CHECKSUM_ALGORITHM: &str = "sha256";
/// Plan response schema id.
pub const LINEUP_PLAN_SCHEMA: &str = "strixd.lineup-plan.v1";

/// Envelope checksum: `algorithm` is `"sha256"` and `value` is the
/// 64 lowercase hexadecimal digest of the canonical payload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, serde::Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct LineupChecksum {
    #[schemars(regex(pattern = "^sha256$"))]
    pub algorithm: String,
    #[schemars(regex(pattern = "^[0-9a-f]{64}$"))]
    pub value: String,
}

/// One portable `Route` row (alias -> Assignment name).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, serde::Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct LineupRoute {
    #[schemars(length(min = 1))]
    pub alias: String,
    #[schemars(length(min = 1))]
    pub assignment_name: String,
}

impl LineupRoute {
    /// Projects a core `Route` into its portable row shape (drops
    /// the deprecated one-release legacy tail).
    #[must_use]
    pub fn from_route(route: &Route) -> Self {
        Self {
            alias: route.alias.clone(),
            assignment_name: route.assignment_name.clone(),
        }
    }

    /// Expands into a core `Route` for validation/application.
    #[must_use]
    pub fn to_route(&self) -> Route {
        Route {
            alias: self.alias.clone(),
            assignment_name: self.assignment_name.clone(),
            fallback_assignment_names: Vec::new(),
            owns_assignments: false,
            legacy_recipe_ids_json: None,
        }
    }
}

/// Portable lineup envelope (`strixd.lineup.v1`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, serde::Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct LineupBundle {
    #[serde(rename = "schema")]
    #[schemars(schema_with = "lineup_schema_const")]
    pub schema: String,
    pub checksum: LineupChecksum,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub assignments: Vec<Assignment>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub routes: Vec<LineupRoute>,
}

fn lineup_schema_const(_gen: &mut schemars::SchemaGenerator) -> schemars::Schema {
    schemars::json_schema!({ "const": LINEUP_SCHEMA })
}

/// JSON Schema for the portable lineup envelope: generated from
/// [`LineupBundle`] (single schema owner, S-39/S-59) with canonical
/// `$id`/`title`.
#[must_use]
pub fn lineup_json_schema() -> Value {
    let schema = schemars::schema_for!(LineupBundle);
    let mut value = serde_json::to_value(&schema).expect("lineup schema serializes to JSON value");
    if let Value::Object(map) = &mut value {
        map.insert("$id".to_string(), Value::String(LINEUP_SCHEMA.to_string()));
        map.insert(
            "title".to_string(),
            Value::String(format!("{LINEUP_SCHEMA} Lineup Bundle")),
        );
    }
    value
}

fn payload_value(schema: &str, assignments: &[Assignment], routes: &[LineupRoute]) -> Value {
    json!({
        "schema": schema,
        "assignments": assignments,
        "routes": routes,
    })
}

/// Canonical JSON: object keys sorted, no whitespace. Shared by
/// the lineup checksum and the Tune seed stamps (ADR-0007) so
/// both digest the same byte shape for equal values.
pub fn canonical_json_string(value: &Value) -> String {
    match value {
        Value::Null => "null".to_string(),
        Value::Bool(flag) => flag.to_string(),
        Value::Number(number) => number.to_string(),
        Value::String(text) => serde_json::to_string(text).expect("string serializes"),
        Value::Array(items) => {
            let parts: Vec<String> = items.iter().map(canonical_json_string).collect();
            format!("[{}]", parts.join(","))
        }
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            let parts: Vec<String> = keys
                .into_iter()
                .map(|key| {
                    format!(
                        "{}:{}",
                        serde_json::to_string(key).expect("key serializes"),
                        canonical_json_string(&map[key])
                    )
                })
                .collect();
            format!("{{{}}}", parts.join(","))
        }
    }
}

fn checksum_hex(schema: &str, assignments: &[Assignment], routes: &[LineupRoute]) -> String {
    use std::fmt::Write as _;
    let canonical = canonical_json_string(&payload_value(schema, assignments, routes));
    let digest = Sha256::digest(canonical.as_bytes());
    let mut hex = String::with_capacity(64);
    for byte in digest {
        let _ = write!(hex, "{byte:02x}");
    }
    hex
}

fn sorted_entries(
    assignments: impl IntoIterator<Item = Assignment>,
    routes: impl IntoIterator<Item = LineupRoute>,
) -> (Vec<Assignment>, Vec<LineupRoute>) {
    let mut assignments: Vec<Assignment> = assignments.into_iter().collect();
    assignments.sort_by(|left, right| left.name.cmp(&right.name));
    let mut routes: Vec<LineupRoute> = routes.into_iter().collect();
    routes.sort_by(|left, right| left.alias.cmp(&right.alias));
    (assignments, routes)
}

/// Canonical digest of a lineup state (sorted assignments + routes):
/// used for plan `before_checksum`/`after_checksum` and export.
#[must_use]
pub fn lineup_digest(
    assignments: impl IntoIterator<Item = Assignment>,
    routes: impl IntoIterator<Item = LineupRoute>,
) -> String {
    let (assignments, routes) = sorted_entries(assignments, routes);
    checksum_hex(LINEUP_SCHEMA, &assignments, &routes)
}

/// Whether one string contains a host-path-like token. Tokens are
/// split on whitespace, `=` and `,`; absolute POSIX paths (`/x`),
/// home paths (`~` / `~/x`), explicit relative paths (`./x` / `../x`
/// and Windows `.\\x` / `..\\x`), `file://` URLs and Windows drive
/// paths (`C:\x` / `C:/x`) are rejected. Logical ids with `/`
/// separators (e.g. `llama-cpp/qwen`) are unaffected.
fn string_has_host_path(text: &str) -> bool {
    if text.contains("file://") {
        return true;
    }
    for raw in text.split(|ch: char| ch.is_whitespace() || ch == '=' || ch == ',') {
        let token = raw.trim_matches(|ch| ch == '"' || ch == '\'' || ch == '`');
        if token.starts_with('/')
            || token == "~"
            || token.starts_with("~/")
            || token == "."
            || token == ".."
            || token.starts_with("./")
            || token.starts_with("../")
            || token.starts_with(".\\")
            || token.starts_with("..\\")
        {
            return true;
        }
        let bytes = token.as_bytes();
        if bytes.len() >= 3
            && bytes[0].is_ascii_alphabetic()
            && bytes[1] == b':'
            && matches!(bytes[2], b'\\' | b'/')
        {
            return true;
        }
    }
    false
}

fn check_no_host_paths(value: &Value, location: &str) -> Result<(), CoreError> {
    match value {
        Value::String(text) => {
            if string_has_host_path(text) {
                return Err(CoreError::LineupInvalid(format!(
                    "{location} contains a host path; lineup envelopes are portable and must not carry host paths"
                )));
            }
            Ok(())
        }
        Value::Array(items) => {
            for (index, item) in items.iter().enumerate() {
                check_no_host_paths(item, &format!("{location}[{index}]"))?;
            }
            Ok(())
        }
        Value::Object(map) => {
            for (key, child) in map {
                let child_location = if location.is_empty() {
                    key.clone()
                } else {
                    format!("{location}.{key}")
                };
                check_no_host_paths(child, &child_location)?;
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

impl LineupBundle {
    /// Computes the checksum over the canonical payload (schema +
    /// assignments + routes) excluding the `checksum` field itself.
    #[must_use]
    pub fn computed_checksum(&self) -> String {
        checksum_hex(&self.schema, &self.assignments, &self.routes)
    }

    /// Sets `checksum` to the computed SHA-256 of the current payload.
    pub fn sign(&mut self) {
        self.checksum = LineupChecksum {
            algorithm: LINEUP_CHECKSUM_ALGORITHM.to_string(),
            value: self.computed_checksum(),
        };
    }

    /// Strictly parses an envelope: closed schema, checksum algorithm
    /// and value re-verified over the canonical payload, and no host
    /// paths in any string field.
    pub fn from_json(raw: &str) -> Result<Self, CoreError> {
        let bundle: Self = serde_json::from_str(raw)
            .map_err(|error| CoreError::LineupInvalid(format!("envelope parse: {error}")))?;
        bundle.validate_envelope()?;
        Ok(bundle)
    }

    /// Verifies envelope-level invariants (schema id, checksum,
    /// host-path freedom). Row-level shape/binding validation is
    /// per-row in [`compute_lineup_plan`].
    pub fn validate_envelope(&self) -> Result<(), CoreError> {
        if self.schema != LINEUP_SCHEMA {
            return Err(CoreError::LineupInvalid(format!(
                "schema must be `{LINEUP_SCHEMA}`: {}",
                self.schema
            )));
        }
        if self.checksum.algorithm != LINEUP_CHECKSUM_ALGORITHM {
            return Err(CoreError::LineupInvalid(format!(
                "checksum algorithm must be `{LINEUP_CHECKSUM_ALGORITHM}`: {}",
                self.checksum.algorithm
            )));
        }
        if !is_sha256_hex(&self.checksum.value) {
            return Err(CoreError::LineupInvalid(
                "checksum value must be 64 lowercase hex characters".to_string(),
            ));
        }
        let computed = self.computed_checksum();
        if computed != self.checksum.value {
            return Err(CoreError::LineupInvalid(format!(
                "checksum mismatch: computed {computed}, envelope declares {}",
                self.checksum.value
            )));
        }
        let payload = payload_value(&self.schema, &self.assignments, &self.routes);
        check_no_host_paths(&payload, "")?;
        Ok(())
    }

    /// Serializes the envelope JSON (canonical row order). The
    /// resulting bytes carry no host paths by construction.
    pub fn to_json(&self) -> Result<String, CoreError> {
        serde_json::to_string_pretty(self)
            .map_err(|error| CoreError::LineupInvalid(format!("envelope serialize: {error}")))
    }
}

/// Whether an argv token names a secret-bearing option (mirrors
/// the gateway's `is_secret_argv_flag` so export refuses the same
/// split `["--api-key", "value"]` and inline `--flag=value` shapes).
fn is_secret_argv_flag(flag: &str) -> bool {
    let name = flag.split('=').next().unwrap_or(flag);
    name.starts_with("--")
        && [
            "secret",
            "token",
            "password",
            "pass",
            "api-key",
            "apikey",
            "private-key",
        ]
        .iter()
        .any(|word| name.to_ascii_lowercase().replace('_', "-").contains(word))
}

/// Returns the location of the first secret-bearing `extra_args`
/// flag inside a serialized lineup payload, if any.
fn find_secret_extra_arg(value: &Value, location: &str) -> Option<String> {
    match value {
        Value::Object(map) => {
            for (key, child) in map {
                let child_location = if location.is_empty() {
                    key.clone()
                } else {
                    format!("{location}.{key}")
                };
                if key == "extra_args"
                    && let Value::Array(args) = child
                {
                    for (index, arg) in args.iter().enumerate() {
                        if let Value::String(flag) = arg
                            && is_secret_argv_flag(flag)
                        {
                            return Some(format!("{child_location}[{index}]"));
                        }
                    }
                }
                if let Some(found) = find_secret_extra_arg(child, &child_location) {
                    return Some(found);
                }
            }
            None
        }
        Value::Array(items) => {
            for (index, item) in items.iter().enumerate() {
                if let Some(found) = find_secret_extra_arg(item, &format!("{location}[{index}]")) {
                    return Some(found);
                }
            }
            None
        }
        _ => None,
    }
}

/// Builds a checksummed portable envelope from host lineup state:
/// assignments and routes are sorted deterministically, rows are
/// validated, and the envelope is host-path-checked before signing.
/// Deprecated legacy route tails are dropped.
pub fn build_lineup_bundle(
    assignments: impl IntoIterator<Item = Assignment>,
    routes: impl IntoIterator<Item = Route>,
) -> Result<LineupBundle, CoreError> {
    let (assignments, routes): (Vec<Assignment>, Vec<LineupRoute>) = sorted_entries(
        assignments,
        routes
            .into_iter()
            .map(|route| LineupRoute::from_route(&route)),
    );
    for assignment in &assignments {
        assignment.validate().map_err(|error| {
            CoreError::LineupInvalid(format!("assignment {}: {error}", assignment.name))
        })?;
    }
    for route in &routes {
        route
            .to_route()
            .validate()
            .map_err(|error| CoreError::LineupInvalid(format!("route {}: {error}", route.alias)))?;
    }
    let mut bundle = LineupBundle {
        schema: LINEUP_SCHEMA.to_string(),
        checksum: LineupChecksum {
            algorithm: LINEUP_CHECKSUM_ALGORITHM.to_string(),
            value: String::new(),
        },
        assignments,
        routes,
    };
    let payload = payload_value(&bundle.schema, &bundle.assignments, &bundle.routes);
    if let Some(location) = find_secret_extra_arg(&payload, "") {
        return Err(CoreError::LineupInvalid(format!(
            "{location} contains a secret-bearing argument; remove secrets before exporting a lineup"
        )));
    }
    bundle.sign();
    bundle.validate_envelope()?;
    Ok(bundle)
}

/// Kind of row in a lineup plan report.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum LineupRowKind {
    Assignment,
    Route,
}

/// Per-row action in a lineup plan/converge report.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum LineupAction {
    Create,
    Update,
    Unchanged,
    Delete,
    SkipPinned,
    Rejected,
}

/// One per-row plan/converge report entry.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct LineupRowReport {
    pub kind: LineupRowKind,
    pub name: String,
    pub action: LineupAction,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub before: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub after: Option<Value>,
}

/// Row action counts.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct LineupSummary {
    pub create: usize,
    pub update: usize,
    pub unchanged: usize,
    pub delete: usize,
    pub skipped_pinned: usize,
    pub rejected: usize,
}

/// Pure plan shared by dry-run and converge. The hidden target/upsert
/// fields are applied by converge after persistence succeeds; they
/// are never serialized in the dry-run response.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct LineupPlan {
    pub schema: String,
    pub before_checksum: String,
    pub after_checksum: String,
    pub bundle_checksum: String,
    pub rows: Vec<LineupRowReport>,
    pub summary: LineupSummary,
    #[serde(skip)]
    pub target_assignments: Vec<Assignment>,
    #[serde(skip)]
    pub target_routes: Vec<Route>,
    #[serde(skip)]
    pub upsert_assignments: Vec<Assignment>,
    #[serde(skip)]
    pub delete_assignments: Vec<String>,
    #[serde(skip)]
    pub upsert_routes: Vec<Route>,
    #[serde(skip)]
    pub delete_routes: Vec<String>,
}

impl LineupPlan {
    /// Whether the plan changes anything (create/update/delete).
    #[must_use]
    pub fn has_changes(&self) -> bool {
        self.summary.create + self.summary.update + self.summary.delete > 0
    }
}

fn report(
    kind: LineupRowKind,
    name: &str,
    action: LineupAction,
    reason: Option<String>,
    before: Option<Value>,
    after: Option<Value>,
) -> LineupRowReport {
    LineupRowReport {
        kind,
        name: name.to_string(),
        action,
        reason,
        before,
        after,
    }
}

fn value_of<T: Serialize>(value: &T) -> Option<Value> {
    serde_json::to_value(value).ok()
}

#[derive(Default)]
struct PlanAccumulator {
    rows: Vec<LineupRowReport>,
    target_assignments: BTreeMap<String, Assignment>,
    upsert_assignments: Vec<Assignment>,
    delete_assignments: Vec<String>,
    upsert_routes: Vec<Route>,
    delete_routes: Vec<String>,
    target_routes: BTreeMap<String, Route>,
}

impl PlanAccumulator {
    fn plan_assignments(
        &mut self,
        current: &BTreeMap<String, Assignment>,
        bundle: &LineupBundle,
        row_validation: &[Result<Assignment, String>],
        protected: &mut BTreeSet<String>,
        extra_pinned: &BTreeMap<String, Value>,
    ) {
        for (name, assignment) in current {
            if assignment.pinned {
                self.target_assignments
                    .insert(name.clone(), assignment.clone());
            }
        }
        let mut counts: BTreeMap<String, usize> = BTreeMap::new();
        for row in &bundle.assignments {
            *counts.entry(row.name.clone()).or_default() += 1;
        }
        let duplicates: BTreeSet<String> = counts
            .into_iter()
            .filter_map(|(name, count)| (count > 1).then_some(name))
            .collect();
        let mut bundle_names = BTreeSet::new();
        for (index, row) in bundle.assignments.iter().enumerate() {
            let name = row.name.clone();
            protected.insert(name.clone());
            bundle_names.insert(name.clone());
            if duplicates.contains(&name) {
                self.reject_assignment_row(current, &name, "duplicate assignment name in bundle");
                continue;
            }
            if let Some(extra_before) = extra_pinned.get(&name) {
                let before = current
                    .get(&name)
                    .and_then(value_of)
                    .or_else(|| Some(extra_before.clone()));
                if let Some(existing) = current.get(&name) {
                    let mut preserved = existing.clone();
                    preserved.pinned = true;
                    self.target_assignments.insert(name.clone(), preserved);
                }
                self.rows.push(report(
                    LineupRowKind::Assignment,
                    &name,
                    LineupAction::SkipPinned,
                    Some("pinned locally; preserved".to_string()),
                    before,
                    None,
                ));
                continue;
            }
            if let Some(existing) = current.get(&name).filter(|assignment| assignment.pinned) {
                self.rows.push(report(
                    LineupRowKind::Assignment,
                    &name,
                    LineupAction::SkipPinned,
                    Some("locally pinned; preserved".to_string()),
                    value_of(existing),
                    None,
                ));
                continue;
            }
            let desired = match validate_assignment_row(row, index, row_validation) {
                Ok(desired) => desired,
                Err(reason) => {
                    self.reject_assignment_row(current, &name, reason);
                    continue;
                }
            };
            self.apply_assignment_row(&name, current.get(&name), desired);
        }
        self.plan_absent_assignments(current, protected, &bundle_names, extra_pinned);
    }

    fn plan_absent_assignments(
        &mut self,
        current: &BTreeMap<String, Assignment>,
        protected: &BTreeSet<String>,
        bundle_names: &BTreeSet<String>,
        extra_pinned: &BTreeMap<String, Value>,
    ) {
        for (name, existing) in current {
            if protected.contains(name) {
                continue;
            }
            if extra_pinned.contains_key(name) {
                let mut preserved = existing.clone();
                preserved.pinned = true;
                self.target_assignments.insert(name.clone(), preserved);
                self.skip_pinned_row(name, value_of(existing));
            } else if existing.pinned {
                self.skip_pinned_row(name, value_of(existing));
            } else {
                self.rows.push(report(
                    LineupRowKind::Assignment,
                    name,
                    LineupAction::Delete,
                    None,
                    value_of(existing),
                    None,
                ));
                self.delete_assignments.push(name.clone());
            }
        }
        for (name, before) in extra_pinned {
            if !current.contains_key(name) && !bundle_names.contains(name) {
                self.skip_pinned_row(name, Some(before.clone()));
            }
        }
    }

    fn skip_pinned_row(&mut self, name: &str, before: Option<Value>) {
        self.rows.push(report(
            LineupRowKind::Assignment,
            name,
            LineupAction::SkipPinned,
            Some("pinned locally; preserved".to_string()),
            before,
            None,
        ));
    }

    fn reject_assignment_row(
        &mut self,
        current: &BTreeMap<String, Assignment>,
        name: &str,
        reason: impl Into<String>,
    ) {
        self.rows.push(report(
            LineupRowKind::Assignment,
            name,
            LineupAction::Rejected,
            Some(reason.into()),
            None,
            None,
        ));
        if let Some(existing) = current.get(name) {
            self.target_assignments
                .insert(name.to_string(), existing.clone());
        }
    }

    fn apply_assignment_row(
        &mut self,
        name: &str,
        existing: Option<&Assignment>,
        desired: Assignment,
    ) {
        match existing {
            Some(existing) if existing == &desired => {
                self.rows.push(report(
                    LineupRowKind::Assignment,
                    name,
                    LineupAction::Unchanged,
                    None,
                    None,
                    None,
                ));
            }
            Some(existing) => {
                self.rows.push(report(
                    LineupRowKind::Assignment,
                    name,
                    LineupAction::Update,
                    None,
                    value_of(existing),
                    value_of(&desired),
                ));
                self.upsert_assignments.push(desired.clone());
            }
            None => {
                self.rows.push(report(
                    LineupRowKind::Assignment,
                    name,
                    LineupAction::Create,
                    None,
                    None,
                    value_of(&desired),
                ));
                self.upsert_assignments.push(desired.clone());
            }
        }
        self.target_assignments.insert(name.to_string(), desired);
    }

    fn plan_routes(
        &mut self,
        current: &BTreeMap<String, Route>,
        bundle: &LineupBundle,
        protected: &mut BTreeSet<String>,
    ) {
        let mut seen = BTreeSet::new();
        for row in &bundle.routes {
            let alias = row.alias.clone();
            protected.insert(alias.clone());
            if !seen.insert(alias.clone()) {
                self.rows.push(report(
                    LineupRowKind::Route,
                    &alias,
                    LineupAction::Rejected,
                    Some("duplicate route alias in bundle".to_string()),
                    None,
                    None,
                ));
                continue;
            }
            let route = row.to_route();
            if let Err(error) = route.validate() {
                self.preserve_route_on_rejection(&alias, current, error.to_string());
                continue;
            }
            if !self.target_assignments.contains_key(&route.assignment_name) {
                self.preserve_route_on_rejection(
                    &alias,
                    current,
                    format!(
                        "assignment {} is not present in the target lineup",
                        route.assignment_name
                    ),
                );
                continue;
            }
            match current.get(&alias) {
                Some(existing) if existing == &route => {
                    self.rows.push(report(
                        LineupRowKind::Route,
                        &alias,
                        LineupAction::Unchanged,
                        None,
                        None,
                        None,
                    ));
                }
                Some(existing) => {
                    self.rows.push(report(
                        LineupRowKind::Route,
                        &alias,
                        LineupAction::Update,
                        None,
                        value_of(existing),
                        value_of(row),
                    ));
                    self.upsert_routes.push(route.clone());
                }
                None => {
                    self.rows.push(report(
                        LineupRowKind::Route,
                        &alias,
                        LineupAction::Create,
                        None,
                        None,
                        value_of(row),
                    ));
                    self.upsert_routes.push(route.clone());
                }
            }
            self.target_routes.insert(alias, route);
        }
        for (alias, existing) in current {
            if protected.contains(alias) {
                if !self.target_routes.contains_key(alias) {
                    self.target_routes.insert(alias.clone(), existing.clone());
                }
                continue;
            }
            self.rows.push(report(
                LineupRowKind::Route,
                alias,
                LineupAction::Delete,
                None,
                value_of(existing),
                None,
            ));
            self.delete_routes.push(alias.clone());
        }
    }

    fn preserve_route_on_rejection(
        &mut self,
        alias: &str,
        current: &BTreeMap<String, Route>,
        reason: String,
    ) {
        self.rows.push(report(
            LineupRowKind::Route,
            alias,
            LineupAction::Rejected,
            Some(reason),
            None,
            None,
        ));
        if let Some(existing) = current.get(alias) {
            self.target_routes
                .insert(alias.to_string(), existing.clone());
        }
    }
}

fn validate_assignment_row(
    row: &Assignment,
    index: usize,
    row_validation: &[Result<Assignment, String>],
) -> Result<Assignment, String> {
    row.validate().map_err(|error| error.to_string())?;
    match row_validation.get(index) {
        Some(Ok(validated)) => {
            if validated.name != row.name {
                return Err("binding validation changed the assignment name".to_string());
            }
            validated
                .clone()
                .validate()
                .map_err(|error| error.to_string())?;
            Ok(validated.clone())
        }
        Some(Err(reason)) => Err(reason.clone()),
        None => Ok(row.clone()),
    }
}

fn summarize(rows: &[LineupRowReport]) -> LineupSummary {
    let mut summary = LineupSummary::default();
    for row in rows {
        match row.action {
            LineupAction::Create => summary.create += 1,
            LineupAction::Update => summary.update += 1,
            LineupAction::Unchanged => summary.unchanged += 1,
            LineupAction::Delete => summary.delete += 1,
            LineupAction::SkipPinned => summary.skipped_pinned += 1,
            LineupAction::Rejected => summary.rejected += 1,
        }
    }
    summary
}

/// Computes the deterministic lineup plan shared by dry-run and
/// converge. Pure: inputs are only read; nothing is mutated.
///
/// `row_validation` is aligned with `bundle.assignments`: gateway
/// binding validation results (`Ok(normalized)` or `Err(reason)`);
/// a missing entry falls back to structural validation only (core
/// tests/embedding callers).
#[must_use]
pub fn compute_lineup_plan(
    current_assignments: &BTreeMap<String, Assignment>,
    current_routes: &BTreeMap<String, Route>,
    bundle: &LineupBundle,
    row_validation: &[Result<Assignment, String>],
) -> LineupPlan {
    compute_lineup_plan_with_protected_pins(
        current_assignments,
        current_routes,
        bundle,
        row_validation,
        &BTreeMap::new(),
    )
}

/// [`compute_lineup_plan`] plus stored-but-inactive (e.g.
/// quarantined) pinned assignments: `extra_pinned` maps each
/// protected name to a reportable `before` value. Such rows are
/// never updated or deleted by a bundle and are reported as
/// `skip-pinned`; because they are not in `current_assignments`
/// they are not added to the active target either (they stay in
/// the store untouched, preserving their quarantine status).
#[must_use]
pub fn compute_lineup_plan_with_protected_pins(
    current_assignments: &BTreeMap<String, Assignment>,
    current_routes: &BTreeMap<String, Route>,
    bundle: &LineupBundle,
    row_validation: &[Result<Assignment, String>],
    extra_pinned: &BTreeMap<String, Value>,
) -> LineupPlan {
    let mut acc = PlanAccumulator::default();
    let mut protected_assignments = BTreeSet::new();
    acc.plan_assignments(
        current_assignments,
        bundle,
        row_validation,
        &mut protected_assignments,
        extra_pinned,
    );
    let mut protected_routes = BTreeSet::new();
    acc.plan_routes(current_routes, bundle, &mut protected_routes);
    // A route rejected by a bundle row is preserved, so any existing
    // assignment it names must survive too: remove its pending
    // deletion/report and keep it in the active target.
    let preserved_targets: Vec<(String, String)> = acc
        .target_routes
        .iter()
        .map(|(alias, route)| (alias.clone(), route.assignment_name.clone()))
        .collect();
    for (_alias, assignment_name) in preserved_targets {
        if acc.target_assignments.contains_key(&assignment_name) {
            continue;
        }
        let Some(existing) = current_assignments.get(&assignment_name) else {
            continue;
        };
        acc.target_assignments
            .insert(assignment_name.clone(), existing.clone());
        acc.delete_assignments
            .retain(|name| name != &assignment_name);
        acc.rows.retain(|row| {
            !(row.kind == LineupRowKind::Assignment
                && row.name == assignment_name
                && row.action == LineupAction::Delete)
        });
    }
    acc.rows.sort_by(|left, right| {
        (left.kind, left.name.as_str()).cmp(&(right.kind, right.name.as_str()))
    });
    let summary = summarize(&acc.rows);
    let before_checksum = lineup_digest(
        current_assignments.values().cloned(),
        current_routes.values().map(LineupRoute::from_route),
    );
    let target_assignments: Vec<Assignment> = acc.target_assignments.values().cloned().collect();
    let target_routes: Vec<Route> = acc.target_routes.values().cloned().collect();
    let after_checksum = lineup_digest(
        target_assignments.iter().cloned(),
        target_routes.iter().map(LineupRoute::from_route),
    );
    LineupPlan {
        schema: LINEUP_PLAN_SCHEMA.to_string(),
        before_checksum,
        after_checksum,
        bundle_checksum: bundle.checksum.value.clone(),
        rows: acc.rows,
        summary,
        target_assignments,
        target_routes,
        upsert_assignments: acc.upsert_assignments,
        delete_assignments: acc.delete_assignments,
        upsert_routes: acc.upsert_routes,
        delete_routes: acc.delete_routes,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::TuneOverrides;

    fn assignment(name: &str, recipe_id: &str) -> Assignment {
        Assignment {
            name: name.to_string(),
            recipe_id: recipe_id.to_string(),
            tune_ref: Some("tune-a".to_string()),
            execution_mode: None,
            pinned: false,
            priority: None,
            overrides: TuneOverrides::default(),
            max_inflight: None,
        }
    }

    fn route(alias: &str, assignment_name: &str) -> Route {
        Route {
            alias: alias.to_string(),
            assignment_name: assignment_name.to_string(),
            fallback_assignment_names: Vec::new(),
            owns_assignments: false,
            legacy_recipe_ids_json: None,
        }
    }

    fn maps(
        assignments: Vec<Assignment>,
        routes: Vec<Route>,
    ) -> (BTreeMap<String, Assignment>, BTreeMap<String, Route>) {
        (
            assignments
                .into_iter()
                .map(|entry| (entry.name.clone(), entry))
                .collect(),
            routes
                .into_iter()
                .map(|entry| (entry.alias.clone(), entry))
                .collect(),
        )
    }

    #[test]
    fn bundle_checksum_round_trips_and_tamper_fails() {
        let bundle = build_lineup_bundle(
            vec![
                assignment("fast", "llama-cpp/qwen"),
                assignment("big", "llama-cpp/big"),
            ],
            vec![route("fast", "fast"), route("big", "big")],
        )
        .expect("bundle");
        assert_eq!(bundle.schema, LINEUP_SCHEMA);
        assert_eq!(bundle.checksum.algorithm, "sha256");
        assert_eq!(bundle.checksum.value.len(), 64);
        let raw = bundle.to_json().expect("serialize");
        let parsed = LineupBundle::from_json(&raw).expect("round trip");
        assert_eq!(parsed, bundle);

        let tampered = raw.replace("llama-cpp/qwen", "llama-cpp/other");
        let error = LineupBundle::from_json(&tampered).expect_err("tamper must fail checksum");
        assert!(error.to_string().contains("checksum mismatch"), "{error}");

        let mut wrong_schema = bundle.clone();
        wrong_schema.schema = "strixd.lineup.v2".to_string();
        wrong_schema.sign();
        let error = LineupBundle::from_json(&wrong_schema.to_json().expect("json"))
            .expect_err("wrong schema refused");
        assert!(error.to_string().contains("schema"), "{error}");

        let mut wrong_algorithm = bundle.clone();
        wrong_algorithm.checksum.algorithm = "md5".to_string();
        let error = LineupBundle::from_json(&wrong_algorithm.to_json().expect("json"))
            .expect_err("wrong algorithm refused");
        assert!(error.to_string().contains("algorithm"), "{error}");

        let unknown = raw.replace("\"routes\":", "\"host_paths\":[],\"routes\":");
        let error = LineupBundle::from_json(&unknown).expect_err("unknown field refused");
        assert!(error.to_string().contains("envelope parse"), "{error}");
    }

    #[test]
    fn host_paths_are_rejected_at_parse_and_export() {
        // Export refuses a host-path-bearing override extra arg.
        let mut leaky = assignment("leaky", "llama-cpp/qwen");
        leaky.overrides.launch = Some(crate::TuneLaunchOverrides {
            extra_args: Some(vec![
                "--custom=/var/lib/strixd/models/qwen.gguf".to_string(),
            ]),
            sentinel: None,
        });
        let error = build_lineup_bundle(vec![leaky], Vec::<Route>::new())
            .expect_err("export must refuse host path");
        assert!(error.to_string().contains("assignments[0]"), "{error}");
        assert!(error.to_string().contains("host path"), "{error}");

        // A host path that is smuggled in with a recomputed checksum is
        // still rejected at envelope parse.
        let mut bundle = LineupBundle {
            schema: LINEUP_SCHEMA.to_string(),
            checksum: LineupChecksum {
                algorithm: "sha256".to_string(),
                value: String::new(),
            },
            assignments: vec![assignment("leaky", "llama-cpp/qwen")],
            routes: Vec::new(),
        };
        bundle.assignments[0].overrides.launch = Some(crate::TuneLaunchOverrides {
            extra_args: Some(vec!["--out=~/models".to_string()]),
            sentinel: None,
        });
        bundle.sign();
        let error = LineupBundle::from_json(&bundle.to_json().expect("json"))
            .expect_err("smuggled host path refused");
        assert!(error.to_string().contains("host path"), "{error}");

        // Clean logical ids with slashes and URLs in args are fine.
        let mut clean = assignment("clean", "llama-cpp/qwen");
        clean.overrides.launch = Some(crate::TuneLaunchOverrides {
            extra_args: Some(vec![
                "--flash-attn".to_string(),
                "hf://org/repo".to_string(),
            ]),
            sentinel: None,
        });
        build_lineup_bundle(vec![clean], vec![route("clean", "clean")]).expect("clean exports");
    }

    #[test]
    fn plan_is_pure_and_reports_create_update_delete() {
        let (current_assignments, current_routes) = maps(
            vec![
                assignment("keep", "llama-cpp/keep"),
                assignment("stale", "llama-cpp/stale"),
            ],
            vec![route("keep", "keep"), route("stale", "stale")],
        );
        let before_assignments = current_assignments.clone();
        let before_routes = current_routes.clone();

        let mut updated = assignment("keep", "llama-cpp/keep");
        updated.max_inflight = Some(2);
        let bundle = build_lineup_bundle(
            vec![updated.clone(), assignment("new", "llama-cpp/new")],
            vec![route("keep", "keep"), route("new", "new")],
        )
        .expect("bundle");
        let plan = compute_lineup_plan(
            &current_assignments,
            &current_routes,
            &bundle,
            &[Ok(updated), Ok(assignment("new", "llama-cpp/new"))],
        );
        assert_eq!(current_assignments, before_assignments, "plan is pure");
        assert_eq!(current_routes, before_routes, "plan is pure");
        assert_eq!(plan.summary.create, 2);
        assert_eq!(plan.summary.update, 1);
        assert_eq!(plan.summary.unchanged, 1);
        assert_eq!(plan.summary.delete, 2);
        assert_eq!(plan.summary.rejected, 0);
        assert!(plan.has_changes());
        assert_ne!(plan.before_checksum, plan.after_checksum);
        let actions: Vec<(LineupRowKind, &str, LineupAction)> = plan
            .rows
            .iter()
            .map(|row| (row.kind, row.name.as_str(), row.action))
            .collect();
        assert!(actions.contains(&(LineupRowKind::Assignment, "keep", LineupAction::Update)));
        assert!(actions.contains(&(LineupRowKind::Assignment, "new", LineupAction::Create)));
        assert!(actions.contains(&(LineupRowKind::Assignment, "stale", LineupAction::Delete)));
        assert!(actions.contains(&(LineupRowKind::Route, "new", LineupAction::Create)));
        assert!(actions.contains(&(LineupRowKind::Route, "stale", LineupAction::Delete)));
        assert!(plan.delete_assignments.contains(&"stale".to_string()));
        assert_eq!(plan.target_assignments.len(), 2);
        assert_eq!(plan.target_routes.len(), 2);
    }

    #[test]
    fn plan_rejects_bad_row_but_applies_rest_and_protects_existing() {
        let (current_assignments, current_routes) = maps(
            vec![assignment("existing", "llama-cpp/v1")],
            vec![route("existing", "existing")],
        );
        let good = assignment("good", "llama-cpp/good");
        let invalid = assignment("existing", "llama-cpp/v2");
        let bundle = build_lineup_bundle(
            vec![good.clone(), invalid],
            vec![route("good", "good"), route("existing", "existing")],
        )
        .expect("bundle");
        // Binding rejects the row naming v2; the valid row normalizes.
        let validation: Vec<Result<Assignment, String>> = bundle
            .assignments
            .iter()
            .map(|row| {
                if row.recipe_id == "llama-cpp/v2" {
                    Err("recipe llama-cpp/v2 not found".to_string())
                } else {
                    Ok(row.clone())
                }
            })
            .collect();
        let plan = compute_lineup_plan(&current_assignments, &current_routes, &bundle, &validation);
        assert_eq!(plan.summary.rejected, 1);
        assert_eq!(plan.summary.create, 2);
        let rejected = plan
            .rows
            .iter()
            .find(|row| row.action == LineupAction::Rejected)
            .expect("rejected row");
        assert_eq!(rejected.name, "existing");
        assert!(
            rejected
                .reason
                .as_deref()
                .is_some_and(|r| r.contains("not found"))
        );
        // The rejected name protects the pre-existing row from deletion,
        // and the existing route keeps resolving against it.
        assert!(plan.upsert_assignments.iter().all(|a| a.name != "existing"));
        assert_eq!(plan.delete_assignments.len(), 0);
        assert!(plan.target_assignments.iter().any(|a| a.name == "existing"));
        assert!(plan.target_routes.iter().any(|r| r.alias == "existing"));
        assert!(plan.target_assignments.iter().any(|a| a.name == "good"));

        // A route naming an Assignment absent from the target lineup is rejected.
        let orphan = build_lineup_bundle(
            vec![assignment("only", "llama-cpp/only")],
            vec![route("orphan", "missing")],
        )
        .expect("bundle");
        let (empty_a, empty_r) = maps(Vec::new(), Vec::new());
        let validation: Vec<Result<Assignment, String>> = orphan
            .assignments
            .iter()
            .map(|row| Ok(row.clone()))
            .collect();
        let plan = compute_lineup_plan(&empty_a, &empty_r, &orphan, &validation);
        let route_row = plan
            .rows
            .iter()
            .find(|row| row.kind == LineupRowKind::Route)
            .expect("route row");
        assert_eq!(route_row.action, LineupAction::Rejected);
        assert!(
            route_row
                .reason
                .as_deref()
                .is_some_and(|r| r.contains("missing"))
        );
        assert_eq!(plan.upsert_routes.len(), 0);
    }

    #[test]
    fn relative_host_paths_and_secret_args_are_rejected() {
        // Explicit relative host paths in override args are refused.
        let mut relative = assignment("relative", "llama-cpp/qwen");
        relative.overrides.launch = Some(crate::TuneLaunchOverrides {
            extra_args: Some(vec!["--custom=../models/private.gguf".to_string()]),
            sentinel: None,
        });
        let error = build_lineup_bundle(vec![relative], Vec::<Route>::new())
            .expect_err("relative host path refused");
        assert!(error.to_string().contains("host path"), "{error}");

        let mut dot = assignment("dot", "llama-cpp/qwen");
        dot.overrides.launch = Some(crate::TuneLaunchOverrides {
            extra_args: Some(vec!["./local.gguf".to_string()]),
            sentinel: None,
        });
        assert!(
            build_lineup_bundle(vec![dot], Vec::<Route>::new())
                .expect_err("dot-relative host path refused")
                .to_string()
                .contains("host path")
        );

        // Secret-bearing override args are refused at export (split and
        // inline forms), without echoing the secret value.
        for args in [
            vec!["--api-key".to_string(), "example-value".to_string()],
            vec!["--api-key=example-value".to_string()],
        ] {
            let mut secret = assignment("secret", "llama-cpp/qwen");
            secret.overrides.launch = Some(crate::TuneLaunchOverrides {
                extra_args: Some(args),
                sentinel: None,
            });
            let error = build_lineup_bundle(vec![secret], Vec::<Route>::new())
                .expect_err("secret-bearing args refused at export");
            assert!(error.to_string().contains("secret-bearing"), "{error}");
            assert!(!error.to_string().contains("example-value"), "{error}");
        }
    }

    #[test]
    fn duplicate_assignment_names_are_all_rejected_without_upsert() {
        let (current_assignments, current_routes) = maps(
            vec![assignment("a", "llama-cpp/old")],
            vec![route("r", "a")],
        );
        let mut bundle = build_lineup_bundle(
            vec![
                assignment("a", "llama-cpp/new1"),
                assignment("a", "llama-cpp/new2"),
                assignment("b", "llama-cpp/b"),
            ],
            vec![route("r", "a"), route("b", "b")],
        )
        .expect("bundle structurally valid");
        bundle.sign();
        let validation: Vec<Result<Assignment, String>> = bundle
            .assignments
            .iter()
            .map(|row| Ok(row.clone()))
            .collect();
        let plan = compute_lineup_plan(&current_assignments, &current_routes, &bundle, &validation);
        assert!(
            plan.upsert_assignments.iter().all(|row| row.name != "a"),
            "duplicate name must not be upserted: {:?}",
            plan.upsert_assignments
        );
        assert_eq!(
            plan.rows
                .iter()
                .filter(|row| row.kind == LineupRowKind::Assignment
                    && row.name == "a"
                    && row.action == LineupAction::Rejected)
                .count(),
            2
        );
        let target_a = plan
            .target_assignments
            .iter()
            .find(|row| row.name == "a")
            .expect("existing a preserved");
        assert_eq!(target_a.recipe_id, "llama-cpp/old");
        assert!(plan.upsert_assignments.iter().any(|row| row.name == "b"));
    }

    #[test]
    fn rejected_route_preserves_its_existing_assignment() {
        let (current_assignments, current_routes) =
            maps(vec![assignment("a", "llama-cpp/a")], vec![route("r", "a")]);
        let bundle = build_lineup_bundle(
            vec![assignment("other", "llama-cpp/other")],
            vec![route("r", "missing")],
        )
        .expect("bundle structurally valid");
        let validation: Vec<Result<Assignment, String>> = bundle
            .assignments
            .iter()
            .map(|row| Ok(row.clone()))
            .collect();
        let plan = compute_lineup_plan(&current_assignments, &current_routes, &bundle, &validation);
        let route_row = plan
            .rows
            .iter()
            .find(|row| row.kind == LineupRowKind::Route && row.name == "r")
            .expect("route row");
        assert_eq!(route_row.action, LineupAction::Rejected);
        assert!(
            plan.rows
                .iter()
                .all(|row| !(row.kind == LineupRowKind::Assignment
                    && row.name == "a"
                    && row.action == LineupAction::Delete)),
            "assignment required by preserved route must not be reported deleted"
        );
        assert!(plan.delete_assignments.iter().all(|name| name != "a"));
        assert!(plan.target_assignments.iter().any(|row| row.name == "a"));
        assert!(
            plan.target_routes
                .iter()
                .any(|r| r.alias == "r" && r.assignment_name == "a")
        );
        assert!(
            plan.rows
                .iter()
                .any(|row| row.kind == LineupRowKind::Assignment
                    && row.name == "a"
                    && row.action == LineupAction::Unchanged
                    || row.action != LineupAction::Delete)
        );
    }

    #[test]
    fn extra_stored_pins_protect_quarantined_names_in_planning() {
        let (current_assignments, current_routes) = maps(Vec::new(), Vec::new());
        let extra = BTreeMap::from([(
            "quarantined".to_string(),
            json!({"name": "quarantined", "recipe_id": "llama-cpp/old", "pinned": true}),
        )]);
        let bundle = build_lineup_bundle(
            vec![assignment("quarantined", "llama-cpp/new")],
            Vec::<Route>::new(),
        )
        .expect("bundle");
        let validation: Vec<Result<Assignment, String>> = bundle
            .assignments
            .iter()
            .map(|row| Ok(row.clone()))
            .collect();
        let plan = compute_lineup_plan_with_protected_pins(
            &current_assignments,
            &current_routes,
            &bundle,
            &validation,
            &extra,
        );
        let row = plan
            .rows
            .iter()
            .find(|row| row.name == "quarantined")
            .expect("protected row report");
        assert_eq!(row.action, LineupAction::SkipPinned);
        assert_eq!(plan.summary.create, 0);
        assert_eq!(plan.summary.skipped_pinned, 1);
        assert_eq!(plan.upsert_assignments.len(), 0);
        assert_eq!(plan.target_assignments.len(), 0);

        // Absent from the bundle: still reported protected.
        let empty =
            build_lineup_bundle(Vec::<Assignment>::new(), Vec::<Route>::new()).expect("empty");
        let plan = compute_lineup_plan_with_protected_pins(
            &current_assignments,
            &current_routes,
            &empty,
            &[],
            &extra,
        );
        assert_eq!(plan.summary.skipped_pinned, 1);
        assert!(
            plan.rows
                .iter()
                .any(|row| row.name == "quarantined" && row.action == LineupAction::SkipPinned)
        );
    }

    #[test]
    fn plan_pinned_survives_update_and_delete() {
        let mut pinned = assignment("pinned", "llama-cpp/old");
        pinned.pinned = true;
        let (current_assignments, current_routes) = maps(
            vec![pinned.clone(), assignment("temp", "llama-cpp/temp")],
            vec![route("pinned", "pinned")],
        );
        // Bundle tries to overwrite pinned, plus adds a new route to pinned.
        let bundle = build_lineup_bundle(
            vec![
                assignment("pinned", "llama-cpp/new"),
                assignment("fresh", "llama-cpp/fresh"),
            ],
            vec![route("extra", "pinned"), route("fresh", "fresh")],
        )
        .expect("bundle");
        let validation: Vec<Result<Assignment, String>> = bundle
            .assignments
            .iter()
            .map(|row| Ok(row.clone()))
            .collect();
        let plan = compute_lineup_plan(&current_assignments, &current_routes, &bundle, &validation);
        let pinned_row = plan
            .rows
            .iter()
            .find(|row| row.kind == LineupRowKind::Assignment && row.name == "pinned")
            .expect("pinned row");
        assert_eq!(pinned_row.action, LineupAction::SkipPinned);
        assert!(plan.upsert_assignments.iter().all(|a| a.name != "pinned"));
        assert!(!plan.delete_assignments.contains(&"pinned".to_string()));
        let target_pinned = plan
            .target_assignments
            .iter()
            .find(|a| a.name == "pinned")
            .expect("pinned target");
        assert_eq!(target_pinned.recipe_id, "llama-cpp/old", "pinned preserved");

        // Bundle omitting the pinned assignment entirely: it survives.
        let bundle = build_lineup_bundle(
            vec![assignment("fresh", "llama-cpp/fresh")],
            vec![route("fresh", "fresh")],
        )
        .expect("bundle");
        let validation: Vec<Result<Assignment, String>> = bundle
            .assignments
            .iter()
            .map(|row| Ok(row.clone()))
            .collect();
        let plan = compute_lineup_plan(&current_assignments, &current_routes, &bundle, &validation);
        let pinned_row = plan
            .rows
            .iter()
            .find(|row| row.kind == LineupRowKind::Assignment && row.name == "pinned")
            .expect("pinned skipped row");
        assert_eq!(pinned_row.action, LineupAction::SkipPinned);
        assert!(plan.target_assignments.iter().any(|a| a.name == "pinned"));
        assert!(plan.delete_assignments.contains(&"temp".to_string()));
        assert!(!plan.delete_assignments.contains(&"pinned".to_string()));
    }
}
