//! `SQLite` persistence for `strixd` runtime state.
//!
//! The `Store` owns a `SQLite` connection pool opened in `WAL` journal
//! mode with foreign-key enforcement enabled. Embedded migrations create
//! the `Slot`, `Route`, download, API key, chat, prompt, benchmark, and
//! audit tables used by later milestones. Timestamps are Unix epoch
//! milliseconds unless a column name says otherwise.

use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::time::Duration;

use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePool, SqlitePoolOptions};
use thiserror::Error;
use uuid::Uuid;

/// Embedded migrations from `./migrations`, applied on every connect.
pub static MIGRATOR: sqlx::migrate::Migrator = sqlx::migrate!("./migrations");

/// Errors returned by the `Store`.
#[derive(Debug, Error)]
pub enum StoreError {
    #[error("store not initialized")]
    Uninitialized,
    #[error("sqlite error: {0}")]
    Sqlite(#[from] sqlx::Error),
    #[error("migration failed: {0}")]
    Migrate(#[from] sqlx::migrate::MigrateError),
    /// Pre-migration snapshot could not be written (S-42): startup
    /// aborts typed, before any migration runs, so the database is
    /// left unchanged rather than migrated without a way back.
    #[error("migration backup failed: {0}")]
    MigrationBackup(String),
    /// Read-only probe of an existing store failed (S-42 doctor
    /// surface): distinct from `MigrationBackup` — no migration
    /// was attempted.
    #[error("store probe failed: {0}")]
    Probe(String),
    #[error("invalid benchmark measurement: {0} must not be NaN")]
    InvalidBenchmarkMeasurement(&'static str),
    /// A lineup converge upsert targeted an assignment that is pinned
    /// in the store (a concurrent operator pin or a pin hidden from
    /// the active map by quarantine). The transaction aborts so the
    /// stored pin is never overwritten and the worker never installs
    /// a target that was not persisted.
    #[error("assignment {name} is pinned; lineup converge aborted")]
    LineupPinnedConflict { name: String },
    /// Preparing or tightening a private store file failed.
    #[error("store storage operation failed at {path}: {source}")]
    StorageIo {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
}

const STORE_FILE_MODE: u32 = 0o600;

#[cfg(unix)]
const O_NOFOLLOW: i32 = 0o400_000;

/// Creates or tightens one private store file (`0600`) without
/// following a symlink, independent of the ambient umask.
fn prepare_private_store_file(path: &Path) -> Result<(), StoreError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        let file = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .custom_flags(O_NOFOLLOW)
            .mode(STORE_FILE_MODE)
            .open(path)
            .map_err(|source| StoreError::StorageIo {
                path: path.to_path_buf(),
                source,
            })?;
        let metadata = file.metadata().map_err(|source| StoreError::StorageIo {
            path: path.to_path_buf(),
            source,
        })?;
        if !metadata.is_file() {
            return Err(StoreError::StorageIo {
                path: path.to_path_buf(),
                source: std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "store path is not a regular file",
                ),
            });
        }
        file.set_permissions(std::fs::Permissions::from_mode(STORE_FILE_MODE))
            .map_err(|source| StoreError::StorageIo {
                path: path.to_path_buf(),
                source,
            })?;
    }
    #[cfg(not(unix))]
    {
        let _ = (path, STORE_FILE_MODE);
    }
    Ok(())
}

/// Creates/tightens `strixd.db`, `-wal` and `-shm` before SQLite
/// opens the database, so SQLite inherits `0600` files instead of
/// creating them under the ambient umask.
fn prepare_store_files(path: &Path) -> Result<(), StoreError> {
    prepare_private_store_file(path)?;
    let mut wal = path.as_os_str().to_os_string();
    wal.push("-wal");
    prepare_private_store_file(Path::new(&wal))?;
    let mut shm = path.as_os_str().to_os_string();
    shm.push("-shm");
    prepare_private_store_file(Path::new(&shm))?;
    Ok(())
}

#[must_use]
pub const fn schema_version() -> u32 {
    12
}

/// Lowest schema version this binary will open (S-42 upgrade
/// floor): migration `0001`. A database stamped below the floor
/// has no migrator path in this binary; a database stamped above
/// [`schema_version`] is newer than the binary (downgrade) and
/// the migrator refuses it — the schema stays up, the old binary
/// simply will not serve it (documented in `docs/NOTES.md`).
pub const MIN_SCHEMA_VERSION: u32 = 1;

/// `failure_reason` stamped on persisted `Slot` rows that boot
/// reconciliation moved to `failed` because the previous daemon
/// process exited (or was killed) while they were live. Reconciliation
/// never respawns or adopts a `Slot`; a future adoption path must
/// probe port/pid/cmdline first (see `docs/NOTES.md`, S-01).
pub const DAEMON_RESTART_FAILURE: &str = "daemon_restart";

/// New random text id (`uuid` v4) for a record primary key.
#[must_use]
pub fn new_record_id() -> String {
    Uuid::new_v4().to_string()
}

/// One persisted `Slot`: a supervised `Engine` serving a `Recipe`.
#[derive(Debug, Clone, PartialEq, sqlx::FromRow)]
pub struct SlotRecord {
    pub id: String,
    pub recipe_id: String,
    pub engine: String,
    pub state: String,
    pub pinned: bool,
    pub estimated_ram_bytes: i64,
    pub pid: Option<u32>,
    pub last_used_at_unix_ms: i64,
    pub created_at: i64,
    /// Why this `Slot` failed, when known (e.g. `daemon_restart`
    /// from boot reconciliation); `None` for live/healthy rows.
    pub failure_reason: Option<String>,
}

/// One persisted `Route`: a stable `/v1/*` alias naming one
/// persistent primary `Assignment` (`assignment_name`, S-25/ADR-0005
/// Q3) plus an optional ordered failover chain of fallback
/// Assignments (issue #281 / ADR-0006 amendment).
/// `recipe_ids_json` is the legacy JSON array of `Recipe` ids: kept
/// for pre-backfill rows (NULL `assignment_name`) and written
/// alongside new rows for one release, then dropped.
/// `fallback_assignment_names_json` is the ordered JSON array of
/// fallback Assignment names (NULL = none; migration 0012) and
/// `owns_assignments` marks implicit Assignments owned by this Route
/// for lifecycle cleanup. `legacy_recipe_ids_json` preserves the
/// deprecated `recipe_ids[1..]` mirror one release.
#[derive(Debug, Clone, PartialEq, sqlx::FromRow)]
pub struct RouteRecord {
    pub alias: String,
    pub recipe_ids_json: String,
    pub assignment_name: Option<String>,
    pub fallback_assignment_names_json: Option<String>,
    pub owns_assignments: bool,
    pub legacy_recipe_ids_json: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
}

/// One persisted `Assignment` (S-25, ADR-0005 Q3): the durable
/// binding of a stable operator-chosen `name` (PK) to the `Recipe`
/// file it runs. `execution_mode` is the raw column text
/// (`native`/`container`, `None` = backend default); `priority`
/// is reserved for S-31 tiers (no semantics yet);
/// `overrides_json` is reserved and unused by S-25. Kept free of
/// the core types (this crate has no core dependency); callers
/// convert at their layer.
#[derive(Debug, Clone, PartialEq, sqlx::FromRow)]
pub struct AssignmentRecord {
    pub name: String,
    pub recipe_id: String,
    pub tune_ref: Option<String>,
    pub execution_mode: Option<String>,
    pub pinned: bool,
    pub priority: Option<i64>,
    /// S-30 admission cap (migration 0005); NULL = unlimited.
    pub max_inflight: Option<i64>,
    pub overrides_json: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
}

/// One persisted download into the `Tier Store`.
#[derive(Debug, Clone, PartialEq, sqlx::FromRow)]
pub struct DownloadRecord {
    pub id: String,
    pub recipe_id: Option<String>,
    pub source: String,
    pub dest_path: String,
    pub total_bytes: Option<i64>,
    pub downloaded_bytes: i64,
    pub sha256: Option<String>,
    pub state: String,
    pub created_at: i64,
    pub updated_at: i64,
}

/// One persisted API key. `key_hash` is a `SHA-256` hex digest, never the
/// plaintext bearer key.
#[derive(Debug, Clone, PartialEq, sqlx::FromRow)]
pub struct ApiKeyRecord {
    pub id: String,
    pub label: String,
    pub key_hash: String,
    pub created_at_unix_ms: Option<i64>,
    pub disabled: bool,
    /// Credential scope text (S-40): `inference` (default) or
    /// `admin`; the DB CHECK constrains values, the gateway
    /// parses fail-closed to inference.
    pub scopes: String,
}

/// One persisted chat conversation bound to a `Route` or a `Recipe`.
#[derive(Debug, Clone, PartialEq, sqlx::FromRow)]
pub struct ChatRecord {
    pub id: String,
    pub title: String,
    pub route_alias: Option<String>,
    pub recipe_id: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
}

/// One message inside a [`ChatRecord`]; deleted with its chat.
#[derive(Debug, Clone, PartialEq, sqlx::FromRow)]
pub struct ChatMessageRecord {
    pub id: String,
    pub chat_id: String,
    pub role: String,
    pub content: String,
    pub created_at: i64,
}

/// One reusable prompt-library entry.
#[derive(Debug, Clone, PartialEq, sqlx::FromRow)]
pub struct PromptRecord {
    pub id: String,
    pub title: String,
    pub body: String,
    pub system_prompt: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
}

/// One persisted benchmark run for a `Recipe` or `Route`.
#[derive(Debug, Clone, PartialEq, sqlx::FromRow)]
pub struct BenchmarkRecord {
    pub id: String,
    pub recipe_id: Option<String>,
    pub route: Option<String>,
    pub engine: String,
    pub ttft_ms: Option<f64>,
    pub prefill_tok_s: Option<f64>,
    pub decode_tok_s: Option<f64>,
    pub peak_gtt_bytes: Option<i64>,
    pub peak_vram_bytes: Option<i64>,
    pub created_at: i64,
    pub notes: Option<String>,
    pub report_json: Option<String>,
    /// Classified outcome (S-37, migration 0007): `ok`,
    /// `failed`, `oom`, `hang`, `skipped-contended`, or
    /// `unknown` (pre-S-37 rows).
    pub outcome: String,
    /// Token figures came from the chars/4 heuristic (S-37);
    /// flagged in the row, not only in `report_json`.
    pub heuristic: bool,
    /// Workload block JSON (S-37): kind, prompt/gen tokens,
    /// depth, sampler, concurrency, reps, per-rep raw + medians.
    pub workload_json: Option<String>,
    /// Host snapshot JSON (S-37): kernel, `ROCm` version,
    /// total memory, exclusivity, concurrent users.
    pub host_json: Option<String>,
    pub engine_digest: Option<String>,
    pub engine_build: Option<String>,
    pub lane: Option<String>,
    pub device: Option<String>,
    pub argv_hash: Option<String>,
    /// Identity-only bench cell key (S-37, Hal0 `cell_key`):
    /// workload+engine+lane identity, host excluded.
    pub cell_key: Option<String>,
}

/// One operator-edited `Tune` store row (W2-07/ADR-0007,
/// migration `0009`): the shipped catalog `Tune` JSON while
/// unedited, the operator edit beside it once `edited` is set.
/// `seed_stamp` is the SHA-256 (hex) of the shipped values at
/// edit time, computed by `strixd-core` over canonical JSON.
/// Stamps are opaque to this crate — strixd-core owns the
/// hashing and comparison semantics.
#[derive(Debug, Clone, PartialEq, sqlx::FromRow)]
pub struct TuneRecord {
    pub id: String,
    pub tune_json: String,
    pub seed_stamp: String,
    pub edited: bool,
    pub created_at: i64,
    pub updated_at: i64,
}

/// One per-request usage ledger row (W2-04, migration `0008`):
/// metadata only — prompt/completion text never lands here.
/// `id` is `INTEGER AUTOINCREMENT` (audit-table precedent):
/// monotonic insertion order gives a stable tiebreak for equal
/// `ts_ms` and cheap oldest-first retention pruning. Callers
/// inserting a new row leave `id = 0`;
/// [`Store::insert_usage_event`] returns the persisted row via
/// `RETURNING`. Token columns stay `None` when the upstream did
/// not report usage (`tokens_source = "unknown"`) — never `0`,
/// never an estimate presented as fact (S-71 guard).
#[derive(Debug, Clone, PartialEq, sqlx::FromRow)]
pub struct UsageRecord {
    pub id: i64,
    pub ts_ms: i64,
    pub request_id: Option<String>,
    pub route_alias: Option<String>,
    pub assignment_name: Option<String>,
    pub recipe_id: Option<String>,
    pub engine: String,
    pub slot_id: Option<String>,
    /// Closed gateway endpoint label (`chat-completions`, `messages`,
    /// `responses`, `embeddings`, `rerank`, `audio-speech`,
    /// `audio-transcriptions`, `audio-translations`,
    /// `images-generations`, `images-edits`, `systemone`, `classify`).
    pub endpoint: String,
    pub stream: bool,
    /// `ok` | `error` | `cancelled`.
    pub outcome: String,
    pub http_status: Option<i64>,
    pub prompt_tokens: Option<i64>,
    pub completion_tokens: Option<i64>,
    pub total_tokens: Option<i64>,
    /// `upstream` | `unknown` (see struct docs).
    pub tokens_source: String,
    pub ttft_ms: Option<f64>,
    pub duration_ms: Option<f64>,
    /// Closed error-kind label (`upstream_error` / `transport` /
    /// `stall_timeout` / `cancelled`); `None` on success. Never
    /// carries upstream body text.
    pub error_kind: Option<String>,
}

/// Window/filter for usage rollups (W2-05): every field optional;
/// `None` means unbounded on that axis. `since_ms` is inclusive,
/// `until_ms` exclusive (half-open windows compose cleanly).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UsageFilter {
    pub since_ms: Option<i64>,
    pub until_ms: Option<i64>,
    pub route_alias: Option<String>,
    pub assignment_name: Option<String>,
    pub engine: Option<String>,
    pub outcome: Option<String>,
}

/// Aggregate rollup over one filtered window (W2-05). Token sums
/// cover `upstream`-sourced rows only (SQL `SUM` skips NULLs);
/// `upstream_count` / `unknown_count` split the window by token
/// provenance so measured and unknown rows are never mixed
/// silently. Averages are `None` when no row carried the metric.
#[derive(Debug, Clone, PartialEq)]
pub struct UsageRollup {
    pub sample_count: i64,
    pub ok_count: i64,
    pub error_count: i64,
    pub cancelled_count: i64,
    pub prompt_tokens: i64,
    pub completion_tokens: i64,
    pub total_tokens: i64,
    pub upstream_count: i64,
    pub unknown_count: i64,
    pub avg_ttft_ms: Option<f64>,
    pub avg_duration_ms: Option<f64>,
}

#[derive(Debug, Clone, PartialEq, sqlx::FromRow)]
struct UsageRollupRow {
    sample_count: i64,
    ok_count: i64,
    error_count: i64,
    cancelled_count: i64,
    prompt_tokens: i64,
    completion_tokens: i64,
    total_tokens: i64,
    upstream_count: i64,
    unknown_count: i64,
    avg_ttft_ms: Option<f64>,
    avg_duration_ms: Option<f64>,
}

/// One non-empty time bucket (W2-05). `bucket_start_ms` is the
/// epoch-aligned window start; empty windows never appear.
#[derive(Debug, Clone, PartialEq)]
pub struct UsageBucket {
    pub bucket_start_ms: i64,
    pub sample_count: i64,
    pub prompt_tokens: i64,
    pub completion_tokens: i64,
    pub total_tokens: i64,
    pub upstream_count: i64,
    pub unknown_count: i64,
    pub avg_duration_ms: Option<f64>,
}

#[derive(Debug, Clone, PartialEq, sqlx::FromRow)]
struct UsageBucketRow {
    bucket_start_ms: i64,
    sample_count: i64,
    prompt_tokens: i64,
    completion_tokens: i64,
    total_tokens: i64,
    upstream_count: i64,
    unknown_count: i64,
    avg_duration_ms: Option<f64>,
}

/// Default audit retention age bound at boot (S-12): rows older
/// than this many days are pruned on `serve` startup. The CLI may
/// override via `STRIXD_AUDIT_RETENTION_DAYS` (invalid values fall
/// back to this default with a warning — retention is not
/// security-critical, unlike the fail-loud `Origin` allowlist).
pub const DEFAULT_AUDIT_RETENTION_DAYS: i64 = 90;

/// Default audit retention size bound at boot (S-12): at most this
/// many rows survive the boot prune (oldest first out). The CLI may
/// override via `STRIXD_AUDIT_MAX_ROWS` (invalid values fall back
/// to this default with a warning).
pub const DEFAULT_AUDIT_MAX_ROWS: i64 = 100_000;

/// Default usage-ledger retention age bound at boot (W2-04):
/// rows older than this many days are pruned on `serve` startup.
/// The CLI may override via `STRIXD_USAGE_RETENTION_DAYS`
/// (invalid values fall back to this default with a warning —
/// same posture as the audit knobs).
pub const DEFAULT_USAGE_RETENTION_DAYS: i64 = 90;

/// Default usage-ledger size bound at boot (W2-04): at most this
/// many rows survive the boot prune (oldest first out). The CLI
/// may override via `STRIXD_USAGE_MAX_ROWS` (invalid values fall
/// back to this default with a warning).
pub const DEFAULT_USAGE_MAX_ROWS: i64 = 500_000;

/// One durable audit row for a management mutation (S-12,
/// migration `0003`): recorded after the handler outcome is known,
/// so failed operations (e.g. unloading an unknown `Slot`) are
/// captured with `outcome = "error"` alongside successes.
///
/// `id` is an `INTEGER AUTOINCREMENT` (unlike the `TEXT` uuid ids
/// of the resource tables): the audit table is an ordered
/// append-only log, and a monotonic id is a cheap insertion-order
/// tiebreak for equal `ts_ms`. Callers inserting a new row leave
/// `id = 0`; [`Store::insert_audit`] returns the persisted row via
/// `RETURNING`. `before_json`/`after_json` are already-redacted
/// JSON snapshots (the gateway redacts on write and again on read
/// through the S-11 helpers); `error` is the redacted failure
/// message on the error path. `actor` is a credential-tier label
/// plus, for API keys, the first 8 hex chars of the stored key
/// hash — never key material.
#[derive(Debug, Clone, PartialEq, sqlx::FromRow)]
pub struct AuditRecord {
    pub id: i64,
    pub ts_ms: i64,
    pub actor: String,
    pub action: String,
    pub target: String,
    pub outcome: String,
    pub message: Option<String>,
    pub before_json: Option<String>,
    pub after_json: Option<String>,
    pub error: Option<String>,
    pub duration_ms: i64,
    pub request_id: Option<String>,
}

/// `SQLite` store backed by a pooled `WAL` database.
#[derive(Debug, Clone)]
pub struct Store {
    pool: SqlitePool,
    /// Whether the database is in-memory `SQLite` (tracked separately
    /// from pool settings; see `is_memory_url`).
    in_memory: bool,
    /// On-disk database path for file-backed stores (S-42 backup
    /// location); `None` for in-memory stores.
    db_path: Option<PathBuf>,
}

/// S-42 retry budget for migration races between concurrent
/// first-opens: each retry re-reads applied versions, so the
/// opener that lost the race normally converges within a few
/// attempts while the winner's transactions commit.
const MIGRATION_RACE_MAX_ATTEMPTS: u32 = 20;

/// Whether a migrator/pragma error is a benign first-open race
/// (another opener mid-WAL-switch or mid-migration) worth a
/// retry rather than a genuine failure.
fn is_migration_race_error(message: &str) -> bool {
    message.contains("database is locked")
        || message.contains("database table is locked")
        || message.contains("UNIQUE constraint failed: _sqlx_migrations")
        // Concurrent migrators can both pass the applied check
        // and execute the same DDL migration; the loser sees the
        // winner's objects already present. Retry (bounded)
        // re-reads applied versions and converges once the
        // winner commits; a genuine duplicate on a single opener
        // still fails after the attempt budget.
        || message.contains("duplicate column name")
        || message.contains("already exists")
}

async fn migration_retry_sleep(attempt: u32) {
    // 50ms doubling, capped at 800ms: short enough that 20
    // concurrent openers converge quickly, long enough to let
    // the winning migration transaction commit between rounds.
    let millis = 50u64.checked_shl(attempt.min(4)).unwrap_or(800).min(800);
    tokio::time::sleep(Duration::from_millis(millis)).await;
}

async fn journal_mode_wal_with_retry(pool: &SqlitePool) -> Result<(), StoreError> {
    let mut attempt = 0;
    loop {
        match sqlx::query_scalar::<_, String>("PRAGMA journal_mode=WAL")
            .fetch_one(pool)
            .await
        {
            Ok(_) => return Ok(()),
            Err(error) if is_migration_race_error(&error.to_string()) => {
                attempt += 1;
                if attempt >= MIGRATION_RACE_MAX_ATTEMPTS {
                    return Err(error.into());
                }
                migration_retry_sleep(attempt).await;
            }
            Err(error) => return Err(error.into()),
        }
    }
}

async fn run_migrator_with_retry(pool: &SqlitePool) -> Result<(), StoreError> {
    let mut attempt = 0;
    loop {
        match MIGRATOR.run(pool).await {
            Ok(()) => return Ok(()),
            Err(error) if is_migration_race_error(&error.to_string()) => {
                attempt += 1;
                if attempt >= MIGRATION_RACE_MAX_ATTEMPTS {
                    return Err(error.into());
                }
                migration_retry_sleep(attempt).await;
            }
            Err(error) => return Err(error.into()),
        }
    }
}

/// Read the applied schema version from an existing store
/// database WITHOUT migrating it (S-42 doctor surface): `None`
/// when the file does not exist (nothing is created) or has no
/// applied migrations yet. Opens a single-connection pool and
/// runs no migrator — the on-disk schema is left untouched.
pub async fn applied_schema_version_at(path: &Path) -> Result<Option<u32>, StoreError> {
    // `try_exists`, not `exists`: a permission error must surface
    // as a probe failure, never masquerade as "no database yet".
    match tokio::fs::try_exists(path).await {
        Ok(true) => {}
        Ok(false) => return Ok(None),
        Err(error) => {
            return Err(StoreError::Probe(format!("{}: {error}", path.display())));
        }
    }
    // Strictly read-only connection: doctor must never recover a
    // hot journal or otherwise modify the probed database. When
    // the WAL is absent/empty (clean shutdown), go further and
    // open `immutable` so the probe does not even recreate empty
    // `-wal`/`-shm` sidecars; with a non-empty WAL, immutable
    // would miss committed-but-uncheckpointed rows, so plain
    // read-only is used (sidecars are then required to read).
    let wal_path = {
        let mut wal = path.as_os_str().to_owned();
        wal.push("-wal");
        PathBuf::from(wal)
    };
    let wal_len = tokio::fs::metadata(&wal_path)
        .await
        .map_or(0, |metadata| metadata.len());
    let mut options = SqliteConnectOptions::new()
        .filename(path)
        .create_if_missing(false)
        .read_only(true)
        .busy_timeout(Duration::from_secs(5))
        .foreign_keys(true);
    if wal_len == 0 {
        options = options.immutable(true);
    }
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(options)
        .await?;
    let applied = applied_versions(&pool).await?;
    pool.close().await;
    match applied.iter().max() {
        None => Ok(None),
        Some(version) => u32::try_from(*version).map(Some).map_err(|_| {
            StoreError::Probe(format!(
                "{}: applied schema version {version} does not fit in u32",
                path.display()
            ))
        }),
    }
}

/// Versions recorded in `_sqlx_migrations` (empty when the table
/// does not exist yet, i.e. a fresh database).
async fn applied_versions(pool: &SqlitePool) -> Result<Vec<i64>, StoreError> {
    let table_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='_sqlx_migrations'",
    )
    .fetch_one(pool)
    .await?;
    if table_count == 0 {
        return Ok(Vec::new());
    }
    let versions: Vec<i64> =
        sqlx::query_scalar("SELECT version FROM _sqlx_migrations ORDER BY version")
            .fetch_all(pool)
            .await?;
    Ok(versions)
}

fn migration_backup_error(detail: String) -> StoreError {
    StoreError::MigrationBackup(detail)
}

/// Create the backups directory, tolerating a concurrent opener
/// that won the create race (`AlreadyExists` + still a directory
/// is success; anything else stays fatal).
fn create_backup_dir(backups: &Path) -> Result<(), StoreError> {
    #[cfg(unix)]
    let result = {
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new().mode(0o700).create(backups)
    };
    #[cfg(not(unix))]
    let result = std::fs::create_dir(backups);
    match result {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists && backups.is_dir() => {
            Ok(())
        }
        Err(error) => Err(migration_backup_error(format!(
            "create backup dir {}: {error}",
            backups.display()
        ))),
    }
}

/// Blocking filesystem preparation for the S-42 snapshot: ensure
/// `<db_dir>/backups/` exists (`0700`), then create the empty
/// `0600` target file `O_EXCL` (retrying suffixed names on
/// collision within the same millisecond). Runs on the blocking
/// pool via `spawn_blocking` (Sonar rust:S7493).
fn prepare_backup_file(
    backups: &Path,
    file_name: &str,
    from_version: i64,
    to_version: i64,
    now_ms: u128,
) -> Result<PathBuf, StoreError> {
    if backups.exists() {
        if !backups.is_dir() {
            return Err(migration_backup_error(format!(
                "backup path {} exists and is not a directory",
                backups.display()
            )));
        }
        // A pre-existing dir must already be private: a
        // group/world-accessible (or symlinked-to-such) dir would
        // let others delete or replace snapshots despite the
        // 0600 file mode.
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let mode = std::fs::metadata(backups)
                .map_err(|error| {
                    migration_backup_error(format!(
                        "stat backup dir {}: {error}",
                        backups.display()
                    ))
                })?
                .mode();
            if mode & 0o077 != 0 {
                return Err(migration_backup_error(format!(
                    "backup dir {} must not be group/world accessible \
                     (mode {:04o}); tighten it to 0700",
                    backups.display(),
                    mode & 0o777
                )));
            }
        }
    } else {
        create_backup_dir(backups)?;
    }

    for attempt in 0..100u32 {
        let suffix = if attempt == 0 {
            String::new()
        } else {
            format!("-{attempt}")
        };
        let path = backups.join(format!(
            "{file_name}.pre-migration-v{from_version}-v{to_version}-{now_ms}{suffix}.db"
        ));
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        match options.open(&path) {
            Ok(_file) => return Ok(path),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => {
                return Err(migration_backup_error(format!(
                    "create backup file {}: {error}",
                    path.display()
                )));
            }
        }
    }
    Err(migration_backup_error(format!(
        "could not allocate a unique backup file name under {}",
        backups.display()
    )))
}

/// Snapshot the database to `<db_dir>/backups/` before pending
/// migrations run (S-42): `VACUUM INTO` a fresh `0600` file
/// created `O_EXCL`, so a snapshot can never clobber an earlier
/// one. Any failure aborts typed BEFORE the migrator runs —
/// the database stays at its old schema.
async fn create_migration_backup(
    pool: &SqlitePool,
    db_path: &Path,
    from_version: i64,
    to_version: i64,
) -> Result<PathBuf, StoreError> {
    let parent = db_path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty());
    let dir = parent.unwrap_or_else(|| Path::new("."));
    let backups = dir.join("backups");
    let file_name = db_path.file_name().map_or_else(
        || "strixd.db".to_string(),
        |name| name.to_string_lossy().into_owned(),
    );
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |duration| duration.as_millis());
    // Filesystem preparation runs on the blocking pool: the
    // async-context blocking file APIs would stall the runtime.
    let candidate = tokio::task::spawn_blocking(move || {
        prepare_backup_file(&backups, &file_name, from_version, to_version, now_ms)
    })
    .await
    .map_err(|error| migration_backup_error(format!("backup preparation task: {error}")))??;

    // Audited dynamic SQL (S-42): `VACUUM INTO` takes only a string
    // literal (no bind parameter), and the path is the operator's
    // own local DB path with single quotes doubled — no external
    // input reaches this statement.
    let escaped = candidate.to_string_lossy().replace('\'', "''");
    if let Err(error) = sqlx::query(sqlx::AssertSqlSafe(format!("VACUUM INTO '{escaped}'")))
        .execute(pool)
        .await
    {
        let stale = candidate.clone();
        let _ = tokio::task::spawn_blocking(move || {
            let _ = std::fs::remove_file(stale);
        })
        .await;
        return Err(migration_backup_error(format!(
            "vacuum into {}: {error}",
            candidate.display()
        )));
    }
    Ok(candidate)
}

/// Run pending migrations, snapshot-guarded on file-backed
/// stores (S-42): when migrations are pending on a database that
/// already has applied versions, a `VACUUM INTO` snapshot is
/// written first; failure to write it aborts before the migrator
/// touches the schema. Fresh databases (nothing applied) and
/// in-memory stores skip the snapshot.
async fn migrate_with_backup(pool: &SqlitePool, db_path: Option<&Path>) -> Result<(), StoreError> {
    // Whole-segment retry: every stage (applied-version read,
    // snapshot, migrator) can surface a first-open race error;
    // retrying the segment re-reads applied versions and
    // converges once the winning opener commits.
    let mut attempt = 0;
    loop {
        match migrate_with_backup_once(pool, db_path).await {
            Ok(()) => return Ok(()),
            Err(error) if is_migration_race_error(&error.to_string()) => {
                attempt += 1;
                if attempt >= MIGRATION_RACE_MAX_ATTEMPTS {
                    return Err(error);
                }
                migration_retry_sleep(attempt).await;
            }
            Err(error) => return Err(error),
        }
    }
}

async fn migrate_with_backup_once(
    pool: &SqlitePool,
    db_path: Option<&Path>,
) -> Result<(), StoreError> {
    if let Some(path) = db_path {
        // Serialize the read→snapshot pair against concurrent
        // openers: if applied versions moved while the snapshot
        // was being written (another opener migrated first), the
        // snapshot does not prove the pre-migration state its
        // name claims — discard it and re-evaluate (the now-
        // current database breaks the loop with no snapshot).
        // Bounded: after a few lost races the migrator retry
        // loop below still converges (migrations are idempotent
        // and applied-version checks run per attempt).
        for _attempt in 0..3 {
            let applied = applied_versions(pool).await?;
            if applied.is_empty() {
                break;
            }
            let all: Vec<i64> = MIGRATOR.iter().map(|migration| migration.version).collect();
            let pending: Vec<i64> = all
                .iter()
                .copied()
                .filter(|version| !applied.contains(version))
                .collect();
            if pending.is_empty() {
                break;
            }
            let from_version = *applied.iter().max().unwrap_or(&0);
            let to_version = *all.iter().max().unwrap_or(&from_version);
            let backup = create_migration_backup(pool, path, from_version, to_version).await?;
            if applied_versions(pool).await? == applied {
                break;
            }
            let stale = backup.clone();
            let _ = tokio::task::spawn_blocking(move || {
                let _ = std::fs::remove_file(stale);
            })
            .await;
        }
    }
    run_migrator_with_retry(pool).await
}

impl Store {
    /// The underlying connection pool.
    #[must_use]
    pub fn pool(&self) -> &SqlitePool {
        &self.pool
    }

    /// Opens (creating if missing) the `SQLite` file at `path`, enables
    /// `WAL` plus foreign-key enforcement, and runs embedded migrations.
    pub async fn connect(path: &Path) -> Result<Self, StoreError> {
        prepare_store_files(path)?;
        let options = SqliteConnectOptions::new()
            .filename(path)
            .create_if_missing(true)
            .journal_mode(SqliteJournalMode::Wal)
            .busy_timeout(Duration::from_secs(5))
            .foreign_keys(true);
        Self::connect_pool_with_retry(options, false, Some(path.to_path_buf())).await
    }

    /// Opens an in-memory `SQLite` database (`sqlite::memory:`) with a
    /// single-connection pool, then runs embedded migrations. `WAL` is a
    /// no-op for in-memory databases and is handled gracefully. Idle and
    /// lifetime expiry are disabled so pool maintenance cannot reap the
    /// sole connection (which would discard the database), and
    /// `test_before_acquire(false)` ensures a cancelled `acquire` cannot
    /// drop it either (per `sqlx` pool docs).
    pub async fn connect_memory() -> Result<Self, StoreError> {
        let options = SqliteConnectOptions::from_str("sqlite::memory:")?.foreign_keys(true);
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .test_before_acquire(false)
            .idle_timeout(None)
            .max_lifetime(None)
            .connect_with(options)
            .await?;
        Self::init(pool, true, None).await
    }

    /// Opens the `SQLite` database at `url` (for example
    /// `sqlite:data.db` or `sqlite::memory:`), enables `WAL` plus
    /// foreign-key enforcement, and runs embedded migrations. Memory
    /// databases are detected after decoding query parameters (matching
    /// `sqlx` parsing) and get a single non-expiring connection.
    pub async fn connect_url(url: &str) -> Result<Self, StoreError> {
        let is_memory = is_memory_url(url);
        let options = SqliteConnectOptions::from_str(url)?
            .journal_mode(SqliteJournalMode::Wal)
            .foreign_keys(true)
            .create_if_missing(true);
        let db_path = if is_memory {
            None
        } else {
            Some(options.get_filename().to_path_buf())
        };
        if let Some(path) = &db_path {
            prepare_store_files(path)?;
        }
        let options = options.busy_timeout(Duration::from_secs(5));
        Self::connect_pool_with_retry(options, is_memory, db_path).await
    }

    /// One connect attempt: pool creation (per-connection WAL
    /// open included) plus `init`. The failed attempt's pool is
    /// dropped before any retry.
    async fn connect_once(
        options: SqliteConnectOptions,
        in_memory: bool,
        db_path: Option<PathBuf>,
    ) -> Result<Self, StoreError> {
        let pool_options = if in_memory {
            SqlitePoolOptions::new()
                .max_connections(1)
                .test_before_acquire(false)
                .idle_timeout(None)
                .max_lifetime(None)
        } else {
            SqlitePoolOptions::new().max_connections(5)
        };
        let pool = pool_options.connect_with(options).await?;
        Self::init(pool, in_memory, db_path).await
    }

    /// Retry the whole connect sequence on first-open race
    /// errors (S-42): connection-open WAL switching and the
    /// init pragmas can surface `database is locked` before the
    /// migrator's own retry loop ever runs.
    async fn connect_pool_with_retry(
        options: SqliteConnectOptions,
        in_memory: bool,
        db_path: Option<PathBuf>,
    ) -> Result<Self, StoreError> {
        let mut attempt = 0;
        loop {
            match Self::connect_once(options.clone(), in_memory, db_path.clone()).await {
                Ok(store) => return Ok(store),
                Err(error) if is_migration_race_error(&error.to_string()) => {
                    attempt += 1;
                    if attempt >= MIGRATION_RACE_MAX_ATTEMPTS {
                        return Err(error);
                    }
                    migration_retry_sleep(attempt).await;
                }
                Err(error) => return Err(error),
            }
        }
    }

    /// Whether the underlying database is in-memory `SQLite`.
    #[must_use]
    pub const fn is_memory(&self) -> bool {
        self.in_memory
    }

    async fn init(
        pool: SqlitePool,
        in_memory: bool,
        db_path: Option<PathBuf>,
    ) -> Result<Self, StoreError> {
        // S-42: busy timeout FIRST, before the WAL switch, so a
        // concurrent first-open waits instead of failing with
        // `database is locked` while another opener is switching
        // journal mode or running migrations.
        sqlx::query("PRAGMA busy_timeout=5000")
            .execute(&pool)
            .await?;
        sqlx::query("PRAGMA foreign_keys=ON").execute(&pool).await?;
        // On a file database this switches (or confirms) `WAL` mode; on an
        // in-memory database it returns `memory` and is not an error.
        journal_mode_wal_with_retry(&pool).await?;
        migrate_with_backup(&pool, db_path.as_deref()).await?;
        // Re-tighten after init: SQLite may have (re)created a
        // sidecar while switching journal mode.
        if let Some(path) = db_path.as_deref() {
            prepare_store_files(path)?;
        }
        Ok(Self {
            pool,
            in_memory,
            db_path,
        })
    }

    /// Re-runs embedded migrations. Already-applied migrations are skipped
    /// by the migrator's own bookkeeping table. Pending migrations on a
    /// file-backed store are snapshot-guarded first (S-42).
    pub async fn run_migrations(&self) -> Result<(), StoreError> {
        migrate_with_backup(&self.pool, self.db_path.as_deref()).await
    }

    /// Inserts a `Slot` record and returns it.
    pub async fn insert_slot(&self, record: &SlotRecord) -> Result<SlotRecord, StoreError> {
        sqlx::query(
            "INSERT INTO slots (id, recipe_id, engine, state, pinned, \
             estimated_ram_bytes, pid, last_used_at_unix_ms, created_at, \
             failure_reason) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(&record.id)
        .bind(&record.recipe_id)
        .bind(&record.engine)
        .bind(&record.state)
        .bind(record.pinned)
        .bind(record.estimated_ram_bytes)
        .bind(record.pid)
        .bind(record.last_used_at_unix_ms)
        .bind(record.created_at)
        .bind(&record.failure_reason)
        .execute(&self.pool)
        .await?;
        Ok(record.clone())
    }

    /// Fetches one `Slot` by id, if present.
    pub async fn get_slot(&self, id: &str) -> Result<Option<SlotRecord>, StoreError> {
        let record = sqlx::query_as::<_, SlotRecord>(
            "SELECT id, recipe_id, engine, state, pinned, estimated_ram_bytes, \
             pid, last_used_at_unix_ms, created_at, failure_reason \
             FROM slots WHERE id = ?",
        )
        .bind(id)
        .fetch_optional(&self.pool)
        .await?;
        Ok(record)
    }

    /// Lists all `Slot` records oldest-first.
    pub async fn list_slots(&self) -> Result<Vec<SlotRecord>, StoreError> {
        let records = sqlx::query_as::<_, SlotRecord>(
            "SELECT id, recipe_id, engine, state, pinned, estimated_ram_bytes, \
             pid, last_used_at_unix_ms, created_at, failure_reason \
             FROM slots \
             ORDER BY created_at ASC, id ASC",
        )
        .fetch_all(&self.pool)
        .await?;
        Ok(records)
    }

    /// Updates one `Slot` record; returns `true` if a row matched.
    pub async fn update_slot(&self, record: &SlotRecord) -> Result<bool, StoreError> {
        let result = sqlx::query(
            "UPDATE slots SET recipe_id = ?, engine = ?, state = ?, pinned = ?, \
             estimated_ram_bytes = ?, pid = ?, last_used_at_unix_ms = ?, \
             created_at = ?, failure_reason = ? WHERE id = ?",
        )
        .bind(&record.recipe_id)
        .bind(&record.engine)
        .bind(&record.state)
        .bind(record.pinned)
        .bind(record.estimated_ram_bytes)
        .bind(record.pid)
        .bind(record.last_used_at_unix_ms)
        .bind(record.created_at)
        .bind(&record.failure_reason)
        .bind(&record.id)
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected() > 0)
    }

    /// Inserts a `Slot` record, or updates the mutable fields of the
    /// existing row with the same id (preserving its original
    /// `created_at`). The scheduler-backend persistence sink uses
    /// this so reloading the same `Slot` never fails on a duplicate
    /// primary key.
    pub async fn upsert_slot(&self, record: &SlotRecord) -> Result<SlotRecord, StoreError> {
        // RETURNING yields the persisted row: on conflict the
        // stored `created_at` survives, so the input record would
        // misreport it.
        sqlx::query_as::<_, SlotRecord>(
            "INSERT INTO slots (id, recipe_id, engine, state, pinned, \
             estimated_ram_bytes, pid, last_used_at_unix_ms, created_at, \
             failure_reason) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?) \
             ON CONFLICT(id) DO UPDATE SET recipe_id = excluded.recipe_id, \
             engine = excluded.engine, state = excluded.state, \
             pinned = excluded.pinned, \
             estimated_ram_bytes = excluded.estimated_ram_bytes, \
             pid = excluded.pid, \
             last_used_at_unix_ms = excluded.last_used_at_unix_ms, \
             failure_reason = excluded.failure_reason \
             RETURNING id, recipe_id, engine, state, pinned, \
             estimated_ram_bytes, pid, last_used_at_unix_ms, created_at, \
             failure_reason",
        )
        .bind(&record.id)
        .bind(&record.recipe_id)
        .bind(&record.engine)
        .bind(&record.state)
        .bind(record.pinned)
        .bind(record.estimated_ram_bytes)
        .bind(record.pid)
        .bind(record.last_used_at_unix_ms)
        .bind(record.created_at)
        .bind(&record.failure_reason)
        .fetch_one(&self.pool)
        .await
        .map_err(StoreError::from)
    }

    /// Boot reconciliation: persisted `Slot` rows still in a live
    /// state (`pending`/`starting`/`warming`/`running`) belonged to a previous
    /// daemon process, so they are moved to `failed` with reason
    /// `daemon_restart` and their `pid` cleared. `pinned` (and every
    /// other field) is preserved, so an operator's pin survives for
    /// the next explicit load. Nothing is respawned or adopted here:
    /// adoption would first need a port/pid/cmdline probe proving
    /// the recorded process is the same `Engine` (deferred; see
    /// `docs/NOTES.md`). Returns the reconciled rows in their new
    /// shape. Rows already in terminal states are untouched.
    pub async fn reconcile_stale_slots(&self) -> Result<Vec<SlotRecord>, StoreError> {
        let stale: Vec<SlotRecord> = sqlx::query_as::<_, SlotRecord>(
            "SELECT id, recipe_id, engine, state, pinned, estimated_ram_bytes, \
             pid, last_used_at_unix_ms, created_at, failure_reason FROM slots \
             WHERE state IN ('pending', 'starting', 'warming', 'running') \
             ORDER BY created_at ASC, id ASC",
        )
        .fetch_all(&self.pool)
        .await?;
        if stale.is_empty() {
            return Ok(Vec::new());
        }
        sqlx::query(
            "UPDATE slots SET state = 'failed', failure_reason = ?, pid = NULL \
             WHERE state IN ('pending', 'starting', 'warming', 'running')",
        )
        .bind(DAEMON_RESTART_FAILURE)
        .execute(&self.pool)
        .await?;
        Ok(stale
            .into_iter()
            .map(|mut record| {
                record.state = "failed".to_string();
                record.failure_reason = Some(DAEMON_RESTART_FAILURE.to_string());
                record.pid = None;
                record
            })
            .collect())
    }

    /// Deletes one `Slot` by id; returns `true` if a row was removed.
    pub async fn delete_slot(&self, id: &str) -> Result<bool, StoreError> {
        let result = sqlx::query("DELETE FROM slots WHERE id = ?")
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(result.rows_affected() > 0)
    }

    /// Inserts a `Route` record and returns it. Fails when the
    /// alias already exists (use [`Self::upsert_route`] to replace).
    pub async fn insert_route(&self, record: &RouteRecord) -> Result<RouteRecord, StoreError> {
        sqlx::query(
            "INSERT INTO routes (alias, recipe_ids_json, assignment_name, \
             fallback_assignment_names_json, owns_assignments, \
             legacy_recipe_ids_json, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(&record.alias)
        .bind(&record.recipe_ids_json)
        .bind(&record.assignment_name)
        .bind(&record.fallback_assignment_names_json)
        .bind(record.owns_assignments)
        .bind(&record.legacy_recipe_ids_json)
        .bind(record.created_at)
        .bind(record.updated_at)
        .execute(&self.pool)
        .await?;
        Ok(record.clone())
    }

    /// Fetches one `Route` by alias, if present.
    pub async fn get_route(&self, alias: &str) -> Result<Option<RouteRecord>, StoreError> {
        let record = sqlx::query_as::<_, RouteRecord>(
            "SELECT alias, recipe_ids_json, assignment_name, \
             fallback_assignment_names_json, owns_assignments, \
             legacy_recipe_ids_json, created_at, updated_at \
             FROM routes WHERE alias = ?",
        )
        .bind(alias)
        .fetch_optional(&self.pool)
        .await?;
        Ok(record)
    }

    /// Lists all `Route` records oldest-first.
    pub async fn list_routes(&self) -> Result<Vec<RouteRecord>, StoreError> {
        let records = sqlx::query_as::<_, RouteRecord>(
            "SELECT alias, recipe_ids_json, assignment_name, \
             fallback_assignment_names_json, owns_assignments, \
             legacy_recipe_ids_json, created_at, updated_at FROM routes \
             ORDER BY created_at ASC, alias ASC",
        )
        .fetch_all(&self.pool)
        .await?;
        Ok(records)
    }

    /// Updates one `Route` record; returns `true` if a row matched.
    pub async fn update_route(&self, record: &RouteRecord) -> Result<bool, StoreError> {
        let result = sqlx::query(
            "UPDATE routes SET recipe_ids_json = ?, assignment_name = ?, \
             fallback_assignment_names_json = ?, owns_assignments = ?, \
             legacy_recipe_ids_json = ?, created_at = ?, \
             updated_at = ? WHERE alias = ?",
        )
        .bind(&record.recipe_ids_json)
        .bind(&record.assignment_name)
        .bind(&record.fallback_assignment_names_json)
        .bind(record.owns_assignments)
        .bind(&record.legacy_recipe_ids_json)
        .bind(record.created_at)
        .bind(record.updated_at)
        .bind(&record.alias)
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected() > 0)
    }

    /// Inserts a `Route` record, or updates `recipe_ids_json`,
    /// `assignment_name`/`legacy_recipe_ids_json` (S-25), the
    /// ordered failover chain columns (issue #281), and `updated_at`
    /// of the existing row with the same alias (preserving its
    /// original `created_at`).
    pub async fn upsert_route(&self, record: &RouteRecord) -> Result<RouteRecord, StoreError> {
        // RETURNING yields the persisted row (stored `created_at`
        // survives a conflict update).
        sqlx::query_as::<_, RouteRecord>(
            "INSERT INTO routes (alias, recipe_ids_json, assignment_name, \
             fallback_assignment_names_json, owns_assignments, \
             legacy_recipe_ids_json, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?) \
             ON CONFLICT(alias) DO UPDATE SET \
             recipe_ids_json = excluded.recipe_ids_json, \
             assignment_name = excluded.assignment_name, \
             fallback_assignment_names_json = excluded.fallback_assignment_names_json, \
             owns_assignments = excluded.owns_assignments, \
             legacy_recipe_ids_json = excluded.legacy_recipe_ids_json, \
             updated_at = excluded.updated_at \
             RETURNING alias, recipe_ids_json, assignment_name, \
             fallback_assignment_names_json, owns_assignments, \
             legacy_recipe_ids_json, created_at, updated_at",
        )
        .bind(&record.alias)
        .bind(&record.recipe_ids_json)
        .bind(&record.assignment_name)
        .bind(&record.fallback_assignment_names_json)
        .bind(record.owns_assignments)
        .bind(&record.legacy_recipe_ids_json)
        .bind(record.created_at)
        .bind(record.updated_at)
        .fetch_one(&self.pool)
        .await
        .map_err(StoreError::from)
    }

    /// Deletes one `Route` by alias; returns `true` if a row was removed.
    pub async fn delete_route(&self, alias: &str) -> Result<bool, StoreError> {
        let result = sqlx::query("DELETE FROM routes WHERE alias = ?")
            .bind(alias)
            .execute(&self.pool)
            .await?;
        Ok(result.rows_affected() > 0)
    }

    /// Atomically persists one Route update: upserts the Route row
    /// (preserving `created_at` on conflict), upserts the implicit
    /// Assignment rows with their ordered metadata, and deletes the
    /// removed owned Assignment rows, all in one transaction
    /// (issue #281 lifecycle).
    ///
    /// # Errors
    ///
    /// Bubbles up the underlying [`StoreError`]; the transaction rolls
    /// back on any failure.
    pub async fn apply_route_update(
        &self,
        route: &RouteRecord,
        assignments_upsert: &[AssignmentRecord],
        assignments_delete: &[String],
    ) -> Result<RouteRecord, StoreError> {
        let mut tx = self.pool.begin().await?;
        let persisted = sqlx::query_as::<_, RouteRecord>(
            "INSERT INTO routes (alias, recipe_ids_json, assignment_name, \
             fallback_assignment_names_json, owns_assignments, \
             legacy_recipe_ids_json, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?) \
             ON CONFLICT(alias) DO UPDATE SET \
             recipe_ids_json = excluded.recipe_ids_json, \
             assignment_name = excluded.assignment_name, \
             fallback_assignment_names_json = excluded.fallback_assignment_names_json, \
             owns_assignments = excluded.owns_assignments, \
             legacy_recipe_ids_json = excluded.legacy_recipe_ids_json, \
             updated_at = excluded.updated_at \
             RETURNING alias, recipe_ids_json, assignment_name, \
             fallback_assignment_names_json, owns_assignments, \
             legacy_recipe_ids_json, created_at, updated_at",
        )
        .bind(&route.alias)
        .bind(&route.recipe_ids_json)
        .bind(&route.assignment_name)
        .bind(&route.fallback_assignment_names_json)
        .bind(route.owns_assignments)
        .bind(&route.legacy_recipe_ids_json)
        .bind(route.created_at)
        .bind(route.updated_at)
        .fetch_one(&mut *tx)
        .await?;
        for record in assignments_upsert {
            sqlx::query(
                "INSERT INTO assignments (name, recipe_id, tune_ref, execution_mode, \
                 pinned, priority, max_inflight, overrides_json, created_at, updated_at) \
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?) \
                 ON CONFLICT(name) DO UPDATE SET \
                 recipe_id = excluded.recipe_id, \
                 tune_ref = excluded.tune_ref, \
                 execution_mode = excluded.execution_mode, \
                 pinned = excluded.pinned, \
                 priority = excluded.priority, \
                 max_inflight = excluded.max_inflight, \
                 overrides_json = excluded.overrides_json, \
                 updated_at = excluded.updated_at",
            )
            .bind(&record.name)
            .bind(&record.recipe_id)
            .bind(&record.tune_ref)
            .bind(&record.execution_mode)
            .bind(record.pinned)
            .bind(record.priority)
            .bind(record.max_inflight)
            .bind(&record.overrides_json)
            .bind(record.created_at)
            .bind(record.updated_at)
            .execute(&mut *tx)
            .await?;
        }
        for name in assignments_delete {
            sqlx::query("DELETE FROM assignments WHERE name = ?")
                .bind(name)
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
        Ok(persisted)
    }

    /// Atomically deletes one Route row and the owned Assignment rows
    /// listed in `assignments_delete` (issue #281). Returns `false`
    /// (rolling back) when the Route row did not exist.
    ///
    /// # Errors
    ///
    /// Bubbles up the underlying [`StoreError`].
    pub async fn delete_route_and_assignments(
        &self,
        alias: &str,
        assignments_delete: &[String],
    ) -> Result<bool, StoreError> {
        let mut tx = self.pool.begin().await?;
        let result = sqlx::query("DELETE FROM routes WHERE alias = ?")
            .bind(alias)
            .execute(&mut *tx)
            .await?;
        if result.rows_affected() == 0 {
            return Ok(false);
        }
        for name in assignments_delete {
            sqlx::query("DELETE FROM assignments WHERE name = ?")
                .bind(name)
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
        Ok(true)
    }

    /// Inserts an `Assignment` record and returns it. Fails when
    /// the name already exists (use [`Self::upsert_assignment`]).
    pub async fn insert_assignment(
        &self,
        record: &AssignmentRecord,
    ) -> Result<AssignmentRecord, StoreError> {
        sqlx::query_as::<_, AssignmentRecord>(
            "INSERT INTO assignments (name, recipe_id, tune_ref, execution_mode, \
             pinned, priority, max_inflight, overrides_json, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?) \
             RETURNING name, recipe_id, tune_ref, execution_mode, pinned, \
             priority, max_inflight, overrides_json, created_at, updated_at",
        )
        .bind(&record.name)
        .bind(&record.recipe_id)
        .bind(&record.tune_ref)
        .bind(&record.execution_mode)
        .bind(record.pinned)
        .bind(record.priority)
        .bind(record.max_inflight)
        .bind(&record.overrides_json)
        .bind(record.created_at)
        .bind(record.updated_at)
        .fetch_one(&self.pool)
        .await
        .map_err(StoreError::from)
    }

    /// Fetches one `Assignment` by name, if present.
    pub async fn get_assignment(&self, name: &str) -> Result<Option<AssignmentRecord>, StoreError> {
        let record = sqlx::query_as::<_, AssignmentRecord>(
            "SELECT name, recipe_id, tune_ref, execution_mode, pinned, \
             priority, max_inflight, overrides_json, created_at, updated_at \
             FROM assignments WHERE name = ?",
        )
        .bind(name)
        .fetch_optional(&self.pool)
        .await?;
        Ok(record)
    }

    /// Lists all `Assignment` records oldest-first.
    pub async fn list_assignments(&self) -> Result<Vec<AssignmentRecord>, StoreError> {
        let records = sqlx::query_as::<_, AssignmentRecord>(
            "SELECT name, recipe_id, tune_ref, execution_mode, pinned, \
             priority, max_inflight, overrides_json, created_at, updated_at FROM assignments \
             ORDER BY created_at ASC, name ASC",
        )
        .fetch_all(&self.pool)
        .await?;
        Ok(records)
    }

    /// Inserts an `Assignment` record, or updates its binding
    /// columns and `updated_at` (preserving the original
    /// `created_at`, the S-01 upsert precedent).
    pub async fn upsert_assignment(
        &self,
        record: &AssignmentRecord,
    ) -> Result<AssignmentRecord, StoreError> {
        sqlx::query_as::<_, AssignmentRecord>(
            "INSERT INTO assignments (name, recipe_id, tune_ref, execution_mode, \
             pinned, priority, max_inflight, overrides_json, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?) \
             ON CONFLICT(name) DO UPDATE SET \
             recipe_id = excluded.recipe_id, \
             tune_ref = excluded.tune_ref, \
             execution_mode = excluded.execution_mode, \
             pinned = excluded.pinned, \
             priority = excluded.priority, \
             max_inflight = excluded.max_inflight, \
             overrides_json = excluded.overrides_json, \
             updated_at = excluded.updated_at \
             RETURNING name, recipe_id, tune_ref, execution_mode, pinned, \
             priority, max_inflight, overrides_json, created_at, updated_at",
        )
        .bind(&record.name)
        .bind(&record.recipe_id)
        .bind(&record.tune_ref)
        .bind(&record.execution_mode)
        .bind(record.pinned)
        .bind(record.priority)
        .bind(record.max_inflight)
        .bind(&record.overrides_json)
        .bind(record.created_at)
        .bind(record.updated_at)
        .fetch_one(&self.pool)
        .await
        .map_err(StoreError::from)
    }

    /// Updates one `Assignment`'s persistent pin intent and
    /// `updated_at`; returns `true` if a row matched. The
    /// operator-pin write-back (S-25 fix): pin intent lives here
    /// durably, so an operator unpin survives the next load
    /// instead of being silently re-pinned from stale intent.
    pub async fn update_assignment_pinned(
        &self,
        name: &str,
        pinned: bool,
        now_ms: i64,
    ) -> Result<bool, StoreError> {
        let result =
            sqlx::query("UPDATE assignments SET pinned = ?, updated_at = ? WHERE name = ?")
                .bind(pinned)
                .bind(now_ms)
                .bind(name)
                .execute(&self.pool)
                .await?;
        Ok(result.rows_affected() > 0)
    }

    /// Updates one `Assignment`'s `tune_ref` and `updated_at` only;
    /// returns `true` if a row matched. Used by the S-26 boot
    /// migration so an unparseable/operator `overrides_json` is
    /// preserved untouched instead of being rewritten as NULL.
    pub async fn update_assignment_tune_ref(
        &self,
        name: &str,
        tune_ref: &str,
        now_ms: i64,
    ) -> Result<bool, StoreError> {
        let result =
            sqlx::query("UPDATE assignments SET tune_ref = ?, updated_at = ? WHERE name = ?")
                .bind(tune_ref)
                .bind(now_ms)
                .bind(name)
                .execute(&self.pool)
                .await?;
        Ok(result.rows_affected() > 0)
    }

    /// Inserts one `Tune` record and returns it. Fails when the
    /// id already exists (use [`Self::upsert_tune`]).
    pub async fn insert_tune(&self, record: &TuneRecord) -> Result<TuneRecord, StoreError> {
        sqlx::query_as::<_, TuneRecord>(
            "INSERT INTO tunes (id, tune_json, seed_stamp, edited, \
             created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?) \
             RETURNING id, tune_json, seed_stamp, edited, created_at, updated_at",
        )
        .bind(&record.id)
        .bind(&record.tune_json)
        .bind(&record.seed_stamp)
        .bind(i64::from(record.edited))
        .bind(record.created_at)
        .bind(record.updated_at)
        .fetch_one(&self.pool)
        .await
        .map_err(StoreError::from)
    }

    /// Fetches one `Tune` record by id, if present.
    pub async fn get_tune(&self, id: &str) -> Result<Option<TuneRecord>, StoreError> {
        let record = sqlx::query_as::<_, TuneRecord>(
            "SELECT id, tune_json, seed_stamp, edited, created_at, updated_at \
             FROM tunes WHERE id = ?",
        )
        .bind(id)
        .fetch_optional(&self.pool)
        .await?;
        Ok(record)
    }

    /// Lists all `Tune` records, oldest first.
    pub async fn list_tunes(&self) -> Result<Vec<TuneRecord>, StoreError> {
        let records = sqlx::query_as::<_, TuneRecord>(
            "SELECT id, tune_json, seed_stamp, edited, created_at, updated_at \
             FROM tunes ORDER BY created_at ASC, id ASC",
        )
        .fetch_all(&self.pool)
        .await?;
        Ok(records)
    }

    /// Inserts a `Tune` record, or updates its values/stamp and
    /// `updated_at` (preserving the original `created_at`, the
    /// Assignment upsert precedent).
    pub async fn upsert_tune(&self, record: &TuneRecord) -> Result<TuneRecord, StoreError> {
        sqlx::query_as::<_, TuneRecord>(
            "INSERT INTO tunes (id, tune_json, seed_stamp, edited, \
             created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?) \
             ON CONFLICT(id) DO UPDATE SET \
             tune_json = excluded.tune_json, \
             seed_stamp = excluded.seed_stamp, \
             edited = excluded.edited, \
             updated_at = excluded.updated_at \
             RETURNING id, tune_json, seed_stamp, edited, created_at, updated_at",
        )
        .bind(&record.id)
        .bind(&record.tune_json)
        .bind(&record.seed_stamp)
        .bind(i64::from(record.edited))
        .bind(record.created_at)
        .bind(record.updated_at)
        .fetch_one(&self.pool)
        .await
        .map_err(StoreError::from)
    }

    /// Deletes one `Tune` record; returns `true` if a row was
    /// removed. (Restore = upsert with the shipped values;
    /// deleting a built-in via the API is refused — ADR-0007.)
    pub async fn delete_tune(&self, id: &str) -> Result<bool, StoreError> {
        let result = sqlx::query("DELETE FROM tunes WHERE id = ?")
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(result.rows_affected() > 0)
    }

    /// Deletes one `Assignment` by name; returns `true` if a row
    /// was removed. (Rename = delete+create, ADR-0005 Q3.)
    pub async fn delete_assignment(&self, name: &str) -> Result<bool, StoreError> {
        let result = sqlx::query("DELETE FROM assignments WHERE name = ?")
            .bind(name)
            .execute(&self.pool)
            .await?;
        Ok(result.rows_affected() > 0)
    }

    /// Applies one computed lineup converge plan atomically (S-59,
    /// S-28 seam): all assignment/route upserts and deletes run in a
    /// single `SQLite` transaction so a failure leaves the previous
    /// lineup intact. Assignment deletes carry a `pinned = 0` guard
    /// at the storage boundary so a stale plan can never delete a
    /// locally pinned row.
    pub async fn apply_lineup(
        &self,
        assignments_upsert: &[AssignmentRecord],
        assignments_delete: &[String],
        routes_upsert: &[RouteRecord],
        routes_delete: &[String],
    ) -> Result<(), StoreError> {
        let mut tx = self.pool.begin().await?;
        for name in assignments_delete {
            sqlx::query("DELETE FROM assignments WHERE name = ? AND pinned = 0")
                .bind(name)
                .execute(&mut *tx)
                .await?;
        }
        for record in assignments_upsert {
            // Protect a stored pin inside the same statement: a pin
            // applied after the planner snapshot (or a pinned row
            // hidden from the active map by quarantine) must never be
            // overwritten/reset by an upsert. `WHERE assignments.pinned
            // = 0` makes SQLite skip the conflicting update (0 rows
            // affected), which we surface as a conflict so the caller
            // never installs a target that disagrees with the store.
            let result = sqlx::query(
                "INSERT INTO assignments (name, recipe_id, tune_ref, execution_mode, \
                 pinned, priority, max_inflight, overrides_json, created_at, updated_at) \
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?) \
                 ON CONFLICT(name) DO UPDATE SET \
                 recipe_id = excluded.recipe_id, \
                 tune_ref = excluded.tune_ref, \
                 execution_mode = excluded.execution_mode, \
                 pinned = excluded.pinned, \
                 priority = excluded.priority, \
                 max_inflight = excluded.max_inflight, \
                 overrides_json = excluded.overrides_json, \
                 updated_at = excluded.updated_at \
                 WHERE assignments.pinned = 0",
            )
            .bind(&record.name)
            .bind(&record.recipe_id)
            .bind(&record.tune_ref)
            .bind(&record.execution_mode)
            .bind(record.pinned)
            .bind(record.priority)
            .bind(record.max_inflight)
            .bind(&record.overrides_json)
            .bind(record.created_at)
            .bind(record.updated_at)
            .execute(&mut *tx)
            .await?;
            if result.rows_affected() == 0 {
                return Err(StoreError::LineupPinnedConflict {
                    name: record.name.clone(),
                });
            }
        }
        for alias in routes_delete {
            sqlx::query("DELETE FROM routes WHERE alias = ?")
                .bind(alias)
                .execute(&mut *tx)
                .await?;
        }
        for record in routes_upsert {
            sqlx::query(
                "INSERT INTO routes (alias, recipe_ids_json, assignment_name, \
                 fallback_assignment_names_json, owns_assignments, \
                 legacy_recipe_ids_json, created_at, updated_at) \
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?) \
                 ON CONFLICT(alias) DO UPDATE SET \
                 recipe_ids_json = excluded.recipe_ids_json, \
                 assignment_name = excluded.assignment_name, \
                 fallback_assignment_names_json = excluded.fallback_assignment_names_json, \
                 owns_assignments = excluded.owns_assignments, \
                 legacy_recipe_ids_json = excluded.legacy_recipe_ids_json, \
                 updated_at = excluded.updated_at",
            )
            .bind(&record.alias)
            .bind(&record.recipe_ids_json)
            .bind(&record.assignment_name)
            .bind(&record.fallback_assignment_names_json)
            .bind(record.owns_assignments)
            .bind(&record.legacy_recipe_ids_json)
            .bind(record.created_at)
            .bind(record.updated_at)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok(())
    }

    /// Inserts a download record and returns it.
    pub async fn insert_download(
        &self,
        record: &DownloadRecord,
    ) -> Result<DownloadRecord, StoreError> {
        sqlx::query(
            "INSERT INTO downloads (id, recipe_id, source, dest_path, total_bytes, \
             downloaded_bytes, sha256, state, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(&record.id)
        .bind(&record.recipe_id)
        .bind(&record.source)
        .bind(&record.dest_path)
        .bind(record.total_bytes)
        .bind(record.downloaded_bytes)
        .bind(&record.sha256)
        .bind(&record.state)
        .bind(record.created_at)
        .bind(record.updated_at)
        .execute(&self.pool)
        .await?;
        Ok(record.clone())
    }

    /// Fetches one download by id, if present.
    pub async fn get_download(&self, id: &str) -> Result<Option<DownloadRecord>, StoreError> {
        let record = sqlx::query_as::<_, DownloadRecord>(
            "SELECT id, recipe_id, source, dest_path, total_bytes, \
             downloaded_bytes, sha256, state, created_at, updated_at \
             FROM downloads WHERE id = ?",
        )
        .bind(id)
        .fetch_optional(&self.pool)
        .await?;
        Ok(record)
    }

    /// Lists all download records oldest-first.
    pub async fn list_downloads(&self) -> Result<Vec<DownloadRecord>, StoreError> {
        let records = sqlx::query_as::<_, DownloadRecord>(
            "SELECT id, recipe_id, source, dest_path, total_bytes, \
             downloaded_bytes, sha256, state, created_at, updated_at \
             FROM downloads ORDER BY created_at ASC, id ASC",
        )
        .fetch_all(&self.pool)
        .await?;
        Ok(records)
    }

    /// Updates one download record; returns `true` if a row matched.
    pub async fn update_download(&self, record: &DownloadRecord) -> Result<bool, StoreError> {
        let result = sqlx::query(
            "UPDATE downloads SET recipe_id = ?, source = ?, dest_path = ?, \
             total_bytes = ?, downloaded_bytes = ?, sha256 = ?, state = ?, \
             created_at = ?, updated_at = ? WHERE id = ?",
        )
        .bind(&record.recipe_id)
        .bind(&record.source)
        .bind(&record.dest_path)
        .bind(record.total_bytes)
        .bind(record.downloaded_bytes)
        .bind(&record.sha256)
        .bind(&record.state)
        .bind(record.created_at)
        .bind(record.updated_at)
        .bind(&record.id)
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected() > 0)
    }

    /// Deletes one download by id; returns `true` if a row was removed.
    pub async fn delete_download(&self, id: &str) -> Result<bool, StoreError> {
        let result = sqlx::query("DELETE FROM downloads WHERE id = ?")
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(result.rows_affected() > 0)
    }

    /// Inserts an API key record (hash only) and returns it.
    pub async fn insert_api_key(&self, record: &ApiKeyRecord) -> Result<ApiKeyRecord, StoreError> {
        sqlx::query(
            "INSERT INTO api_keys (id, label, key_hash, created_at_unix_ms, disabled, scopes) \
             VALUES (?, ?, ?, ?, ?, ?)",
        )
        .bind(&record.id)
        .bind(&record.label)
        .bind(&record.key_hash)
        .bind(record.created_at_unix_ms)
        .bind(record.disabled)
        .bind(&record.scopes)
        .execute(&self.pool)
        .await?;
        Ok(record.clone())
    }

    /// Fetches one API key by id, if present.
    pub async fn get_api_key(&self, id: &str) -> Result<Option<ApiKeyRecord>, StoreError> {
        let record = sqlx::query_as::<_, ApiKeyRecord>(
            "SELECT id, label, key_hash, created_at_unix_ms, disabled, scopes \
             FROM api_keys WHERE id = ?",
        )
        .bind(id)
        .fetch_optional(&self.pool)
        .await?;
        Ok(record)
    }

    /// Fetches one API key by its `SHA-256` hex digest, if present.
    pub async fn get_api_key_by_hash(
        &self,
        key_hash: &str,
    ) -> Result<Option<ApiKeyRecord>, StoreError> {
        let record = sqlx::query_as::<_, ApiKeyRecord>(
            "SELECT id, label, key_hash, created_at_unix_ms, disabled, scopes \
             FROM api_keys WHERE key_hash = ?",
        )
        .bind(key_hash)
        .fetch_optional(&self.pool)
        .await?;
        Ok(record)
    }

    /// Lists all API key records oldest-first.
    pub async fn list_api_keys(&self) -> Result<Vec<ApiKeyRecord>, StoreError> {
        let records = sqlx::query_as::<_, ApiKeyRecord>(
            "SELECT id, label, key_hash, created_at_unix_ms, disabled, scopes \
             FROM api_keys ORDER BY created_at_unix_ms ASC, id ASC",
        )
        .fetch_all(&self.pool)
        .await?;
        Ok(records)
    }

    /// Updates one API key record; returns `true` if a row matched.
    pub async fn update_api_key(&self, record: &ApiKeyRecord) -> Result<bool, StoreError> {
        let result = sqlx::query(
            "UPDATE api_keys SET label = ?, key_hash = ?, \
             created_at_unix_ms = ?, disabled = ?, scopes = ? WHERE id = ?",
        )
        .bind(&record.label)
        .bind(&record.key_hash)
        .bind(record.created_at_unix_ms)
        .bind(record.disabled)
        .bind(&record.scopes)
        .bind(&record.id)
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected() > 0)
    }

    /// Deletes one API key by id; returns `true` if a row was removed.
    pub async fn delete_api_key(&self, id: &str) -> Result<bool, StoreError> {
        let result = sqlx::query("DELETE FROM api_keys WHERE id = ?")
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(result.rows_affected() > 0)
    }

    /// Inserts a chat record and returns it.
    pub async fn insert_chat(&self, record: &ChatRecord) -> Result<ChatRecord, StoreError> {
        sqlx::query(
            "INSERT INTO chats (id, title, route_alias, recipe_id, created_at, \
             updated_at) VALUES (?, ?, ?, ?, ?, ?)",
        )
        .bind(&record.id)
        .bind(&record.title)
        .bind(&record.route_alias)
        .bind(&record.recipe_id)
        .bind(record.created_at)
        .bind(record.updated_at)
        .execute(&self.pool)
        .await?;
        Ok(record.clone())
    }

    /// Fetches one chat by id, if present.
    pub async fn get_chat(&self, id: &str) -> Result<Option<ChatRecord>, StoreError> {
        let record = sqlx::query_as::<_, ChatRecord>(
            "SELECT id, title, route_alias, recipe_id, created_at, updated_at \
             FROM chats WHERE id = ?",
        )
        .bind(id)
        .fetch_optional(&self.pool)
        .await?;
        Ok(record)
    }

    /// Lists all chat records oldest-first.
    pub async fn list_chats(&self) -> Result<Vec<ChatRecord>, StoreError> {
        let records = sqlx::query_as::<_, ChatRecord>(
            "SELECT id, title, route_alias, recipe_id, created_at, updated_at \
             FROM chats ORDER BY created_at ASC, id ASC",
        )
        .fetch_all(&self.pool)
        .await?;
        Ok(records)
    }

    /// Updates one chat record; returns `true` if a row matched.
    pub async fn update_chat(&self, record: &ChatRecord) -> Result<bool, StoreError> {
        let result = sqlx::query(
            "UPDATE chats SET title = ?, route_alias = ?, recipe_id = ?, \
             created_at = ?, updated_at = ? WHERE id = ?",
        )
        .bind(&record.title)
        .bind(&record.route_alias)
        .bind(&record.recipe_id)
        .bind(record.created_at)
        .bind(record.updated_at)
        .bind(&record.id)
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected() > 0)
    }

    /// Applies only the present fields to one chat in a single
    /// atomic UPDATE (fields are `COALESCE`d from the stored row in
    /// SQL, so concurrent field edits cannot revert each other).
    /// `created_at` is preserved from the stored row.
    pub async fn merge_chat_fields(
        &self,
        id: &str,
        title: Option<&str>,
        route_alias: Option<&str>,
        recipe_id: Option<&str>,
        updated_at: i64,
    ) -> Result<bool, StoreError> {
        let result = sqlx::query(
            "UPDATE chats SET \
             title = COALESCE(?, title), \
             route_alias = COALESCE(?, route_alias), \
             recipe_id = COALESCE(?, recipe_id), \
             updated_at = ? \
             WHERE id = ?",
        )
        .bind(title)
        .bind(route_alias)
        .bind(recipe_id)
        .bind(updated_at)
        .bind(id)
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected() > 0)
    }

    /// Deletes one chat by id (cascading to its messages); returns `true`
    /// if a row was removed.
    pub async fn delete_chat(&self, id: &str) -> Result<bool, StoreError> {
        let result = sqlx::query("DELETE FROM chats WHERE id = ?")
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(result.rows_affected() > 0)
    }

    /// Inserts one chat message and returns it. Fails when `chat_id` does
    /// not reference an existing chat.
    pub async fn insert_chat_message(
        &self,
        record: &ChatMessageRecord,
    ) -> Result<ChatMessageRecord, StoreError> {
        sqlx::query(
            "INSERT INTO chat_messages (id, chat_id, role, content, created_at) \
             VALUES (?, ?, ?, ?, ?)",
        )
        .bind(&record.id)
        .bind(&record.chat_id)
        .bind(&record.role)
        .bind(&record.content)
        .bind(record.created_at)
        .execute(&self.pool)
        .await?;
        Ok(record.clone())
    }

    /// Fetches one chat message by id, if present.
    pub async fn get_chat_message(
        &self,
        id: &str,
    ) -> Result<Option<ChatMessageRecord>, StoreError> {
        let record = sqlx::query_as::<_, ChatMessageRecord>(
            "SELECT id, chat_id, role, content, created_at \
             FROM chat_messages WHERE id = ?",
        )
        .bind(id)
        .fetch_optional(&self.pool)
        .await?;
        Ok(record)
    }

    /// Lists the messages of one chat oldest-first.
    pub async fn list_chat_messages(
        &self,
        chat_id: &str,
    ) -> Result<Vec<ChatMessageRecord>, StoreError> {
        let records = sqlx::query_as::<_, ChatMessageRecord>(
            "SELECT id, chat_id, role, content, created_at \
             FROM chat_messages WHERE chat_id = ? \
             ORDER BY created_at ASC, id ASC",
        )
        .bind(chat_id)
        .fetch_all(&self.pool)
        .await?;
        Ok(records)
    }

    /// Updates one chat message; returns `true` if a row matched.
    pub async fn update_chat_message(
        &self,
        record: &ChatMessageRecord,
    ) -> Result<bool, StoreError> {
        let result = sqlx::query(
            "UPDATE chat_messages SET chat_id = ?, role = ?, content = ?, \
             created_at = ? WHERE id = ?",
        )
        .bind(&record.chat_id)
        .bind(&record.role)
        .bind(&record.content)
        .bind(record.created_at)
        .bind(&record.id)
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected() > 0)
    }

    /// Deletes one chat message by id; returns `true` if a row was removed.
    pub async fn delete_chat_message(&self, id: &str) -> Result<bool, StoreError> {
        let result = sqlx::query("DELETE FROM chat_messages WHERE id = ?")
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(result.rows_affected() > 0)
    }

    /// Inserts a prompt record and returns it.
    pub async fn insert_prompt(&self, record: &PromptRecord) -> Result<PromptRecord, StoreError> {
        sqlx::query(
            "INSERT INTO prompts (id, title, body, system_prompt, created_at, \
             updated_at) VALUES (?, ?, ?, ?, ?, ?)",
        )
        .bind(&record.id)
        .bind(&record.title)
        .bind(&record.body)
        .bind(&record.system_prompt)
        .bind(record.created_at)
        .bind(record.updated_at)
        .execute(&self.pool)
        .await?;
        Ok(record.clone())
    }

    /// Fetches one prompt by id, if present.
    pub async fn get_prompt(&self, id: &str) -> Result<Option<PromptRecord>, StoreError> {
        let record = sqlx::query_as::<_, PromptRecord>(
            "SELECT id, title, body, system_prompt, created_at, updated_at \
             FROM prompts WHERE id = ?",
        )
        .bind(id)
        .fetch_optional(&self.pool)
        .await?;
        Ok(record)
    }

    /// Lists all prompt records oldest-first.
    pub async fn list_prompts(&self) -> Result<Vec<PromptRecord>, StoreError> {
        let records = sqlx::query_as::<_, PromptRecord>(
            "SELECT id, title, body, system_prompt, created_at, updated_at \
             FROM prompts ORDER BY created_at ASC, id ASC",
        )
        .fetch_all(&self.pool)
        .await?;
        Ok(records)
    }

    /// Updates one prompt record; returns `true` if a row matched.
    pub async fn update_prompt(&self, record: &PromptRecord) -> Result<bool, StoreError> {
        let result = sqlx::query(
            "UPDATE prompts SET title = ?, body = ?, system_prompt = ?, \
             created_at = ?, updated_at = ? WHERE id = ?",
        )
        .bind(&record.title)
        .bind(&record.body)
        .bind(&record.system_prompt)
        .bind(record.created_at)
        .bind(record.updated_at)
        .bind(&record.id)
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected() > 0)
    }

    /// Applies only the present fields to one prompt in a single
    /// atomic UPDATE (fields are `COALESCE`d from the stored row in
    /// SQL, so concurrent field edits cannot revert each other).
    /// `created_at` is preserved from the stored row.
    pub async fn merge_prompt_fields(
        &self,
        id: &str,
        title: Option<&str>,
        body: Option<&str>,
        system_prompt: Option<&str>,
        updated_at: i64,
    ) -> Result<bool, StoreError> {
        let result = sqlx::query(
            "UPDATE prompts SET \
             title = COALESCE(?, title), \
             body = COALESCE(?, body), \
             system_prompt = COALESCE(?, system_prompt), \
             updated_at = ? \
             WHERE id = ?",
        )
        .bind(title)
        .bind(body)
        .bind(system_prompt)
        .bind(updated_at)
        .bind(id)
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected() > 0)
    }

    /// Deletes one prompt by id; returns `true` if a row was removed.
    pub async fn delete_prompt(&self, id: &str) -> Result<bool, StoreError> {
        let result = sqlx::query("DELETE FROM prompts WHERE id = ?")
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(result.rows_affected() > 0)
    }

    /// Inserts a benchmark record and returns it. `NaN` measurements are
    /// rejected because `SQLite` stores them as `NULL`, which would make
    /// the returned record differ from a later read.
    pub async fn insert_benchmark(
        &self,
        record: &BenchmarkRecord,
    ) -> Result<BenchmarkRecord, StoreError> {
        validate_benchmark_measurements(record)?;
        sqlx::query(
            "INSERT INTO benchmarks (id, recipe_id, route, engine, ttft_ms, \
             prefill_tok_s, decode_tok_s, peak_gtt_bytes, peak_vram_bytes, \
             created_at, notes, report_json, outcome, heuristic, \
             workload_json, host_json, engine_digest, engine_build, lane, \
             device, argv_hash, cell_key) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(&record.id)
        .bind(&record.recipe_id)
        .bind(&record.route)
        .bind(&record.engine)
        .bind(record.ttft_ms)
        .bind(record.prefill_tok_s)
        .bind(record.decode_tok_s)
        .bind(record.peak_gtt_bytes)
        .bind(record.peak_vram_bytes)
        .bind(record.created_at)
        .bind(&record.notes)
        .bind(&record.report_json)
        .bind(&record.outcome)
        .bind(record.heuristic)
        .bind(&record.workload_json)
        .bind(&record.host_json)
        .bind(&record.engine_digest)
        .bind(&record.engine_build)
        .bind(&record.lane)
        .bind(&record.device)
        .bind(&record.argv_hash)
        .bind(&record.cell_key)
        .execute(&self.pool)
        .await?;
        Ok(record.clone())
    }

    /// Fetches one benchmark by id, if present.
    pub async fn get_benchmark(&self, id: &str) -> Result<Option<BenchmarkRecord>, StoreError> {
        let record = sqlx::query_as::<_, BenchmarkRecord>(
            "SELECT id, recipe_id, route, engine, ttft_ms, prefill_tok_s, \
             decode_tok_s, peak_gtt_bytes, peak_vram_bytes, created_at, \
             notes, report_json, outcome, heuristic, workload_json, \
             host_json, engine_digest, engine_build, lane, device, \
             argv_hash, cell_key FROM benchmarks WHERE id = ?",
        )
        .bind(id)
        .fetch_optional(&self.pool)
        .await?;
        Ok(record)
    }

    /// Lists all benchmark records oldest-first.
    pub async fn list_benchmarks(&self) -> Result<Vec<BenchmarkRecord>, StoreError> {
        let records = sqlx::query_as::<_, BenchmarkRecord>(
            "SELECT id, recipe_id, route, engine, ttft_ms, prefill_tok_s, \
             decode_tok_s, peak_gtt_bytes, peak_vram_bytes, created_at, \
             notes, report_json, outcome, heuristic, workload_json, \
             host_json, engine_digest, engine_build, lane, device, \
             argv_hash, cell_key FROM benchmarks \
             ORDER BY created_at ASC, id ASC",
        )
        .fetch_all(&self.pool)
        .await?;
        Ok(records)
    }

    /// Updates one benchmark record; returns `true` if a row matched.
    pub async fn update_benchmark(&self, record: &BenchmarkRecord) -> Result<bool, StoreError> {
        validate_benchmark_measurements(record)?;
        let result = sqlx::query(
            "UPDATE benchmarks SET recipe_id = ?, route = ?, engine = ?, \
             ttft_ms = ?, prefill_tok_s = ?, decode_tok_s = ?, \
             peak_gtt_bytes = ?, peak_vram_bytes = ?, created_at = ?, \
             notes = ?, report_json = ?, outcome = ?, heuristic = ?, \
             workload_json = ?, host_json = ?, engine_digest = ?, \
             engine_build = ?, lane = ?, device = ?, argv_hash = ?, \
             cell_key = ? WHERE id = ?",
        )
        .bind(&record.recipe_id)
        .bind(&record.route)
        .bind(&record.engine)
        .bind(record.ttft_ms)
        .bind(record.prefill_tok_s)
        .bind(record.decode_tok_s)
        .bind(record.peak_gtt_bytes)
        .bind(record.peak_vram_bytes)
        .bind(record.created_at)
        .bind(&record.notes)
        .bind(&record.report_json)
        .bind(&record.outcome)
        .bind(record.heuristic)
        .bind(&record.workload_json)
        .bind(&record.host_json)
        .bind(&record.engine_digest)
        .bind(&record.engine_build)
        .bind(&record.lane)
        .bind(&record.device)
        .bind(&record.argv_hash)
        .bind(&record.cell_key)
        .bind(&record.id)
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected() > 0)
    }

    /// Deletes one benchmark by id; returns `true` if a row was removed.
    pub async fn delete_benchmark(&self, id: &str) -> Result<bool, StoreError> {
        let result = sqlx::query("DELETE FROM benchmarks WHERE id = ?")
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(result.rows_affected() > 0)
    }

    /// Appends one audit row and returns it as persisted (the
    /// `AUTOINCREMENT` id comes from `RETURNING`; the input `id`
    /// is ignored). The gateway calls this best-effort: a failed
    /// audit write logs a warning and never fails the mutation
    /// (S-12).
    pub async fn insert_audit(&self, record: &AuditRecord) -> Result<AuditRecord, StoreError> {
        sqlx::query_as::<_, AuditRecord>(
            "INSERT INTO audit (ts_ms, actor, action, target, outcome, \
             message, before_json, after_json, error, duration_ms, request_id) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?) \
             RETURNING id, ts_ms, actor, action, target, outcome, \
             message, before_json, after_json, error, duration_ms, request_id",
        )
        .bind(record.ts_ms)
        .bind(&record.actor)
        .bind(&record.action)
        .bind(&record.target)
        .bind(&record.outcome)
        .bind(&record.message)
        .bind(&record.before_json)
        .bind(&record.after_json)
        .bind(&record.error)
        .bind(record.duration_ms)
        .bind(&record.request_id)
        .fetch_one(&self.pool)
        .await
        .map_err(StoreError::from)
    }

    /// Lists audit rows oldest-first (`ts_ms`, then the monotonic
    /// `id` tiebreak), optionally filtered to `ts_ms >= since_ms`
    /// (the `GET /api/v1/audit?since=` cursor), one `action`, and
    /// one `outcome`, capped at `limit` rows.
    pub async fn list_audit(
        &self,
        since_ms: Option<i64>,
        action: Option<&str>,
        outcome: Option<&str>,
        limit: i64,
    ) -> Result<Vec<AuditRecord>, StoreError> {
        let records = sqlx::query_as::<_, AuditRecord>(
            "SELECT id, ts_ms, actor, action, target, outcome, \
             message, before_json, after_json, error, duration_ms, request_id \
             FROM audit \
             WHERE (? IS NULL OR ts_ms >= ?) \
             AND (? IS NULL OR action = ?) \
             AND (? IS NULL OR outcome = ?) \
             ORDER BY ts_ms ASC, id ASC LIMIT ?",
        )
        .bind(since_ms)
        .bind(since_ms)
        .bind(action)
        .bind(action)
        .bind(outcome)
        .bind(outcome)
        .bind(limit)
        .fetch_all(&self.pool)
        .await?;
        Ok(records)
    }

    /// Counts audit rows.
    pub async fn count_audit(&self) -> Result<i64, StoreError> {
        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM audit")
            .fetch_one(&self.pool)
            .await?;
        Ok(count)
    }

    /// Boot retention prune (S-12): deletes rows with
    /// `ts_ms < older_than_ms`, then deletes the oldest excess so
    /// at most `max_rows` rows remain (a negative `max_rows` is
    /// treated as `0`). Returns the total number of rows deleted.
    /// Called at `serve` startup with the age/size defaults (see
    /// [`DEFAULT_AUDIT_RETENTION_DAYS`] /
    /// [`DEFAULT_AUDIT_MAX_ROWS`]); the gateway never prunes
    /// mid-flight.
    pub async fn prune_audit(&self, older_than_ms: i64, max_rows: i64) -> Result<i64, StoreError> {
        let by_age = sqlx::query("DELETE FROM audit WHERE ts_ms < ?")
            .bind(older_than_ms)
            .execute(&self.pool)
            .await?;
        let total = self.count_audit().await?;
        let excess = total - max_rows.max(0);
        let mut deleted = i64::try_from(by_age.rows_affected()).unwrap_or(i64::MAX);
        if excess > 0 {
            let by_excess = sqlx::query(
                "DELETE FROM audit WHERE id IN \
                 (SELECT id FROM audit ORDER BY id ASC LIMIT ?)",
            )
            .bind(excess)
            .execute(&self.pool)
            .await?;
            deleted += i64::try_from(by_excess.rows_affected()).unwrap_or(i64::MAX);
        }
        Ok(deleted)
    }

    /// Appends one usage-ledger row (W2-04) and returns the
    /// persisted row via `RETURNING`. The row is metadata only:
    /// callers must never bind prompt/completion text here.
    pub async fn insert_usage_event(
        &self,
        record: &UsageRecord,
    ) -> Result<UsageRecord, StoreError> {
        sqlx::query_as::<_, UsageRecord>(
            "INSERT INTO usage_events (ts_ms, request_id, route_alias, \
             assignment_name, recipe_id, engine, slot_id, endpoint, \
             stream, outcome, http_status, prompt_tokens, \
             completion_tokens, total_tokens, tokens_source, ttft_ms, \
             duration_ms, error_kind) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?) \
             RETURNING id, ts_ms, request_id, route_alias, \
             assignment_name, recipe_id, engine, slot_id, endpoint, \
             stream, outcome, http_status, prompt_tokens, \
             completion_tokens, total_tokens, tokens_source, ttft_ms, \
             duration_ms, error_kind",
        )
        .bind(record.ts_ms)
        .bind(&record.request_id)
        .bind(&record.route_alias)
        .bind(&record.assignment_name)
        .bind(&record.recipe_id)
        .bind(&record.engine)
        .bind(&record.slot_id)
        .bind(&record.endpoint)
        .bind(i64::from(record.stream))
        .bind(&record.outcome)
        .bind(record.http_status)
        .bind(record.prompt_tokens)
        .bind(record.completion_tokens)
        .bind(record.total_tokens)
        .bind(&record.tokens_source)
        .bind(record.ttft_ms)
        .bind(record.duration_ms)
        .bind(&record.error_kind)
        .fetch_one(&self.pool)
        .await
        .map_err(StoreError::from)
    }

    /// Lists usage rows oldest-first (`ts_ms`, then the monotonic
    /// `id` tiebreak), optionally filtered to `ts_ms >= since_ms`
    /// and one route alias, capped at `limit` rows. (Rollup
    /// queries land with the W2-05 usage API.)
    pub async fn list_usage_events(
        &self,
        since_ms: Option<i64>,
        route_alias: Option<&str>,
        limit: i64,
    ) -> Result<Vec<UsageRecord>, StoreError> {
        let records = sqlx::query_as::<_, UsageRecord>(
            "SELECT id, ts_ms, request_id, route_alias, \
             assignment_name, recipe_id, engine, slot_id, endpoint, \
             stream, outcome, http_status, prompt_tokens, \
             completion_tokens, total_tokens, tokens_source, ttft_ms, \
             duration_ms, error_kind \
             FROM usage_events \
             WHERE (? IS NULL OR ts_ms >= ?) \
             AND (? IS NULL OR route_alias = ?) \
             ORDER BY ts_ms ASC, id ASC LIMIT ?",
        )
        .bind(since_ms)
        .bind(since_ms)
        .bind(route_alias)
        .bind(route_alias)
        .bind(limit)
        .fetch_all(&self.pool)
        .await?;
        Ok(records)
    }

    /// Counts usage-ledger rows.
    pub async fn count_usage_events(&self) -> Result<i64, StoreError> {
        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM usage_events")
            .fetch_one(&self.pool)
            .await?;
        Ok(count)
    }

    /// Boot retention prune (W2-04): same contract as
    /// [`Self::prune_audit`] — delete rows with
    /// `ts_ms < older_than_ms`, then the oldest excess so at most
    /// `max_rows` rows remain (negative `max_rows` treated as
    /// `0`). Called at `serve` startup; the gateway never prunes
    /// mid-flight.
    pub async fn prune_usage_events(
        &self,
        older_than_ms: i64,
        max_rows: i64,
    ) -> Result<i64, StoreError> {
        let by_age = sqlx::query("DELETE FROM usage_events WHERE ts_ms < ?")
            .bind(older_than_ms)
            .execute(&self.pool)
            .await?;
        let total = self.count_usage_events().await?;
        let excess = total - max_rows.max(0);
        let mut deleted = i64::try_from(by_age.rows_affected()).unwrap_or(i64::MAX);
        if excess > 0 {
            let by_excess = sqlx::query(
                "DELETE FROM usage_events WHERE id IN \
                 (SELECT id FROM usage_events ORDER BY id ASC LIMIT ?)",
            )
            .bind(excess)
            .execute(&self.pool)
            .await?;
            deleted += i64::try_from(by_excess.rows_affected()).unwrap_or(i64::MAX);
        }
        Ok(deleted)
    }

    /// Aggregate rollup over the filtered ledger window (W2-05):
    /// every aggregate is `None`/zero-honest — `sample_count`
    /// counts **all** rows in the window, token sums cover only
    /// `upstream`-sourced rows (`NULL` counts excluded by SQL
    /// `SUM` semantics), and the per-source split is reported so
    /// callers can never silently mix measured and unknown rows.
    pub async fn usage_rollup(&self, filter: &UsageFilter) -> Result<UsageRollup, StoreError> {
        let row = sqlx::query_as::<_, UsageRollupRow>(
            "SELECT COUNT(*) AS sample_count, \
             COALESCE(SUM(CASE WHEN outcome = 'ok' THEN 1 ELSE 0 END), 0) AS ok_count, \
             COALESCE(SUM(CASE WHEN outcome = 'error' THEN 1 ELSE 0 END), 0) AS error_count, \
             COALESCE(SUM(CASE WHEN outcome = 'cancelled' THEN 1 ELSE 0 END), 0) AS cancelled_count, \
             COALESCE(SUM(prompt_tokens), 0) AS prompt_tokens, \
             COALESCE(SUM(completion_tokens), 0) AS completion_tokens, \
             COALESCE(SUM(total_tokens), 0) AS total_tokens, \
             COALESCE(SUM(CASE WHEN tokens_source = 'upstream' THEN 1 ELSE 0 END), 0) AS upstream_count, \
             COALESCE(SUM(CASE WHEN tokens_source = 'unknown' THEN 1 ELSE 0 END), 0) AS unknown_count, \
             AVG(ttft_ms) AS avg_ttft_ms, \
             AVG(duration_ms) AS avg_duration_ms \
             FROM usage_events \
             WHERE (? IS NULL OR ts_ms >= ?) \
             AND (? IS NULL OR ts_ms < ?) \
             AND (? IS NULL OR route_alias = ?) \
             AND (? IS NULL OR assignment_name = ?) \
             AND (? IS NULL OR engine = ?) \
             AND (? IS NULL OR outcome = ?)",
        )
        .bind(filter.since_ms)
        .bind(filter.since_ms)
        .bind(filter.until_ms)
        .bind(filter.until_ms)
        .bind(&filter.route_alias)
        .bind(&filter.route_alias)
        .bind(&filter.assignment_name)
        .bind(&filter.assignment_name)
        .bind(&filter.engine)
        .bind(&filter.engine)
        .bind(&filter.outcome)
        .bind(&filter.outcome)
        .fetch_one(&self.pool)
        .await?;
        Ok(UsageRollup {
            sample_count: row.sample_count,
            ok_count: row.ok_count,
            error_count: row.error_count,
            cancelled_count: row.cancelled_count,
            prompt_tokens: row.prompt_tokens,
            completion_tokens: row.completion_tokens,
            total_tokens: row.total_tokens,
            upstream_count: row.upstream_count,
            unknown_count: row.unknown_count,
            avg_ttft_ms: row.avg_ttft_ms,
            avg_duration_ms: row.avg_duration_ms,
        })
    }

    /// Time-bucketed rollups (W2-05): one row per non-empty fixed
    /// window (`hour` = `3_600_000` ms, `day` = `86_400_000` ms,
    /// aligned to the Unix epoch), oldest bucket first. Same
    /// honesty rules as [`Self::usage_rollup`]. Empty buckets are
    /// omitted — callers must not read absence as zero traffic.
    pub async fn usage_buckets(
        &self,
        filter: &UsageFilter,
        bucket_ms: i64,
    ) -> Result<Vec<UsageBucket>, StoreError> {
        let rows = sqlx::query_as::<_, UsageBucketRow>(
            "SELECT (ts_ms / ?) * ? AS bucket_start_ms, \
             COUNT(*) AS sample_count, \
             COALESCE(SUM(prompt_tokens), 0) AS prompt_tokens, \
             COALESCE(SUM(completion_tokens), 0) AS completion_tokens, \
             COALESCE(SUM(total_tokens), 0) AS total_tokens, \
             COALESCE(SUM(CASE WHEN tokens_source = 'upstream' THEN 1 ELSE 0 END), 0) AS upstream_count, \
             COALESCE(SUM(CASE WHEN tokens_source = 'unknown' THEN 1 ELSE 0 END), 0) AS unknown_count, \
             AVG(duration_ms) AS avg_duration_ms \
             FROM usage_events \
             WHERE (? IS NULL OR ts_ms >= ?) \
             AND (? IS NULL OR ts_ms < ?) \
             AND (? IS NULL OR route_alias = ?) \
             AND (? IS NULL OR assignment_name = ?) \
             AND (? IS NULL OR engine = ?) \
             AND (? IS NULL OR outcome = ?) \
             GROUP BY bucket_start_ms \
             ORDER BY bucket_start_ms ASC",
        )
        .bind(bucket_ms)
        .bind(bucket_ms)
        .bind(filter.since_ms)
        .bind(filter.since_ms)
        .bind(filter.until_ms)
        .bind(filter.until_ms)
        .bind(&filter.route_alias)
        .bind(&filter.route_alias)
        .bind(&filter.assignment_name)
        .bind(&filter.assignment_name)
        .bind(&filter.engine)
        .bind(&filter.engine)
        .bind(&filter.outcome)
        .bind(&filter.outcome)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows
            .into_iter()
            .map(|row| UsageBucket {
                bucket_start_ms: row.bucket_start_ms,
                sample_count: row.sample_count,
                prompt_tokens: row.prompt_tokens,
                completion_tokens: row.completion_tokens,
                total_tokens: row.total_tokens,
                upstream_count: row.upstream_count,
                unknown_count: row.unknown_count,
                avg_duration_ms: row.avg_duration_ms,
            })
            .collect())
    }
}

/// Whether `url` names an in-memory `SQLite` database, decoding query
/// parameters the same way `sqlx` does (`%6demory` counts as `memory`).
fn is_memory_url(url: &str) -> bool {
    // Mirrors `sqlx-sqlite` parsing: the database component must equal
    // the exact `:memory:` sentinel (a file named `backup:memory:.db`
    // is not memory), or the decoded query must carry `mode=memory`.
    let (database, query) = match url.split_once('?') {
        Some((database, query)) => (database, Some(query)),
        None => (url, None),
    };
    let database = database
        .trim_start_matches("sqlite://")
        .trim_start_matches("sqlite:");
    if database == ":memory:" {
        return true;
    }
    query.is_some_and(|query| {
        url::form_urlencoded::parse(query.as_bytes())
            .any(|(key, value)| key == "mode" && value == "memory")
    })
}

pub const BENCHMARK_OUTCOMES: [&str; 6] = [
    "ok",
    "failed",
    "oom",
    "hang",
    "skipped-contended",
    "unknown",
];

fn validate_benchmark_measurements(record: &BenchmarkRecord) -> Result<(), StoreError> {
    if !BENCHMARK_OUTCOMES.contains(&record.outcome.as_str()) {
        return Err(StoreError::InvalidBenchmarkMeasurement("outcome"));
    }
    for (field, value) in [
        ("ttft_ms", record.ttft_ms),
        ("prefill_tok_s", record.prefill_tok_s),
        ("decode_tok_s", record.decode_tok_s),
    ] {
        if value.is_some_and(f64::is_nan) {
            return Err(StoreError::InvalidBenchmarkMeasurement(field));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_sha256() -> String {
        "0123456789abcdef".repeat(4)
    }

    fn sample_slot() -> SlotRecord {
        SlotRecord {
            id: "slot-1".to_string(),
            recipe_id: "libosmos/muse-glimmer-1.5".to_string(),
            engine: "libosmos".to_string(),
            state: "running".to_string(),
            pinned: true,
            estimated_ram_bytes: 24 * 1024 * 1024 * 1024,
            pid: Some(4242),
            last_used_at_unix_ms: 1_700_000_100_000,
            created_at: 1_700_000_000_000,
            failure_reason: None,
        }
    }

    fn sample_route() -> RouteRecord {
        RouteRecord {
            alias: "strixd/muse-glimmer".to_string(),
            recipe_ids_json: r#"["libosmos/muse-glimmer-1.5"]"#.to_string(),
            assignment_name: Some("strixd/muse-glimmer".to_string()),
            fallback_assignment_names_json: None,
            owns_assignments: false,
            legacy_recipe_ids_json: None,
            created_at: 1_700_000_000_000,
            updated_at: 1_700_000_000_000,
        }
    }

    fn sample_assignment() -> AssignmentRecord {
        AssignmentRecord {
            name: "fast-chat".to_string(),
            recipe_id: "libosmos/muse-glimmer-1.5".to_string(),
            tune_ref: Some("tune.default-1".to_string()),
            execution_mode: Some("container".to_string()),
            pinned: true,
            priority: Some(-3),
            max_inflight: Some(2),
            overrides_json: None,
            created_at: 1_700_000_000_000,
            updated_at: 1_700_000_000_000,
        }
    }

    fn sample_download() -> DownloadRecord {
        DownloadRecord {
            id: "download-1".to_string(),
            recipe_id: Some("libosmos/muse-glimmer-1.5".to_string()),
            source: "hf://example/model".to_string(),
            dest_path: "/models/model.gguf".to_string(),
            total_bytes: Some(10_000),
            downloaded_bytes: 4_096,
            sha256: Some(sample_sha256()),
            state: "downloading".to_string(),
            created_at: 1_700_000_000_000,
            updated_at: 1_700_000_020_000,
        }
    }

    fn sample_api_key() -> ApiKeyRecord {
        ApiKeyRecord {
            id: "key-1".to_string(),
            label: "Laptop".to_string(),
            key_hash: sample_sha256(),
            created_at_unix_ms: Some(1_700_000_000_000),
            disabled: false,
            scopes: "inference".to_string(),
        }
    }

    fn sample_chat() -> ChatRecord {
        ChatRecord {
            id: "chat-1".to_string(),
            title: "Hello".to_string(),
            route_alias: Some("strixd/default".to_string()),
            recipe_id: Some("libosmos/muse-glimmer-1.5".to_string()),
            created_at: 1_700_000_000_000,
            updated_at: 1_700_000_030_000,
        }
    }

    fn sample_message() -> ChatMessageRecord {
        ChatMessageRecord {
            id: "msg-1".to_string(),
            chat_id: "chat-1".to_string(),
            role: "user".to_string(),
            content: "ping".to_string(),
            created_at: 1_700_000_040_000,
        }
    }

    fn sample_prompt() -> PromptRecord {
        PromptRecord {
            id: "prompt-1".to_string(),
            title: "Concise".to_string(),
            body: "Answer briefly.".to_string(),
            system_prompt: Some("You are terse.".to_string()),
            created_at: 1_700_000_000_000,
            updated_at: 1_700_000_050_000,
        }
    }

    fn sample_benchmark() -> BenchmarkRecord {
        BenchmarkRecord {
            id: "bench-1".to_string(),
            recipe_id: Some("libosmos/muse-glimmer-1.5".to_string()),
            route: Some("strixd/default".to_string()),
            engine: "libosmos".to_string(),
            ttft_ms: Some(125.5),
            prefill_tok_s: Some(2048.5),
            decode_tok_s: Some(42.25),
            peak_gtt_bytes: Some(20_000_000_000),
            peak_vram_bytes: Some(1_000_000_000),
            created_at: 1_700_000_000_000,
            notes: Some("first run".to_string()),
            report_json: Some(r#"{"ttft_ms":125.5}"#.to_string()),
            outcome: "ok".to_string(),
            heuristic: false,
            workload_json: None,
            host_json: None,
            engine_digest: None,
            engine_build: None,
            lane: None,
            device: None,
            argv_hash: None,
            cell_key: None,
        }
    }

    #[test]
    fn schema_version_tracks_latest_migration() {
        // Migration 0012 (route failover chain) is the latest
        // embedded migration (0011 added 7-modality usage labels).
        assert_eq!(schema_version(), 12);
    }

    fn sample_tune(id: &str, stamp: &str, edited: bool) -> TuneRecord {
        TuneRecord {
            id: id.to_string(),
            tune_json: format!(
                r#"{{"schema":"strixd.tune.v1","id":"{id}","name":"T","context_length":4096}}"#
            ),
            seed_stamp: stamp.to_string(),
            edited,
            created_at: 1_700_000_000_000,
            updated_at: 1_700_000_000_000,
        }
    }

    #[tokio::test]
    async fn tune_crud_upsert_preserves_created_at() {
        let store = Store::connect_memory().await.expect("memory store");
        let tune = sample_tune("tune.default-1", "stamp-a", false);
        assert_eq!(store.insert_tune(&tune).await.expect("insert tune"), tune);
        assert_eq!(
            store.get_tune("tune.default-1").await.expect("get tune"),
            Some(tune.clone())
        );
        assert_eq!(
            store.list_tunes().await.expect("list tunes"),
            vec![tune.clone()]
        );

        let mut updated = tune.clone();
        updated.tune_json =
            r#"{"schema":"strixd.tune.v1","id":"tune.default-1","name":"T","context_length":8192}"#
                .to_string();
        updated.seed_stamp = "stamp-b".to_string();
        updated.edited = true;
        updated.updated_at = 1_700_000_100_000;
        let upserted = store.upsert_tune(&updated).await.expect("upsert tune");
        assert_eq!(upserted.created_at, tune.created_at);
        assert_eq!(upserted.seed_stamp, "stamp-b");
        assert!(upserted.edited);
        assert_eq!(upserted.updated_at, 1_700_000_100_000);

        assert!(
            store
                .delete_tune("tune.default-1")
                .await
                .expect("delete tune")
        );
        assert_eq!(
            store.get_tune("tune.default-1").await.expect("get deleted"),
            None
        );
        assert!(
            !store
                .delete_tune("tune.default-1")
                .await
                .expect("delete missing tune")
        );
    }

    #[test]
    fn new_record_ids_are_unique_nonempty() {
        let first = new_record_id();
        let second = new_record_id();
        assert_ne!(first, "");
        assert_ne!(first, second);
    }

    #[tokio::test]
    async fn migration_creates_all_tables() {
        let store = Store::connect_memory().await.expect("memory store");
        let names: Vec<String> =
            sqlx::query_scalar("SELECT name FROM sqlite_master WHERE type = 'table'")
                .fetch_all(store.pool())
                .await
                .expect("list tables");
        for table in [
            "slots",
            "routes",
            "downloads",
            "api_keys",
            "chats",
            "chat_messages",
            "prompts",
            "benchmarks",
            "audit",
            "assignments",
            "tunes",
        ] {
            assert!(names.iter().any(|name| name == table), "missing {table}");
        }
        let journal_mode: String = sqlx::query_scalar("PRAGMA journal_mode")
            .fetch_one(store.pool())
            .await
            .expect("journal mode");
        assert_eq!(journal_mode, "memory");
        store.run_migrations().await.expect("migrations idempotent");
    }

    #[tokio::test]
    async fn slot_crud_round_trip() {
        let store = Store::connect_memory().await.expect("memory store");
        let slot = sample_slot();
        assert_eq!(store.insert_slot(&slot).await.expect("insert slot"), slot);
        assert_eq!(
            store.get_slot("slot-1").await.expect("get slot"),
            Some(slot.clone())
        );
        assert_eq!(
            store.list_slots().await.expect("list slots"),
            vec![slot.clone()]
        );

        let mut updated = slot.clone();
        updated.state = "idle".to_string();
        updated.pinned = false;
        updated.pid = None;
        assert!(store.update_slot(&updated).await.expect("update slot"));
        assert_eq!(
            store.get_slot("slot-1").await.expect("get updated slot"),
            Some(updated)
        );

        assert!(store.delete_slot("slot-1").await.expect("delete slot"));
        assert_eq!(store.get_slot("slot-1").await.expect("get deleted"), None);
        assert!(
            !store
                .delete_slot("slot-1")
                .await
                .expect("delete missing slot")
        );
    }

    #[tokio::test]
    async fn download_crud_round_trip() {
        let store = Store::connect_memory().await.expect("memory store");
        let download = sample_download();
        store
            .insert_download(&download)
            .await
            .expect("insert download");
        assert_eq!(
            store
                .get_download("download-1")
                .await
                .expect("get download"),
            Some(download.clone())
        );
        assert_eq!(
            store.list_downloads().await.expect("list downloads"),
            vec![download.clone()]
        );

        let mut updated = download.clone();
        updated.downloaded_bytes = 10_000;
        updated.state = "complete".to_string();
        updated.updated_at = 1_700_000_060_000;
        assert!(
            store
                .update_download(&updated)
                .await
                .expect("update download")
        );
        assert_eq!(
            store
                .get_download("download-1")
                .await
                .expect("get updated download"),
            Some(updated)
        );
        assert!(
            store
                .delete_download("download-1")
                .await
                .expect("delete download")
        );
        assert_eq!(store.list_downloads().await.expect("list empty"), vec![]);
    }

    #[tokio::test]
    async fn api_key_crud_stores_hash_only() {
        let store = Store::connect_memory().await.expect("memory store");
        let api_key = sample_api_key();
        store
            .insert_api_key(&api_key)
            .await
            .expect("insert api key");
        let fetched = store
            .get_api_key("key-1")
            .await
            .expect("get api key")
            .expect("api key present");
        assert_eq!(fetched, api_key);
        assert_eq!(fetched.key_hash, sample_sha256());
        assert_ne!(fetched.key_hash, "plaintext-secret");
        assert_eq!(
            store
                .get_api_key_by_hash(&sample_sha256())
                .await
                .expect("get api key by hash"),
            Some(api_key.clone())
        );
        assert_eq!(
            store.list_api_keys().await.expect("list api keys"),
            vec![api_key.clone()]
        );

        let mut updated = api_key;
        updated.disabled = true;
        updated.label = "Laptop (retired)".to_string();
        assert!(
            store
                .update_api_key(&updated)
                .await
                .expect("update api key")
        );
        assert_eq!(
            store.get_api_key("key-1").await.expect("get updated key"),
            Some(updated)
        );
        assert!(store.delete_api_key("key-1").await.expect("delete api key"));
        assert_eq!(store.get_api_key("key-1").await.expect("get deleted"), None);
    }

    #[tokio::test]
    async fn chat_messages_crud_fk_rejection_and_cascade() {
        let store = Store::connect_memory().await.expect("memory store");
        let chat = sample_chat();
        store.insert_chat(&chat).await.expect("insert chat");
        assert_eq!(
            store.get_chat("chat-1").await.expect("get chat"),
            Some(chat.clone())
        );
        assert_eq!(
            store.list_chats().await.expect("list chats"),
            vec![chat.clone()]
        );

        let mut updated_chat = chat.clone();
        updated_chat.title = "Hello again".to_string();
        updated_chat.updated_at = 1_700_000_070_000;
        assert!(store.update_chat(&updated_chat).await.expect("update chat"));

        let message = sample_message();
        store
            .insert_chat_message(&message)
            .await
            .expect("insert message");
        assert_eq!(
            store.get_chat_message("msg-1").await.expect("get message"),
            Some(message.clone())
        );
        assert_eq!(
            store
                .list_chat_messages("chat-1")
                .await
                .expect("list messages"),
            vec![message.clone()]
        );

        let mut updated_message = message;
        updated_message.content = "edited".to_string();
        assert!(
            store
                .update_chat_message(&updated_message)
                .await
                .expect("update message")
        );
        assert_eq!(
            store
                .get_chat_message("msg-1")
                .await
                .expect("get updated message"),
            Some(updated_message)
        );

        let mut orphan = sample_message();
        orphan.id = "msg-orphan".to_string();
        orphan.chat_id = "no-such-chat".to_string();
        assert!(
            store.insert_chat_message(&orphan).await.is_err(),
            "message with unknown chat_id must be rejected"
        );

        assert!(store.delete_chat("chat-1").await.expect("delete chat"));
        assert!(
            store
                .list_chat_messages("chat-1")
                .await
                .expect("list cascaded messages")
                .is_empty(),
            "deleting a chat must cascade to its messages"
        );
        assert_eq!(
            store.get_chat_message("msg-1").await.expect("get cascaded"),
            None
        );
    }

    #[tokio::test]
    async fn merge_chat_fields_concurrent_edits_both_survive() {
        let store = Store::connect_memory().await.expect("memory store");
        let chat = sample_chat();
        store.insert_chat(&chat).await.expect("insert chat");
        let (title_ok, route_ok) = tokio::join!(
            store.merge_chat_fields(
                "chat-1",
                Some("Renamed concurrently"),
                None,
                None,
                1_700_000_100_000,
            ),
            store.merge_chat_fields(
                "chat-1",
                None,
                Some("route/concurrent"),
                None,
                1_700_000_101_000,
            ),
        );
        assert!(title_ok.expect("merge title"));
        assert!(route_ok.expect("merge route"));
        let merged = store
            .get_chat("chat-1")
            .await
            .expect("get merged")
            .expect("chat present");
        assert_eq!(merged.title, "Renamed concurrently");
        assert_eq!(merged.route_alias.as_deref(), Some("route/concurrent"));
        assert_eq!(merged.created_at, chat.created_at);
    }

    #[tokio::test]
    async fn prompt_crud_round_trip() {
        let store = Store::connect_memory().await.expect("memory store");
        let prompt = sample_prompt();
        store.insert_prompt(&prompt).await.expect("insert prompt");
        assert_eq!(
            store.get_prompt("prompt-1").await.expect("get prompt"),
            Some(prompt.clone())
        );
        assert_eq!(
            store.list_prompts().await.expect("list prompts"),
            vec![prompt.clone()]
        );

        let mut updated = prompt;
        updated.body = "Answer in detail.".to_string();
        updated.updated_at = 1_700_000_080_000;
        assert!(store.update_prompt(&updated).await.expect("update prompt"));
        assert_eq!(
            store
                .get_prompt("prompt-1")
                .await
                .expect("get updated prompt"),
            Some(updated)
        );
        assert!(
            store
                .delete_prompt("prompt-1")
                .await
                .expect("delete prompt")
        );
        assert_eq!(store.list_prompts().await.expect("list empty"), vec![]);
    }

    #[tokio::test]
    async fn benchmark_crud_round_trip() {
        let store = Store::connect_memory().await.expect("memory store");
        let benchmark = sample_benchmark();
        store
            .insert_benchmark(&benchmark)
            .await
            .expect("insert benchmark");
        assert_eq!(
            store.get_benchmark("bench-1").await.expect("get benchmark"),
            Some(benchmark.clone())
        );
        assert_eq!(
            store.list_benchmarks().await.expect("list benchmarks"),
            vec![benchmark.clone()]
        );

        let mut updated = benchmark;
        updated.notes = Some("second run".to_string());
        updated.decode_tok_s = Some(43.5);
        // S-37 provenance fields round-trip verbatim.
        updated.outcome = "skipped-contended".to_string();
        updated.heuristic = true;
        updated.workload_json = Some(r#"{"kind":"chat-stream","reps":3}"#.to_string());
        updated.cell_key = Some("cell-abc".to_string());
        assert!(
            store
                .update_benchmark(&updated)
                .await
                .expect("update benchmark")
        );
        assert_eq!(
            store
                .get_benchmark("bench-1")
                .await
                .expect("get updated benchmark"),
            Some(updated)
        );
        assert!(
            store
                .delete_benchmark("bench-1")
                .await
                .expect("delete benchmark")
        );
        assert_eq!(
            store.get_benchmark("bench-1").await.expect("get deleted"),
            None
        );
    }

    #[tokio::test]
    async fn benchmark_outcome_allowlist_enforced() {
        // S-37: only classified outcomes persist; anything else
        // is rejected before reaching the store.
        let store = Store::connect_memory().await.expect("memory store");
        let mut bad = sample_benchmark();
        bad.id = "bench-bad".to_string();
        bad.outcome = "passed-ish".to_string();
        assert!(
            store.insert_benchmark(&bad).await.is_err(),
            "unclassified outcome must be refused"
        );
        for ok in BENCHMARK_OUTCOMES {
            let mut good = sample_benchmark();
            good.id = format!("bench-{ok}");
            good.outcome = ok.to_string();
            store
                .insert_benchmark(&good)
                .await
                .unwrap_or_else(|e| panic!("outcome {ok} must persist: {e}"));
        }
    }

    #[tokio::test]
    async fn file_database_uses_wal_and_foreign_keys() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |duration| duration.as_nanos());
        let dir =
            std::env::temp_dir().join(format!("strixd-store-test-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let path = dir.join("strixd.db");
        let store = Store::connect(&path).await.expect("file store");

        let journal_mode: String = sqlx::query_scalar("PRAGMA journal_mode")
            .fetch_one(store.pool())
            .await
            .expect("journal mode");
        assert_eq!(journal_mode, "wal");
        let foreign_keys: i64 = sqlx::query_scalar("PRAGMA foreign_keys")
            .fetch_one(store.pool())
            .await
            .expect("foreign keys pragma");
        assert_eq!(foreign_keys, 1);

        store
            .insert_slot(&sample_slot())
            .await
            .expect("insert slot");
        assert_eq!(store.list_slots().await.expect("list slots").len(), 1);

        store.pool().close().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn file_database_modes_are_private_under_umask_000() {
        use std::os::unix::fs::PermissionsExt;
        if std::env::var_os("P2_UMASK_CHILD").is_none() {
            let exe = std::env::current_exe().expect("current test exe");
            let status = std::process::Command::new("sh")
                .arg("-c")
                .arg("umask 000; exec \"$0\" --exact \"$1\" --nocapture")
                .arg(&exe)
                .arg("tests::file_database_modes_are_private_under_umask_000")
                .env("P2_UMASK_CHILD", "1")
                .status()
                .expect("spawn umask child");
            assert!(status.success(), "child under umask 000 failed: {status}");
            return;
        }
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |duration| duration.as_nanos());
        let dir = std::env::temp_dir().join(format!(
            "strixd-store-umask-000-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let path = dir.join("strixd.db");
        let mode_of = |path: &Path| {
            std::fs::metadata(path)
                .expect("stat store file")
                .permissions()
                .mode()
                & 0o7777
        };
        let wal = {
            let mut p = path.as_os_str().to_os_string();
            p.push("-wal");
            PathBuf::from(p)
        };
        let shm = {
            let mut p = path.as_os_str().to_os_string();
            p.push("-shm");
            PathBuf::from(p)
        };
        {
            let store = Store::connect(&path).await.expect("file store");
            store
                .insert_slot(&sample_slot())
                .await
                .expect("force WAL write");
            for file in [&path, &wal, &shm] {
                assert_eq!(mode_of(file), 0o600, "{} must be 0600", file.display());
            }
            store.pool().close().await;
        }
        // Reconnect: SQLite may have removed sidecars on close; the
        // next connect must recreate them 0600 again.
        let store = Store::connect(&path).await.expect("reconnected file store");
        for file in [&path, &wal, &shm] {
            assert_eq!(mode_of(file), 0o600, "reconnect {}", file.display());
        }
        store.pool().close().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn memory_url_detection_matches_sqlx_parsing() {
        assert!(is_memory_url("sqlite::memory:"));
        assert!(is_memory_url("sqlite://:memory:"));
        assert!(is_memory_url(
            "sqlite:review-private?mode=memory&cache=private"
        ));
        assert!(is_memory_url(
            "sqlite:review-private?mode=%6demory&cache=private"
        ));
        // A file whose name merely contains the sentinel is a file.
        assert!(!is_memory_url("sqlite:backup:memory:.db"));
        assert!(!is_memory_url("sqlite:data.db"));
        assert!(!is_memory_url("sqlite://data.db?mode=ro"));
        assert!(!is_memory_url("sqlite:///data.db"));
        // sqlx trims sqlite:// then sqlite: (parse.rs FromStr), so the
        // double-scheme form is memory; ///:memory: is a file path.
        assert!(is_memory_url("sqlite://sqlite::memory:?cache=private"));
        assert!(!is_memory_url("sqlite:///:memory:"));
    }

    fn assert_memory_pool(store: &Store) {
        let options = store.pool().options();
        assert_eq!(options.get_max_connections(), 1);
        assert!(options.get_idle_timeout().is_none(), "idle expiry off");
        assert!(options.get_max_lifetime().is_none(), "lifetime expiry off");
        assert!(!options.get_test_before_acquire(), "no acquire ping");
    }

    #[tokio::test]
    async fn memory_store_connection_never_expires() {
        let store = Store::connect_memory().await.expect("memory store");
        assert!(store.is_memory(), "memory pool must not expire");
        assert_memory_pool(&store);
        store
            .insert_slot(&sample_slot())
            .await
            .expect("insert slot");
        // Records survive pool maintenance boundaries because the sole
        // connection has no idle/lifetime expiry.
        assert_eq!(
            store.get_slot("slot-1").await.expect("get slot"),
            Some(sample_slot())
        );
    }

    #[tokio::test]
    async fn connect_url_detects_memory_after_decoding() {
        for url in [
            "sqlite::memory:",
            "sqlite:review-private?mode=memory&cache=private",
            "sqlite:review-private?mode=%6demory&cache=private",
        ] {
            let store = Store::connect_url(url).await.expect("connect url");
            assert!(store.is_memory(), "expected memory pool for {url}");
            assert_memory_pool(&store);
            store
                .insert_slot(&sample_slot())
                .await
                .expect("insert slot");
            assert_eq!(
                store.get_slot("slot-1").await.expect("get slot"),
                Some(sample_slot())
            );
        }
        let file_store = Store::connect_url("sqlite::memory:?cache=private")
            .await
            .expect("connect memory url");
        assert!(file_store.is_memory());
    }

    #[tokio::test]
    async fn benchmark_rejects_nan_measurements() {
        let store = Store::connect_memory().await.expect("memory store");
        for field in ["ttft_ms", "prefill_tok_s", "decode_tok_s"] {
            let mut record = sample_benchmark();
            match field {
                "ttft_ms" => record.ttft_ms = Some(f64::NAN),
                "prefill_tok_s" => record.prefill_tok_s = Some(f64::NAN),
                _ => record.decode_tok_s = Some(f64::NAN),
            }
            let err = store
                .insert_benchmark(&record)
                .await
                .expect_err("NaN must be rejected");
            assert!(
                err.to_string().contains(field),
                "error must name {field}: {err}"
            );
            assert!(
                store
                    .update_benchmark(&record)
                    .await
                    .expect_err("NaN update must be rejected")
                    .to_string()
                    .contains(field)
            );
        }
        assert!(
            store.list_benchmarks().await.expect("list").is_empty(),
            "no NaN row may be persisted"
        );
    }

    #[tokio::test]
    async fn route_crud_round_trip_and_upsert_preserves_created_at() {
        let store = Store::connect_memory().await.expect("memory store");
        let route = sample_route();
        assert_eq!(
            store.insert_route(&route).await.expect("insert route"),
            route
        );
        assert_eq!(
            store
                .get_route("strixd/muse-glimmer")
                .await
                .expect("get route"),
            Some(route.clone())
        );
        assert_eq!(
            store.list_routes().await.expect("list routes"),
            vec![route.clone()]
        );
        assert!(
            store.insert_route(&route).await.is_err(),
            "duplicate alias insert must fail"
        );

        let mut updated = route.clone();
        updated.recipe_ids_json =
            r#"["libosmos/muse-glimmer-1.5","gufo/default-chat"]"#.to_string();
        updated.updated_at = 1_700_000_050_000;
        assert!(store.update_route(&updated).await.expect("update route"));
        assert_eq!(
            store
                .get_route("strixd/muse-glimmer")
                .await
                .expect("get updated"),
            Some(updated.clone())
        );

        // Upsert on an existing alias replaces ids/updated_at but
        // preserves the original created_at in the stored row.
        let mut upserted = sample_route();
        upserted.recipe_ids_json = r#"["gufo/default-chat"]"#.to_string();
        upserted.created_at = 1_700_000_999_000;
        upserted.updated_at = 1_700_000_060_000;
        // Regression (CodeRabbit #93 finding 8): returned row is
        // the persisted row (original created_at), not the input.
        let returned = store.upsert_route(&upserted).await.expect("upsert route");
        assert_eq!(returned.created_at, route.created_at);
        assert_eq!(returned.updated_at, 1_700_000_060_000);
        let stored = store
            .get_route("strixd/muse-glimmer")
            .await
            .expect("get upserted")
            .expect("route present");
        assert_eq!(stored.recipe_ids_json, r#"["gufo/default-chat"]"#);
        assert_eq!(stored.updated_at, 1_700_000_060_000);
        assert_eq!(stored.created_at, route.created_at);

        assert!(
            store
                .delete_route("strixd/muse-glimmer")
                .await
                .expect("delete route")
        );
        assert_eq!(
            store.get_route("strixd/muse-glimmer").await.expect("gone"),
            None
        );
        assert!(
            !store
                .delete_route("strixd/muse-glimmer")
                .await
                .expect("delete missing route")
        );
    }

    #[tokio::test]
    async fn route_chain_columns_update_and_owned_delete_round_trip() {
        let store = Store::connect_memory().await.expect("memory store");
        let mut route = sample_route();
        route.fallback_assignment_names_json = Some(r#"["strixd/muse-glimmer#2"]"#.to_string());
        route.owns_assignments = true;
        let inserted = store.insert_route(&route).await.expect("insert route");
        assert_eq!(
            inserted.fallback_assignment_names_json.as_deref(),
            Some(r#"["strixd/muse-glimmer#2"]"#)
        );
        assert!(inserted.owns_assignments);

        let mut fallback = sample_assignment();
        fallback.name = "strixd/muse-glimmer#2".to_string();
        fallback.recipe_id = "recipes/fallback".to_string();
        route.fallback_assignment_names_json =
            Some(r#"["strixd/muse-glimmer#2","strixd/muse-glimmer#3"]"#.to_string());
        route.updated_at = 1_700_000_050_000;
        let returned = store
            .apply_route_update(&route, std::slice::from_ref(&fallback), &[])
            .await
            .expect("apply route update");
        assert_eq!(returned.created_at, inserted.created_at);
        assert_eq!(returned.updated_at, route.updated_at);
        assert_eq!(
            store
                .get_assignment("strixd/muse-glimmer#2")
                .await
                .expect("get fallback"),
            Some(fallback.clone())
        );

        // Missing route delete rolls back without deleting assignments.
        assert!(
            !store
                .delete_route_and_assignments("missing", &[fallback.name.clone()])
                .await
                .expect("delete missing route")
        );
        assert!(
            store
                .get_assignment("strixd/muse-glimmer#2")
                .await
                .expect("get fallback")
                .is_some()
        );
        assert!(
            store
                .delete_route_and_assignments("strixd/muse-glimmer", &[fallback.name])
                .await
                .expect("delete route with owned assignment")
        );
        assert_eq!(
            store.get_route("strixd/muse-glimmer").await.expect("get"),
            None
        );
        assert_eq!(
            store
                .get_assignment("strixd/muse-glimmer#2")
                .await
                .expect("get deleted fallback"),
            None
        );
    }

    #[tokio::test]
    async fn assignment_crud_round_trip_upsert_preserves_created_at_and_route_columns() {
        let store = Store::connect_memory().await.expect("memory store");
        let assignment = sample_assignment();
        assert_eq!(
            store
                .insert_assignment(&assignment)
                .await
                .expect("insert assignment"),
            assignment
        );
        assert_eq!(
            store
                .get_assignment("fast-chat")
                .await
                .expect("get assignment"),
            Some(assignment.clone())
        );
        assert_eq!(
            store.list_assignments().await.expect("list assignments"),
            vec![assignment.clone()]
        );
        assert!(
            store.insert_assignment(&assignment).await.is_err(),
            "duplicate name insert must fail"
        );
        // Invalid execution_mode text violates the CHECK constraint.
        let mut bad = assignment.clone();
        bad.name = "bad-mode".to_string();
        bad.execution_mode = Some("sideways".to_string());
        assert!(store.insert_assignment(&bad).await.is_err());

        let mut swapped = assignment.clone();
        swapped.recipe_id = "gufo/default-chat".to_string();
        swapped.tune_ref = None;
        swapped.execution_mode = None;
        swapped.pinned = false;
        swapped.priority = None;
        swapped.created_at = 1_700_000_999_000;
        swapped.updated_at = 1_700_000_050_000;
        let returned = store
            .upsert_assignment(&swapped)
            .await
            .expect("upsert assignment");
        assert_eq!(returned.created_at, assignment.created_at);
        assert_eq!(returned.recipe_id, "gufo/default-chat");
        assert_eq!(returned.updated_at, 1_700_000_050_000);
        assert_eq!(
            store
                .get_assignment("fast-chat")
                .await
                .expect("get swapped")
                .expect("present")
                .created_at,
            assignment.created_at
        );

        // Route rows carry assignment_name + legacy tail (S-25),
        // and many routes may name one assignment.
        let mut route = sample_route();
        route.assignment_name = Some("fast-chat".to_string());
        route.legacy_recipe_ids_json = Some(r#"["tail/recipe"]"#.to_string());
        store.insert_route(&route).await.expect("insert route");
        let stored_route = store
            .get_route("strixd/muse-glimmer")
            .await
            .expect("get route")
            .expect("present");
        assert_eq!(stored_route.assignment_name.as_deref(), Some("fast-chat"));
        assert_eq!(
            stored_route.legacy_recipe_ids_json.as_deref(),
            Some(r#"["tail/recipe"]"#)
        );

        // Pin-intent write-back (S-25 fix): updates pinned +
        // updated_at only; missing name matches nothing.
        assert!(
            store
                .update_assignment_pinned("fast-chat", false, 1_700_000_070_000)
                .await
                .expect("update assignment pinned")
        );
        let after_pin = store
            .get_assignment("fast-chat")
            .await
            .expect("get after pin update")
            .expect("present");
        assert!(!after_pin.pinned);
        assert_eq!(after_pin.updated_at, 1_700_000_070_000);
        assert_eq!(after_pin.recipe_id, "gufo/default-chat");
        assert!(
            !store
                .update_assignment_pinned("missing", true, 1_700_000_070_000)
                .await
                .expect("update missing assignment pinned")
        );

        assert!(
            store
                .delete_assignment("fast-chat")
                .await
                .expect("delete assignment")
        );
        assert_eq!(store.get_assignment("fast-chat").await.expect("gone"), None);
        assert!(
            !store
                .delete_assignment("fast-chat")
                .await
                .expect("delete missing assignment")
        );
    }

    #[tokio::test]
    async fn update_assignment_tune_ref_preserves_overrides_and_created_at() {
        let store = Store::connect_memory().await.expect("memory store");
        let mut record = sample_assignment();
        record.overrides_json = Some(r#"{"context_length":4096}"#.to_string());
        record.tune_ref = None;
        let seeded = store
            .insert_assignment(&record)
            .await
            .expect("seed assignment");
        assert!(
            store
                .update_assignment_tune_ref("fast-chat", "recipes-test", 1_700_000_080_000)
                .await
                .expect("update assignment tune_ref")
        );
        let updated = store
            .get_assignment("fast-chat")
            .await
            .expect("get assignment")
            .expect("present");
        assert_eq!(updated.tune_ref.as_deref(), Some("recipes-test"));
        assert_eq!(
            updated.overrides_json.as_deref(),
            Some(r#"{"context_length":4096}"#),
            "tune_ref migration must not rewrite overrides_json"
        );
        assert_eq!(updated.updated_at, 1_700_000_080_000);
        assert_eq!(updated.created_at, seeded.created_at);
        assert!(
            !store
                .update_assignment_tune_ref("missing", "tune", 1)
                .await
                .expect("update missing assignment tune_ref")
        );
    }

    #[tokio::test]
    async fn upsert_slot_updates_in_place_without_duplicate_key_failure() {
        let store = Store::connect_memory().await.expect("memory store");
        let slot = sample_slot();
        store.insert_slot(&slot).await.expect("insert slot");
        let mut reloaded = slot.clone();
        reloaded.state = "running".to_string();
        reloaded.last_used_at_unix_ms = 1_700_000_200_000;
        reloaded.created_at = 1_700_000_900_000;
        // Regression (CodeRabbit #93 finding 8): the RETURNED row
        // must be the persisted row — created_at preserved, not
        // the input's 1_700_000_900_000.
        let returned = store.upsert_slot(&reloaded).await.expect("upsert slot");
        assert_eq!(returned.created_at, slot.created_at);
        assert_eq!(returned.created_at, 1_700_000_000_000);
        assert_eq!(returned.last_used_at_unix_ms, 1_700_000_200_000);
        assert_eq!(store.list_slots().await.expect("list slots").len(), 1);
        let stored = store
            .get_slot("slot-1")
            .await
            .expect("get slot")
            .expect("present");
        assert_eq!(stored.last_used_at_unix_ms, 1_700_000_200_000);
        assert_eq!(
            stored.created_at, slot.created_at,
            "upsert preserves original created_at"
        );
    }

    #[tokio::test]
    async fn boot_reconcile_running_to_failed_preserves_pin_and_clears_pid() {
        let store = Store::connect_memory().await.expect("memory store");
        // A pinned Running row from a previous daemon process.
        let running = sample_slot();
        assert!(running.pinned && running.pid.is_some());
        store.insert_slot(&running).await.expect("insert running");
        // Terminal rows must be untouched by reconciliation.
        let mut stopped = sample_slot();
        stopped.id = "slot-stopped".to_string();
        stopped.state = "stopped".to_string();
        stopped.pinned = false;
        stopped.pid = None;
        store.insert_slot(&stopped).await.expect("insert stopped");
        let mut starting = sample_slot();
        starting.id = "slot-starting".to_string();
        starting.state = "starting".to_string();
        store.insert_slot(&starting).await.expect("insert starting");
        // S-04: a persisted `warming` row is equally stale.
        let mut warming = sample_slot();
        warming.id = "slot-warming".to_string();
        warming.state = "warming".to_string();
        store.insert_slot(&warming).await.expect("insert warming");

        let reconciled = store.reconcile_stale_slots().await.expect("reconcile");
        let ids: Vec<&str> = reconciled.iter().map(|row| row.id.as_str()).collect();
        assert_eq!(ids, vec!["slot-1", "slot-starting", "slot-warming"]);

        let row = store
            .get_slot("slot-1")
            .await
            .expect("get reconciled")
            .expect("row present");
        assert_eq!(row.state, "failed");
        assert_eq!(row.failure_reason.as_deref(), Some(DAEMON_RESTART_FAILURE));
        assert_eq!(row.failure_reason.as_deref(), Some("daemon_restart"));
        assert!(row.pinned, "pin must be preserved across reconcile");
        assert_eq!(
            row.pid, None,
            "stale pid must be cleared (no phantom process)"
        );
        assert_eq!(row.last_used_at_unix_ms, running.last_used_at_unix_ms);

        let untouched = store
            .get_slot("slot-stopped")
            .await
            .expect("get stopped")
            .expect("stopped present");
        assert_eq!(untouched, stopped);

        // Idempotent: a second reconcile finds nothing stale.
        assert_eq!(
            store
                .reconcile_stale_slots()
                .await
                .expect("second reconcile"),
            Vec::<SlotRecord>::new()
        );
    }

    #[tokio::test]
    async fn routes_and_slots_survive_file_reconnect_restart() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |duration| duration.as_nanos());
        let dir = std::env::temp_dir().join(format!(
            "strixd-store-restart-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let path = dir.join("strixd.db");
        {
            let store = Store::connect(&path).await.expect("first boot store");
            store
                .insert_route(&sample_route())
                .await
                .expect("insert route");
            store
                .insert_slot(&sample_slot())
                .await
                .expect("insert running slot");
            store.pool().close().await;
        }
        // Simulated daemon restart: a fresh pool on the same file.
        let store = Store::connect(&path).await.expect("restarted store");
        assert_eq!(
            store.list_routes().await.expect("routes after restart"),
            vec![sample_route()],
            "route created before restart must survive"
        );
        let reconciled = store.reconcile_stale_slots().await.expect("reconcile");
        assert_eq!(reconciled.len(), 1);
        assert!(reconciled[0].pinned);
        assert_eq!(reconciled[0].state, "failed");
        store.pool().close().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn sample_audit(ts_ms: i64, action: &str, outcome: &str) -> AuditRecord {
        AuditRecord {
            id: 0,
            ts_ms,
            actor: "loopback".to_string(),
            action: action.to_string(),
            target: "slot-1".to_string(),
            outcome: outcome.to_string(),
            message: None,
            before_json: Some(r#"{"pinned":false}"#.to_string()),
            after_json: Some(r#"{"pinned":true}"#.to_string()),
            error: None,
            duration_ms: 7,
            request_id: Some("req-audit-1".to_string()),
        }
    }

    #[tokio::test]
    async fn audit_insert_returning_filters_and_count() {
        let store = Store::connect_memory().await.expect("memory store");
        let pin_ok = store
            .insert_audit(&sample_audit(1_700_000_001_000, "slot.pin", "ok"))
            .await
            .expect("insert pin ok");
        // RETURNING yields the AUTOINCREMENT id (input id 0 ignored).
        assert!(pin_ok.id > 0);
        let mut expected = sample_audit(1_700_000_001_000, "slot.pin", "ok");
        expected.id = pin_ok.id;
        assert_eq!(pin_ok, expected);

        let unload_error = store
            .insert_audit(&sample_audit(1_700_000_002_000, "slot.unload", "error"))
            .await
            .expect("insert unload error");
        let pin_ok_late = store
            .insert_audit(&sample_audit(1_700_000_003_000, "slot.pin", "ok"))
            .await
            .expect("insert late pin");
        assert!(unload_error.id > pin_ok.id);
        assert!(pin_ok_late.id > unload_error.id);
        assert_eq!(store.count_audit().await.expect("count"), 3);

        // Unfiltered: ts ascending (id tiebreak), all three rows.
        assert_eq!(
            store
                .list_audit(None, None, None, 10)
                .await
                .expect("list all"),
            vec![pin_ok.clone(), unload_error.clone(), pin_ok_late.clone()]
        );
        // since cursor: ts_ms >= since, inclusive.
        assert_eq!(
            store
                .list_audit(Some(1_700_000_002_000), None, None, 10)
                .await
                .expect("list since"),
            vec![unload_error.clone(), pin_ok_late.clone()]
        );
        assert_eq!(
            store
                .list_audit(None, Some("slot.pin"), None, 10)
                .await
                .expect("list by action"),
            vec![pin_ok.clone(), pin_ok_late.clone()]
        );
        assert_eq!(
            store
                .list_audit(None, None, Some("error"), 10)
                .await
                .expect("list by outcome"),
            vec![unload_error]
        );
        // LIMIT caps the oldest-first scan.
        assert_eq!(
            store
                .list_audit(None, None, None, 1)
                .await
                .expect("list limit"),
            vec![pin_ok]
        );
    }

    fn sample_usage(ts_ms: i64, route: &str) -> UsageRecord {
        UsageRecord {
            id: 0,
            ts_ms,
            request_id: Some("req-usage-1".to_string()),
            route_alias: Some(route.to_string()),
            assignment_name: Some(route.to_string()),
            recipe_id: Some("recipes/test".to_string()),
            engine: "llama-cpp".to_string(),
            slot_id: Some("slot-1".to_string()),
            endpoint: "chat-completions".to_string(),
            stream: false,
            outcome: "ok".to_string(),
            http_status: Some(200),
            prompt_tokens: Some(11),
            completion_tokens: Some(3),
            total_tokens: Some(14),
            tokens_source: "upstream".to_string(),
            ttft_ms: Some(12.5),
            duration_ms: Some(40.0),
            error_kind: None,
        }
    }

    #[tokio::test]
    async fn usage_insert_returning_filters_and_count() {
        let store = Store::connect_memory().await.expect("memory store");
        let first = store
            .insert_usage_event(&sample_usage(1_700_000_001_000, "alpha"))
            .await
            .expect("insert usage");
        assert!(first.id > 0, "RETURNING yields AUTOINCREMENT id");
        let mut expected = sample_usage(1_700_000_001_000, "alpha");
        expected.id = first.id;
        assert_eq!(first, expected);

        let second = store
            .insert_usage_event(&sample_usage(1_700_000_002_000, "beta"))
            .await
            .expect("insert usage second");
        assert!(second.id > first.id);
        assert_eq!(store.count_usage_events().await.expect("count"), 2);
        assert_eq!(
            store
                .list_usage_events(None, None, 10)
                .await
                .expect("list all"),
            vec![first.clone(), second.clone()]
        );
        assert_eq!(
            store
                .list_usage_events(Some(1_700_000_002_000), None, 10)
                .await
                .expect("list since"),
            vec![second]
        );
        assert_eq!(
            store
                .list_usage_events(None, Some("alpha"), 10)
                .await
                .expect("list by route"),
            vec![first]
        );
    }

    #[tokio::test]
    async fn migration_0011_preserves_usage_events_sequence_high_water_mark() {
        let dir = s42_temp_dir("usage-sequence");
        let path = dir.join("strixd.db");
        make_v3_database(&path).await;
        {
            let options = SqliteConnectOptions::new()
                .filename(&path)
                .journal_mode(SqliteJournalMode::Wal)
                .foreign_keys(true);
            let pool = SqlitePoolOptions::new()
                .max_connections(1)
                .connect_with(options)
                .await
                .expect("v10 fixture pool");
            for ts in [1_700_000_001_000_i64, 1_700_000_002_000, 1_700_000_003_000] {
                sqlx::query(
                    "INSERT INTO usage_events (ts_ms, engine, endpoint, stream, outcome, tokens_source) \
                     VALUES (?, 'llama-cpp', 'chat-completions', 0, 'ok', 'unknown')",
                )
                .bind(ts)
                .execute(&pool)
                .await
                .expect("pre-migration usage row");
            }
            let max_before: i64 = sqlx::query_scalar("SELECT MAX(id) FROM usage_events")
                .fetch_one(&pool)
                .await
                .expect("max id before prune");
            assert_eq!(max_before, 3);
            // Retention pruning empties the ledger while AUTOINCREMENT
            // keeps its high-water mark in sqlite_sequence.
            sqlx::query("DELETE FROM usage_events")
                .execute(&pool)
                .await
                .expect("prune all rows");
            let seq_before: i64 =
                sqlx::query_scalar("SELECT seq FROM sqlite_sequence WHERE name = 'usage_events'")
                    .fetch_one(&pool)
                    .await
                    .expect("sequence before migration");
            assert_eq!(seq_before, 3);
            pool.close().await;
        }

        let store = Store::connect(&path).await.expect("migrate to v11");
        let row = store
            .insert_usage_event(&sample_usage(1_700_000_100_000, "post-migration"))
            .await
            .expect("insert after migration");
        assert_eq!(
            row.id, 4,
            "AUTOINCREMENT high-water mark must survive the table rebuild"
        );
        store.pool().close().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn usage_events_accept_widened_modality_endpoint_labels() {
        let store = Store::connect_memory().await.expect("memory store");
        for (index, endpoint) in [
            "audio-speech",
            "audio-transcriptions",
            "audio-translations",
            "images-generations",
            "images-edits",
            "systemone",
            "classify",
        ]
        .into_iter()
        .enumerate()
        {
            let offset = i64::try_from(index).expect("test index fits i64");
            let mut row = sample_usage(1_700_000_000_000 + offset, "modality");
            row.endpoint = endpoint.to_string();
            let persisted = store
                .insert_usage_event(&row)
                .await
                .unwrap_or_else(|error| panic!("{endpoint} must be accepted: {error}"));
            assert_eq!(persisted.endpoint, endpoint);
        }
        let mut bogus = sample_usage(1_700_000_100_000, "bogus");
        bogus.endpoint = "not-an-endpoint".to_string();
        assert!(
            store.insert_usage_event(&bogus).await.is_err(),
            "unknown endpoint labels stay rejected by the CHECK constraint"
        );
    }

    #[tokio::test]
    async fn usage_prune_bounds_by_age_then_oldest_excess() {
        let store = Store::connect_memory().await.expect("memory store");
        for ts in [1_000, 2_000, 3_000_000, 4_000_000, 5_000_000] {
            store
                .insert_usage_event(&sample_usage(ts, "alpha"))
                .await
                .expect("insert usage");
        }
        assert_eq!(store.count_usage_events().await.expect("count"), 5);
        assert_eq!(
            store
                .prune_usage_events(3_000, 100)
                .await
                .expect("prune by age"),
            2
        );
        assert_eq!(
            store.prune_usage_events(0, 2).await.expect("prune by size"),
            1
        );
        let survivors = store
            .list_usage_events(None, None, 10)
            .await
            .expect("list survivors");
        let surviving_ts: Vec<i64> = survivors.iter().map(|row| row.ts_ms).collect();
        assert_eq!(surviving_ts, vec![4_000_000, 5_000_000]);
        assert_eq!(
            store.prune_usage_events(0, 10).await.expect("prune noop"),
            0
        );
    }

    #[tokio::test]
    async fn usage_rollup_splits_provenance_and_filters() {
        let store = Store::connect_memory().await.expect("memory store");
        let base = 1_700_000_000_000_i64;
        let mut ok = sample_usage(base, "alpha");
        ok.completion_tokens = Some(3);
        store.insert_usage_event(&ok).await.expect("insert ok");
        let mut unknown = sample_usage(base + 1_000, "alpha");
        unknown.tokens_source = "unknown".to_string();
        unknown.prompt_tokens = None;
        unknown.completion_tokens = None;
        unknown.total_tokens = None;
        unknown.ttft_ms = None;
        store
            .insert_usage_event(&unknown)
            .await
            .expect("insert unknown");
        let mut err = sample_usage(base + 2_000, "beta");
        err.outcome = "error".to_string();
        err.error_kind = Some("upstream_error".to_string());
        err.prompt_tokens = None;
        err.completion_tokens = None;
        err.total_tokens = None;
        err.tokens_source = "unknown".to_string();
        store.insert_usage_event(&err).await.expect("insert error");

        let all = store
            .usage_rollup(&UsageFilter::default())
            .await
            .expect("rollup all");
        assert_eq!(all.sample_count, 3);
        assert_eq!(all.ok_count, 2);
        assert_eq!(all.error_count, 1);
        assert_eq!(all.cancelled_count, 0);
        assert_eq!(all.upstream_count, 1);
        assert_eq!(all.unknown_count, 2);
        assert_eq!(all.prompt_tokens, 11);
        assert_eq!(all.total_tokens, 14);
        assert_eq!(all.avg_ttft_ms, Some(12.5));

        let alpha = store
            .usage_rollup(&UsageFilter {
                route_alias: Some("alpha".to_string()),
                ..UsageFilter::default()
            })
            .await
            .expect("rollup route");
        assert_eq!(alpha.sample_count, 2);
        assert_eq!(alpha.upstream_count, 1);

        let errors_only = store
            .usage_rollup(&UsageFilter {
                outcome: Some("error".to_string()),
                ..UsageFilter::default()
            })
            .await
            .expect("rollup outcome");
        assert_eq!(errors_only.sample_count, 1);
        assert_eq!(errors_only.total_tokens, 0);

        let window = store
            .usage_rollup(&UsageFilter {
                since_ms: Some(base + 1_000),
                until_ms: Some(base + 2_000),
                ..UsageFilter::default()
            })
            .await
            .expect("rollup window");
        assert_eq!(window.sample_count, 1, "half-open [since, until)");
    }

    #[tokio::test]
    async fn usage_buckets_group_by_epoch_aligned_window() {
        let store = Store::connect_memory().await.expect("memory store");
        let hour = 3_600_000_i64;
        let t0 = hour * 10;
        for (offset, route) in [(0_i64, "alpha"), (1_000, "alpha"), (hour + 1_000, "beta")] {
            store
                .insert_usage_event(&sample_usage(t0 + offset, route))
                .await
                .expect("insert usage");
        }
        let buckets = store
            .usage_buckets(&UsageFilter::default(), hour)
            .await
            .expect("buckets");
        assert_eq!(buckets.len(), 2, "empty buckets are omitted");
        assert_eq!(buckets[0].bucket_start_ms, t0);
        assert_eq!(buckets[0].sample_count, 2);
        assert_eq!(buckets[0].total_tokens, 28);
        assert_eq!(buckets[0].upstream_count, 2);
        assert_eq!(buckets[1].bucket_start_ms, t0 + hour);
        assert_eq!(buckets[1].sample_count, 1);
        let day_buckets = store
            .usage_buckets(&UsageFilter::default(), 86_400_000)
            .await
            .expect("day buckets");
        assert_eq!(day_buckets.len(), 1);
        assert_eq!(day_buckets[0].sample_count, 3);
    }

    #[tokio::test]
    async fn audit_prune_bounds_by_age_then_oldest_excess() {
        let store = Store::connect_memory().await.expect("memory store");
        for ts in [1_000, 2_000, 3_000_000, 4_000_000, 5_000_000] {
            store
                .insert_audit(&sample_audit(ts, "slot.pin", "ok"))
                .await
                .expect("insert audit");
        }
        assert_eq!(store.count_audit().await.expect("count"), 5);
        // Age bound: ts < 3_000 drops the two oldest rows only.
        assert_eq!(
            store.prune_audit(3_000, 100).await.expect("prune by age"),
            2
        );
        assert_eq!(store.count_audit().await.expect("count"), 3);
        // Size bound: cap 2 drops the oldest excess (ts 3_000_000).
        assert_eq!(store.prune_audit(0, 2).await.expect("prune by size"), 1);
        let survivors = store
            .list_audit(None, None, None, 10)
            .await
            .expect("list survivors");
        let surviving_ts: Vec<i64> = survivors.iter().map(|row| row.ts_ms).collect();
        assert_eq!(surviving_ts, vec![4_000_000, 5_000_000]);
        // A no-op prune deletes nothing.
        assert_eq!(store.prune_audit(0, 10).await.expect("prune noop"), 0);
    }

    #[tokio::test]
    async fn audit_rows_survive_file_reconnect_restart() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |duration| duration.as_nanos());
        let dir = std::env::temp_dir().join(format!(
            "strixd-store-audit-restart-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let path = dir.join("strixd.db");
        let persisted;
        {
            let store = Store::connect(&path).await.expect("first boot store");
            persisted = store
                .insert_audit(&sample_audit(1_700_000_001_000, "slot.pin", "ok"))
                .await
                .expect("insert audit");
            store.pool().close().await;
        }
        // Simulated daemon restart: a fresh pool on the same file.
        let store = Store::connect(&path).await.expect("restarted store");
        assert_eq!(
            store
                .list_audit(None, None, None, 10)
                .await
                .expect("audit after restart"),
            vec![persisted],
            "audit row written before restart must survive"
        );
        store.pool().close().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ---- S-42 migration safety ----

    fn s42_temp_dir(label: &str) -> std::path::PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |duration| duration.as_nanos());
        let dir = std::env::temp_dir().join(format!(
            "strixd-store-s42-{label}-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    fn latest_schema_version() -> i64 {
        MIGRATOR
            .iter()
            .last()
            .map_or(0, |migration| migration.version)
    }

    /// Build a database at schema v3 (all migrations but the last)
    /// by running a subset `Migrator` over the embedded set.
    async fn make_v3_database(path: &Path) {
        let subset = sqlx::migrate::Migrator {
            migrations: std::borrow::Cow::Borrowed(
                &MIGRATOR.migrations[..MIGRATOR.migrations.len() - 1],
            ),
            ..sqlx::migrate::Migrator::DEFAULT
        };
        let latest = MIGRATOR
            .iter()
            .last()
            .map_or(0, |migration| migration.version);
        let options = SqliteConnectOptions::new()
            .filename(path)
            .create_if_missing(true)
            .journal_mode(SqliteJournalMode::Wal)
            .foreign_keys(true);
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(options)
            .await
            .expect("fixture pool");
        subset.run(&pool).await.expect("apply v3 subset");
        let applied: i64 = sqlx::query_scalar("SELECT MAX(version) FROM _sqlx_migrations")
            .fetch_one(&pool)
            .await
            .expect("fixture applied version");
        assert_eq!(applied, latest - 1, "fixture must stop one version short");
        pool.close().await;
    }

    async fn applied_max_version(path: &Path) -> i64 {
        let options = SqliteConnectOptions::new().filename(path);
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(options)
            .await
            .expect("probe pool");
        let applied: i64 = sqlx::query_scalar("SELECT MAX(version) FROM _sqlx_migrations")
            .fetch_one(&pool)
            .await
            .expect("probe applied version");
        pool.close().await;
        applied
    }

    fn backup_files(dir: &Path) -> Vec<std::path::PathBuf> {
        let backups = dir.join("backups");
        if !backups.is_dir() {
            return Vec::new();
        }
        let mut files: Vec<std::path::PathBuf> = std::fs::read_dir(&backups)
            .expect("read backups dir")
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .filter(|path| path.is_file())
            .collect();
        files.sort();
        files
    }

    #[tokio::test]
    async fn s42_pending_migration_snapshots_before_migrating() {
        // Acceptance: v(N-1) fixture + vN binary ⇒ snapshot exists,
        // migrates.
        let dir = s42_temp_dir("snapshot");
        let path = dir.join("strixd.db");
        make_v3_database(&path).await;

        let store = Store::connect(&path).await.expect("connect migrates");
        assert_eq!(
            schema_version(),
            u32::try_from(latest_schema_version()).expect("latest fits u32")
        );
        // v4 object now exists.
        let assignments: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM assignments")
            .fetch_one(store.pool())
            .await
            .expect("assignments table after migration");
        assert_eq!(assignments, 0);
        store.pool().close().await;

        let backups = backup_files(&dir);
        assert_eq!(backups.len(), 1, "exactly one pre-migration snapshot");
        let bytes = std::fs::read(&backups[0]).expect("read snapshot");
        assert!(
            bytes.starts_with(b"SQLite format 3\0"),
            "snapshot is a sqlite database"
        );
        assert_eq!(
            applied_max_version(&backups[0]).await,
            latest_schema_version() - 1
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn s42_unwritable_backup_dir_aborts_before_migrating() {
        // Acceptance: unwritable backup dir ⇒ typed startup
        // failure, DB unchanged.
        let dir = s42_temp_dir("unwritable");
        let path = dir.join("strixd.db");
        make_v3_database(&path).await;
        // Block snapshot creation: `backups` exists as a file.
        std::fs::write(dir.join("backups"), b"not a directory").expect("plant blocker");

        let error = Store::connect(&path)
            .await
            .expect_err("connect must refuse when the backup cannot be written");
        assert!(
            error.to_string().contains("migration backup"),
            "typed backup error, got: {error}"
        );
        assert_eq!(
            applied_max_version(&path).await,
            latest_schema_version() - 1,
            "database must be unchanged (still at fixture version)"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn s42_fresh_and_current_databases_take_no_snapshot() {
        // No applied migrations (fresh) and no pending migrations
        // (current) both skip the snapshot.
        let dir = s42_temp_dir("fresh");
        let path = dir.join("strixd.db");
        let store = Store::connect(&path).await.expect("fresh connect");
        store.pool().close().await;
        assert!(backup_files(&dir).is_empty(), "fresh DB: no snapshot");

        let store = Store::connect(&path).await.expect("second connect");
        store.pool().close().await;
        assert!(backup_files(&dir).is_empty(), "current DB: no snapshot");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn s42_concurrent_first_opens_do_not_lock() {
        // Acceptance: 20 concurrent first-opens ⇒ no
        // `database is locked`.
        let dir = s42_temp_dir("concurrent");
        let path = dir.join("strixd.db");
        let mut handles = Vec::new();
        for _ in 0..20 {
            let path = path.clone();
            handles.push(tokio::spawn(async move { Store::connect(&path).await }));
        }
        for handle in handles {
            let store = handle
                .await
                .expect("join connect task")
                .expect("concurrent first-open must succeed");
            store.pool().close().await;
        }
        assert_eq!(applied_max_version(&path).await, latest_schema_version());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn s42_probe_reads_version_without_creating() {
        // Doctor probe: missing file => None and still missing
        // afterwards; existing current DB => Some(schema_version()) read-only.
        let dir = s42_temp_dir("probe");
        let missing = dir.join("strixd.db");
        assert_eq!(
            applied_schema_version_at(&missing)
                .await
                .expect("probe missing"),
            None
        );
        assert!(!missing.exists(), "probe must not create the database");

        let path = dir.join("live.db");
        let store = Store::connect(&path).await.expect("connect");
        store.pool().close().await;
        assert_eq!(
            applied_schema_version_at(&path)
                .await
                .expect("probe existing"),
            Some(schema_version())
        );
        // Clean-close WAL is absent/empty, so the immutable probe
        // path must not recreate a non-empty -wal sidecar.
        let wal = std::path::PathBuf::from(format!("{}-wal", path.display()));
        assert!(
            !wal.exists() || std::fs::metadata(&wal).expect("wal stat").len() == 0,
            "probe must not recreate a non-empty -wal sidecar"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn s42_loose_backup_dir_permissions_abort_before_migrating() {
        use std::os::unix::fs::PermissionsExt;
        let dir = s42_temp_dir("loose-backups");
        let path = dir.join("strixd.db");
        make_v3_database(&path).await;
        let backups = dir.join("backups");
        std::fs::create_dir(&backups).expect("create backups dir");
        std::fs::set_permissions(&backups, std::fs::Permissions::from_mode(0o755))
            .expect("loosen backups dir");

        let error = Store::connect(&path)
            .await
            .expect_err("loose backups dir must refuse");
        assert!(
            error.to_string().contains("group/world accessible"),
            "typed permissions refusal, got: {error}"
        );
        assert_eq!(
            applied_max_version(&path).await,
            latest_schema_version() - 1
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn lineup_assignment(name: &str, pinned: bool) -> AssignmentRecord {
        AssignmentRecord {
            name: name.to_string(),
            recipe_id: "recipes/test".to_string(),
            tune_ref: Some("tune-a".to_string()),
            execution_mode: None,
            pinned,
            priority: None,
            max_inflight: None,
            overrides_json: None,
            created_at: 1_700_000_000_000,
            updated_at: 1_700_000_000_000,
        }
    }

    fn lineup_route(alias: &str, assignment: &str) -> RouteRecord {
        RouteRecord {
            alias: alias.to_string(),
            recipe_ids_json: "[\"recipes/test\"]".to_string(),
            assignment_name: Some(assignment.to_string()),
            fallback_assignment_names_json: None,
            owns_assignments: false,
            legacy_recipe_ids_json: None,
            created_at: 1_700_000_000_000,
            updated_at: 1_700_000_000_000,
        }
    }

    #[tokio::test]
    async fn apply_lineup_aborts_when_upsert_targets_a_pinned_row() {
        let store = Store::connect_memory().await.expect("memory store");
        store
            .upsert_assignment(&lineup_assignment("pinned", true))
            .await
            .expect("seed pinned");
        let mut replacement = lineup_assignment("pinned", false);
        replacement.recipe_id = "recipes/other".to_string();
        let error = store
            .apply_lineup(&[replacement], &[], &[], &[])
            .await
            .expect_err("pinned upsert conflict aborts");
        assert!(
            matches!(error, StoreError::LineupPinnedConflict { ref name } if name == "pinned"),
            "{error}"
        );
        let stored = store
            .get_assignment("pinned")
            .await
            .expect("get")
            .expect("pinned row kept");
        assert_eq!(stored.recipe_id, "recipes/test");
        assert!(stored.pinned, "stored pin preserved");
    }

    #[tokio::test]
    async fn apply_lineup_applies_batch_atomically_and_protects_pinned() {
        let store = Store::connect_memory().await.expect("memory store");
        store
            .upsert_assignment(&lineup_assignment("keep", false))
            .await
            .expect("seed keep");
        store
            .upsert_assignment(&lineup_assignment("drop", false))
            .await
            .expect("seed drop");
        store
            .upsert_assignment(&lineup_assignment("pinned", true))
            .await
            .expect("seed pinned");
        store
            .upsert_route(&lineup_route("old-route", "drop"))
            .await
            .expect("seed route");

        let mut updated = lineup_assignment("keep", false);
        updated.max_inflight = Some(3);
        let mut fresh = lineup_assignment("fresh", false);
        fresh.created_at = 1_700_000_100_000;
        fresh.updated_at = 1_700_000_100_000;
        store
            .apply_lineup(
                &[updated, fresh],
                &["drop".to_string(), "pinned".to_string()],
                &[lineup_route("new-route", "fresh")],
                &["old-route".to_string()],
            )
            .await
            .expect("apply lineup");

        let assignments = store.list_assignments().await.expect("list assignments");
        let names: Vec<&str> = assignments.iter().map(|a| a.name.as_str()).collect();
        assert_eq!(names, vec!["keep", "pinned", "fresh"]);
        let keep = store
            .get_assignment("keep")
            .await
            .expect("get")
            .expect("keep");
        assert_eq!(keep.max_inflight, Some(3));
        assert_eq!(
            store.get_assignment("drop").await.expect("get"),
            None,
            "unpinned stale row deleted"
        );
        assert!(
            store.get_assignment("pinned").await.expect("get").is_some(),
            "pinned row protected at the storage boundary"
        );
        let routes = store.list_routes().await.expect("list routes");
        let aliases: Vec<&str> = routes.iter().map(|r| r.alias.as_str()).collect();
        assert_eq!(aliases, vec!["new-route"]);

        // A failing upsert inside the batch rolls the whole transaction back.
        let mut bad = lineup_assignment("bad", false);
        bad.execution_mode = Some("gpu".to_string());
        let error = store
            .apply_lineup(
                &[bad],
                &["keep".to_string()],
                &[],
                &["new-route".to_string()],
            )
            .await
            .expect_err("CHECK constraint aborts batch");
        assert!(error.to_string().contains("sqlite"), "{error}");
        assert!(
            store.get_assignment("keep").await.expect("get").is_some(),
            "rollback keeps earlier state"
        );
        assert_eq!(store.list_routes().await.expect("routes").len(), 1);
    }
}
