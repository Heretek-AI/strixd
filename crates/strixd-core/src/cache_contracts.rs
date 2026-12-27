//! Prompt-cache capability, retention and disk-manifest contracts (MB-08).
//!
//! Adapted from `MBufo` `src/cache/{types,identity,retention,disk,streaming}.hpp`
//! and `src/cache/disk.cpp` / `docs/cache-redesign/cards/07-retention-policy.md`
//! / `11-publication-and-crash-safety.md` at commit
//! `235c2736e5a3eb2a1a9e14245f09733e7db81d3b3` (MIT; see
//! `THIRD_PARTY_NOTICES.md`).
//!
//! These are contracts and validators only: strixd does not own an Engine KV
//! cache. Any runner advertising `supports.prompt_cache` in `runners.json`
//! must satisfy the identity, component, retention-event and disk-publication
//! invariants documented in `docs/cache-contracts.md`.

use std::collections::HashSet;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thiserror::Error;

use crate::{CoreError, validation};

/// Schema identifier for the reference checksummed cache manifest payload.
pub const CACHE_MANIFEST_SCHEMA: &str = "strixd.cache-manifest.v1";
/// Maximum total encoded manifest size (payload + SHA-256 trailer).
pub const CACHE_MANIFEST_MAX_BYTES: usize = 16 * 1024 * 1024;
/// SHA-256 checksum trailer length in bytes.
pub const CACHE_MANIFEST_CHECKSUM_BYTES: usize = 32;
/// Maximum exact token prefix carried by a manifest.
pub const CACHE_MANIFEST_MAX_TOKENS: usize = 2 * 1024 * 1024;
/// Maximum supplemental input-identity bytes.
pub const CACHE_MANIFEST_MAX_INPUT_BYTES: usize = 65_536;
/// Maximum component records in one manifest.
pub const CACHE_MANIFEST_MAX_COMPONENTS: usize = 256;
/// Maximum chunk/tail/private payload references in one manifest.
pub const CACHE_MANIFEST_MAX_REFERENCES: usize = 65_536;
/// Maximum retained checkpoint records in an engine RAM cache.
pub const CACHE_RETENTION_RECORD_LIMIT: u64 = 128;
/// Default staging floor reference for `MBufo` (1 MiB); gufo 0.45 defaults to
/// 8 MiB. Operators must treat staging as configurable and at least the
/// largest component row.
pub const CACHE_STAGING_REFERENCE_MBUFO_BYTES: u64 = 1 << 20;

/// Storage tier an Engine cache advertises.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CacheMode {
    Ram,
    Disk,
}

/// Component kinds an Engine continuation cache can retain.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CacheComponentKind {
    /// Append-only rows (attention K/V, etc.) chunked at `rows_per_chunk`.
    AppendRows,
    /// Whole private state (recurrent/GDN/indexer/position/sampling) copied
    /// at an exact coherent boundary.
    PrivateState,
}

/// Static descriptor of one retained model-state component.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CacheComponentDescriptor {
    pub id: u32,
    pub layout_version: u32,
    pub kind: CacheComponentKind,
    #[serde(default)]
    pub row_bytes: u64,
    #[serde(default)]
    pub rows_per_chunk: u64,
    #[serde(default)]
    pub state_bytes: u64,
}

impl CacheComponentDescriptor {
    /// Validate a self-describing component geometry.
    pub fn validate(&self, context: &str) -> Result<(), CoreError> {
        if self.layout_version == 0 {
            return Err(validation(format!(
                "{context}.layout_version must be greater than 0"
            )));
        }
        match self.kind {
            CacheComponentKind::AppendRows => {
                if self.row_bytes == 0 || self.rows_per_chunk == 0 || self.state_bytes != 0 {
                    return Err(validation(format!(
                        "{context} append_rows component requires row_bytes > 0, \
                         rows_per_chunk > 0 and state_bytes == 0"
                    )));
                }
            }
            CacheComponentKind::PrivateState => {
                if self.row_bytes != 0 || self.rows_per_chunk != 0 || self.state_bytes == 0 {
                    return Err(validation(format!(
                        "{context} private_state component requires state_bytes > 0 \
                         and zero row_bytes/rows_per_chunk"
                    )));
                }
            }
        }
        Ok(())
    }
}

/// Per-component logical execution boundary (`valid_rows` counts the
/// component's own rows, not prompt tokens).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CacheComponentPosition {
    pub id: u32,
    pub valid_rows: u64,
}

/// Continuation-cache capability flags (explicit false is meaningful).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CacheCapabilities {
    /// False explicitly describes models with no token-prefix continuation.
    #[serde(default)]
    pub continuation: bool,
    /// Snapshots carry a stable persistent encoding across restart.
    #[serde(default)]
    pub persistent_encoding: bool,
    /// Restore may take rows in place (page mapping) instead of copying.
    #[serde(default)]
    pub shared_restore: bool,
}

/// Declarative cache capability claim for a Runner (`supports.prompt_cache`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PromptCacheCapabilities {
    /// Cache modes the Runner can serve (`ram`, `disk`).
    #[serde(default)]
    pub modes: Vec<CacheMode>,
    /// Compatibility identity covers weights, tokenizer/template, state ABI,
    /// precision, context policy and speculative configuration.
    #[serde(default)]
    pub identity_scoped: bool,
    #[serde(default)]
    pub capabilities: CacheCapabilities,
    /// Optional component descriptors for component-cache Runners.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub components: Vec<CacheComponentDescriptor>,
}

impl PromptCacheCapabilities {
    /// Validate capability claims. Publication gates should require live
    /// evidence for each advertised mode before accepting a `Runner` release.
    pub fn validate(&self, context: &str) -> Result<(), CoreError> {
        if self.modes.is_empty() {
            return Err(validation(format!(
                "{context}.modes must list at least one cache mode when prompt_cache is declared"
            )));
        }
        let mut seen = HashSet::new();
        for (index, mode) in self.modes.iter().enumerate() {
            if !seen.insert(*mode) {
                return Err(validation(format!(
                    "{context}.modes[{index}] duplicates cache mode {mode:?}"
                )));
            }
        }
        if self.modes.contains(&CacheMode::Disk) && !self.identity_scoped {
            return Err(validation(format!(
                "{context}.identity_scoped must be true when disk cache is advertised"
            )));
        }
        let mut component_ids = HashSet::new();
        for (index, component) in self.components.iter().enumerate() {
            if !component_ids.insert(component.id) {
                return Err(validation(format!(
                    "{context}.components[{index}].id duplicates component id {}",
                    component.id
                )));
            }
            component.validate(&format!("{context}.components[{index}]"))?;
        }
        Ok(())
    }

    /// True when `mode` is advertised.
    #[must_use]
    pub fn supports_mode(&self, mode: CacheMode) -> bool {
        self.modes.contains(&mode)
    }
}

/// Why a retained checkpoint exists (distinct from execution provenance).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CacheRetentionPurpose {
    Retry,
    History,
    Continuation,
    BranchPoint,
}

impl CacheRetentionPurpose {
    /// Base eviction rank before dynamic coverage/fork adjustments:
    /// retry 0, history 1, continuation 2, branch point 3.
    #[must_use]
    pub const fn base_rank(self) -> u32 {
        match self {
            Self::Retry => 0,
            Self::History => 1,
            Self::Continuation => 2,
            Self::BranchPoint => 3,
        }
    }
}

/// Checkpoint capture provenance recorded in a manifest.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CacheCheckpointPurpose {
    Prompt,
    Generated,
    Grid,
    Learned,
}

/// Retention action emitted by a cache implementation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CacheRetentionAction {
    Admitted,
    Refused,
    Removed,
    Touched,
}

/// Reason attached to a retention action.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CacheRetentionReason {
    Captured,
    ByteCapacity,
    RecordCapacity,
    ExactReplacement,
    EditedTail,
    CaptureFailure,
    Cancelled,
    Invalid,
    Explicit,
    Shutdown,
}

/// Observability event for one cache admission, refusal, removal or touch.
///
/// The event deliberately carries no prompt tokens or model content; only
/// IDs, positions, ranks, sizes and reason codes (`MBufo` retention event).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CacheRetentionEvent {
    pub sequence: u64,
    pub action: CacheRetentionAction,
    pub reason: CacheRetentionReason,
    pub checkpoint_id: u64,
    pub boundary: u64,
    pub purpose: CacheRetentionPurpose,
    pub rank: u32,
    pub last_used: u64,
    /// Unique payload bytes actually freed (a removal with external pins
    /// or shared chunks can free zero).
    pub unique_bytes_freed: u64,
    pub retained_records: u64,
    /// Actual ledger total, including shared storage, reservations, free
    /// backing, other owners and metadata.
    pub ledger_bytes: u64,
    pub retained_payload_bytes: u64,
}

impl CacheRetentionEvent {
    /// Validate event bounds (record limit pinned by the retention contract).
    pub fn validate(&self) -> Result<(), CoreError> {
        if self.retained_records > CACHE_RETENTION_RECORD_LIMIT {
            return Err(validation(format!(
                "cache retention event retained_records {} exceeds limit {}",
                self.retained_records, CACHE_RETENTION_RECORD_LIMIT
            )));
        }
        Ok(())
    }
}

/// A referenced immutable payload file (chunk, tail, or private state).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CachePayloadRef {
    /// 32 lowercase hex characters (16-byte opaque file ID).
    pub file_id: String,
    pub bytes: u64,
    /// `CRC-64/ECMA-182` over the referenced file bytes.
    pub crc64: u64,
}

/// One component's persisted state inside a reference manifest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CacheManifestComponent {
    pub descriptor: CacheComponentDescriptor,
    pub position: CacheComponentPosition,
    #[serde(default)]
    pub chunks: Vec<CachePayloadRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tail: Option<CachePayloadRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub private_state: Option<CachePayloadRef>,
}

/// Reference checksummed disk cache manifest (`MBufo` disk manifest contract).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CacheManifest {
    pub schema: String,
    pub checkpoint_id: u64,
    pub lineage_id: u64,
    pub compatibility_sha256: String,
    /// Supplemental non-token input identity (images/audio), lowercase hex.
    #[serde(default)]
    pub input_identity: String,
    /// Exact token prefix covered by the checkpoint.
    #[serde(default)]
    pub tokens: Vec<u32>,
    pub components: Vec<CacheManifestComponent>,
    pub purpose: CacheCheckpointPurpose,
    #[serde(default)]
    pub rank: u32,
}

/// Errors from cache manifest validation, encoding, decoding or publication.
#[derive(Debug, Error)]
pub enum CacheManifestError {
    #[error("cache manifest is truncated: {0} bytes")]
    Truncated(usize),
    #[error("cache manifest is too large: {0} bytes (limit {CACHE_MANIFEST_MAX_BYTES})")]
    TooLarge(usize),
    #[error("cache manifest checksum mismatch")]
    ChecksumMismatch,
    #[error("invalid cache manifest: {0}")]
    Invalid(String),
    #[error("invalid cache manifest destination name: {0}")]
    InvalidName(String),
    #[error("cache manifest destination already exists: {0}")]
    AlreadyExists(PathBuf),
    #[error("cache manifest publication I/O error: {0}")]
    Io(#[from] std::io::Error),
}

fn invalid_manifest(message: impl Into<String>) -> CacheManifestError {
    CacheManifestError::Invalid(message.into())
}

fn is_lower_hex(value: &str) -> bool {
    value
        .bytes()
        .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn validate_payload_ref(
    payload: &CachePayloadRef,
    context: &str,
) -> Result<(), CacheManifestError> {
    if payload.file_id.len() != 32 || !is_lower_hex(&payload.file_id) {
        return Err(invalid_manifest(format!(
            "{context}.file_id must be 32 lowercase hex characters"
        )));
    }
    if payload.bytes == 0 {
        return Err(invalid_manifest(format!(
            "{context}.bytes must be greater than 0"
        )));
    }
    Ok(())
}

impl CacheManifest {
    /// Validate schema, bounds, component geometry and reference integrity.
    pub fn validate(&self) -> Result<(), CacheManifestError> {
        self.validate_header()?;
        let token_count = u64::try_from(self.tokens.len())
            .map_err(|_| invalid_manifest("token count does not fit u64"))?;
        let mut references = 0_usize;
        let mut seen_file_ids = HashSet::new();
        let mut previous_id: Option<u32> = None;
        for (index, component) in self.components.iter().enumerate() {
            let context = format!("components[{index}]");
            validate_manifest_component(
                &context,
                component,
                token_count,
                &mut previous_id,
                &mut references,
                &mut seen_file_ids,
            )?;
        }
        Ok(())
    }

    fn validate_header(&self) -> Result<(), CacheManifestError> {
        if self.schema != CACHE_MANIFEST_SCHEMA {
            return Err(invalid_manifest(format!(
                "schema must be `{CACHE_MANIFEST_SCHEMA}`, got `{}`",
                self.schema
            )));
        }
        if self.checkpoint_id == 0 || self.lineage_id == 0 {
            return Err(invalid_manifest(
                "checkpoint_id and lineage_id must be non-zero",
            ));
        }
        if self.compatibility_sha256.len() != 64 || !is_lower_hex(&self.compatibility_sha256) {
            return Err(invalid_manifest(
                "compatibility_sha256 must be 64 lowercase hex characters",
            ));
        }
        if self.input_identity.len() % 2 != 0
            || self.input_identity.len() > CACHE_MANIFEST_MAX_INPUT_BYTES * 2
            || !is_lower_hex(&self.input_identity)
        {
            return Err(invalid_manifest(
                "input_identity must be lowercase hex within the input-size limit",
            ));
        }
        if self.tokens.len() > CACHE_MANIFEST_MAX_TOKENS {
            return Err(invalid_manifest(format!(
                "tokens length {} exceeds limit {CACHE_MANIFEST_MAX_TOKENS}",
                self.tokens.len()
            )));
        }
        if self.components.is_empty() || self.components.len() > CACHE_MANIFEST_MAX_COMPONENTS {
            return Err(invalid_manifest(format!(
                "components count must be between 1 and {CACHE_MANIFEST_MAX_COMPONENTS}"
            )));
        }
        Ok(())
    }
}

fn validate_manifest_component(
    context: &str,
    component: &CacheManifestComponent,
    token_count: u64,
    previous_id: &mut Option<u32>,
    references: &mut usize,
    seen_file_ids: &mut HashSet<String>,
) -> Result<(), CacheManifestError> {
    let descriptor = &component.descriptor;
    descriptor
        .validate(context)
        .map_err(|error| invalid_manifest(error.to_string()))?;
    if component.position.id != descriptor.id {
        return Err(invalid_manifest(format!(
            "{context}.position.id must equal descriptor.id"
        )));
    }
    if let Some(previous) = *previous_id
        && descriptor.id <= previous
    {
        return Err(invalid_manifest(format!(
            "{context}.descriptor.id must be strictly increasing"
        )));
    }
    *previous_id = Some(descriptor.id);
    *references += component.chunks.len()
        + usize::from(component.tail.is_some())
        + usize::from(component.private_state.is_some());
    if *references > CACHE_MANIFEST_MAX_REFERENCES {
        return Err(invalid_manifest(format!(
            "payload references exceed {CACHE_MANIFEST_MAX_REFERENCES}"
        )));
    }
    match descriptor.kind {
        CacheComponentKind::AppendRows => {
            validate_append_component(context, component, seen_file_ids)
        }
        CacheComponentKind::PrivateState => {
            validate_private_component(context, component, token_count, seen_file_ids)
        }
    }
}

fn insert_file_id(
    seen_file_ids: &mut HashSet<String>,
    file_id: &str,
    context: &str,
) -> Result<(), CacheManifestError> {
    if seen_file_ids.insert(file_id.to_string()) {
        Ok(())
    } else {
        Err(invalid_manifest(format!(
            "{context}.file_id duplicates another payload reference"
        )))
    }
}

fn validate_append_component(
    context: &str,
    component: &CacheManifestComponent,
    seen_file_ids: &mut HashSet<String>,
) -> Result<(), CacheManifestError> {
    let descriptor = &component.descriptor;
    if component.private_state.is_some() {
        return Err(invalid_manifest(format!(
            "{context} append_rows component must not carry private_state"
        )));
    }
    let expected_chunks = component.position.valid_rows / descriptor.rows_per_chunk;
    if u64::try_from(component.chunks.len()).ok() != Some(expected_chunks) {
        return Err(invalid_manifest(format!(
            "{context}.chunks count must equal valid_rows / rows_per_chunk"
        )));
    }
    let full_bytes = descriptor
        .row_bytes
        .checked_mul(descriptor.rows_per_chunk)
        .ok_or_else(|| invalid_manifest("chunk byte size overflow"))?;
    for (chunk_index, chunk) in component.chunks.iter().enumerate() {
        let chunk_context = format!("{context}.chunks[{chunk_index}]");
        validate_payload_ref(chunk, &chunk_context)?;
        if chunk.bytes != full_bytes {
            return Err(invalid_manifest(format!(
                "{chunk_context}.bytes must equal row_bytes * rows_per_chunk"
            )));
        }
        insert_file_id(seen_file_ids, &chunk.file_id, &chunk_context)?;
    }
    let remaining = component.position.valid_rows % descriptor.rows_per_chunk;
    if component.tail.is_some() != (remaining != 0) {
        return Err(invalid_manifest(format!(
            "{context}.tail presence must match valid_rows % rows_per_chunk"
        )));
    }
    if let Some(tail) = &component.tail {
        let tail_context = format!("{context}.tail");
        validate_payload_ref(tail, &tail_context)?;
        let tail_bytes = descriptor
            .row_bytes
            .checked_mul(remaining)
            .ok_or_else(|| invalid_manifest("tail byte size overflow"))?;
        if tail.bytes != tail_bytes {
            return Err(invalid_manifest(format!(
                "{tail_context}.bytes must equal row_bytes * remaining rows"
            )));
        }
        insert_file_id(seen_file_ids, &tail.file_id, &tail_context)?;
    }
    Ok(())
}

fn validate_private_component(
    context: &str,
    component: &CacheManifestComponent,
    token_count: u64,
    seen_file_ids: &mut HashSet<String>,
) -> Result<(), CacheManifestError> {
    if !component.chunks.is_empty()
        || component.tail.is_some()
        || component.position.valid_rows != token_count
    {
        return Err(invalid_manifest(format!(
            "{context} private_state component must carry no chunks/tail and sit at token_count"
        )));
    }
    let Some(private_state) = &component.private_state else {
        return Err(invalid_manifest(format!(
            "{context} private_state component requires private_state payload"
        )));
    };
    let state_context = format!("{context}.private_state");
    validate_payload_ref(private_state, &state_context)?;
    if private_state.bytes != component.descriptor.state_bytes {
        return Err(invalid_manifest(format!(
            "{state_context}.bytes must equal descriptor.state_bytes"
        )));
    }
    insert_file_id(seen_file_ids, &private_state.file_id, &state_context)?;
    Ok(())
}

/// `CRC-64/ECMA-182` update (polynomial `0x42F0E1EBA9EA3693`, initial zero,
/// no reflection, no final XOR) matching `MBufo` `DiskChecksum`.
#[must_use]
pub fn cache_checksum64_update(mut crc: u64, bytes: &[u8]) -> u64 {
    const POLYNOMIAL: u64 = 0x42F0_E1EB_A9EA_3693;
    for &byte in bytes {
        crc ^= u64::from(byte) << 56;
        for _ in 0..8 {
            crc = if crc & (1 << 63) != 0 {
                (crc << 1) ^ POLYNOMIAL
            } else {
                crc << 1
            };
        }
    }
    crc
}

/// `CRC-64/ECMA-182` over `bytes`.
#[must_use]
pub fn cache_checksum64(bytes: &[u8]) -> u64 {
    cache_checksum64_update(0, bytes)
}

/// Encode a manifest as JSON payload plus a trailing SHA-256 checksum
/// over the payload bytes (excluded from its own input).
///
/// # Errors
///
/// Returns [`CacheManifestError`] when validation fails, serialization
/// fails, or the encoded size exceeds [`CACHE_MANIFEST_MAX_BYTES`].
pub fn encode_cache_manifest(manifest: &CacheManifest) -> Result<Vec<u8>, CacheManifestError> {
    manifest.validate()?;
    let payload = serde_json::to_vec(manifest)
        .map_err(|error| invalid_manifest(format!("serialization failed: {error}")))?;
    let total = payload
        .len()
        .checked_add(CACHE_MANIFEST_CHECKSUM_BYTES)
        .ok_or_else(|| invalid_manifest("manifest size overflow"))?;
    if total > CACHE_MANIFEST_MAX_BYTES {
        return Err(CacheManifestError::TooLarge(total));
    }
    let checksum = Sha256::digest(&payload);
    let mut encoded = payload;
    encoded.extend_from_slice(&checksum);
    Ok(encoded)
}

/// Decode and validate a checksummed manifest, rejecting truncated, oversized,
/// checksum-mismatched or geometrically invalid input.
///
/// # Errors
///
/// Returns [`CacheManifestError`] for any malformed or invalid manifest.
pub fn decode_cache_manifest(bytes: &[u8]) -> Result<CacheManifest, CacheManifestError> {
    if bytes.len() > CACHE_MANIFEST_MAX_BYTES {
        return Err(CacheManifestError::TooLarge(bytes.len()));
    }
    if bytes.len() <= CACHE_MANIFEST_CHECKSUM_BYTES {
        return Err(CacheManifestError::Truncated(bytes.len()));
    }
    let split = bytes.len() - CACHE_MANIFEST_CHECKSUM_BYTES;
    let (payload, trailer) = bytes.split_at(split);
    let expected = Sha256::digest(payload);
    if trailer != expected.as_slice() {
        return Err(CacheManifestError::ChecksumMismatch);
    }
    let manifest: CacheManifest = serde_json::from_slice(payload)
        .map_err(|error| invalid_manifest(format!("JSON decode failed: {error}")))?;
    manifest.validate()?;
    Ok(manifest)
}

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

fn validate_destination_name(file_name: &str) -> Result<(), CacheManifestError> {
    if file_name.is_empty()
        || file_name.starts_with('.')
        || file_name.contains("..")
        || !file_name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
    {
        return Err(CacheManifestError::InvalidName(file_name.to_string()));
    }
    Ok(())
}

fn sync_directory(dir: &Path) -> std::io::Result<()> {
    let handle = File::open(dir)?;
    handle.sync_all()
}

/// Publish an encoded cache manifest into `dir` without replacing an existing
/// destination.
///
/// Validation happens first (checksum, schema, geometry). The bytes are
/// written exclusively to a sibling temporary file, `fsync`ed, atomically
/// linked into the final name (`hard_link` fails if the destination exists —
/// no-replace), the directory is `fsync`ed, and the temporary file is removed
/// and the directory synced again. A failed publish leaves no temporary file
/// behind and never overwrites an existing manifest.
///
/// # Errors
///
/// Returns [`CacheManifestError`] when the manifest is invalid, the destination
/// name is unsafe, the destination exists, or filesystem I/O fails.
pub fn publish_cache_manifest(
    dir: &Path,
    file_name: &str,
    encoded_manifest: &[u8],
) -> Result<PathBuf, CacheManifestError> {
    validate_destination_name(file_name)?;
    let _manifest = decode_cache_manifest(encoded_manifest)?;
    fs::create_dir_all(dir)?;
    let destination = dir.join(file_name);
    if fs::symlink_metadata(&destination).is_ok() {
        return Err(CacheManifestError::AlreadyExists(destination));
    }
    let nonce = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let temp_path = dir.join(format!(".tmp-{}-{nonce}", std::process::id()));
    let write_result = (|| -> std::io::Result<()> {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp_path)?;
        file.write_all(encoded_manifest)?;
        file.sync_all()?;
        Ok(())
    })();
    if let Err(error) = write_result {
        let _ = fs::remove_file(&temp_path);
        return Err(CacheManifestError::Io(error));
    }
    let link_result = fs::hard_link(&temp_path, &destination);
    if let Err(error) = link_result {
        let _ = fs::remove_file(&temp_path);
        return if error.kind() == std::io::ErrorKind::AlreadyExists {
            Err(CacheManifestError::AlreadyExists(destination))
        } else {
            Err(CacheManifestError::Io(error))
        };
    }
    let sync_result = sync_directory(dir);
    let remove_result = fs::remove_file(&temp_path);
    if let Err(error) = sync_result {
        return Err(CacheManifestError::Io(error));
    }
    if let Err(error) = remove_result {
        return Err(CacheManifestError::Io(error));
    }
    sync_directory(dir)?;
    Ok(destination)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn descriptor_appended() -> CacheComponentDescriptor {
        CacheComponentDescriptor {
            id: 1,
            layout_version: 1,
            kind: CacheComponentKind::AppendRows,
            row_bytes: 16,
            rows_per_chunk: 4,
            state_bytes: 0,
        }
    }

    fn payload(seed: &str) -> CachePayloadRef {
        CachePayloadRef {
            file_id: seed.repeat(32 / seed.len()),
            bytes: 64,
            crc64: 0x1234,
        }
    }

    fn sample_manifest() -> CacheManifest {
        CacheManifest {
            schema: CACHE_MANIFEST_SCHEMA.to_string(),
            checkpoint_id: 7,
            lineage_id: 3,
            compatibility_sha256: "a".repeat(64),
            input_identity: "0a0b".to_string(),
            tokens: vec![1, 2, 3, 4, 5, 6, 7, 8, 9],
            components: vec![
                CacheManifestComponent {
                    descriptor: descriptor_appended(),
                    position: CacheComponentPosition {
                        id: 1,
                        valid_rows: 9,
                    },
                    chunks: vec![
                        CachePayloadRef {
                            file_id: "1".repeat(32),
                            bytes: 64,
                            crc64: 0x1111,
                        },
                        CachePayloadRef {
                            file_id: "2".repeat(32),
                            bytes: 64,
                            crc64: 0x2222,
                        },
                    ],
                    tail: Some(CachePayloadRef {
                        file_id: "3".repeat(32),
                        bytes: 16,
                        crc64: 0x3333,
                    }),
                    private_state: None,
                },
                CacheManifestComponent {
                    descriptor: CacheComponentDescriptor {
                        id: 2,
                        layout_version: 1,
                        kind: CacheComponentKind::PrivateState,
                        row_bytes: 0,
                        rows_per_chunk: 0,
                        state_bytes: 32,
                    },
                    position: CacheComponentPosition {
                        id: 2,
                        valid_rows: 9,
                    },
                    chunks: Vec::new(),
                    tail: None,
                    private_state: Some(CachePayloadRef {
                        file_id: "4".repeat(32),
                        bytes: 32,
                        crc64: 0x4444,
                    }),
                },
            ],
            purpose: CacheCheckpointPurpose::Prompt,
            rank: 3,
        }
    }

    #[test]
    fn crc64_ecma182_matches_standard_check_value() {
        assert_eq!(cache_checksum64(b"123456789"), 0x6C40_DF5F_0B49_7347);
        let incremental = cache_checksum64_update(cache_checksum64(b"1234"), b"56789");
        assert_eq!(incremental, 0x6C40_DF5F_0B49_7347);
        assert_eq!(cache_checksum64(b""), 0);
    }

    #[test]
    fn component_and_capability_validation() {
        let capabilities = PromptCacheCapabilities {
            modes: vec![CacheMode::Ram, CacheMode::Disk],
            identity_scoped: true,
            capabilities: CacheCapabilities {
                continuation: true,
                persistent_encoding: true,
                shared_restore: false,
            },
            components: vec![descriptor_appended()],
        };
        capabilities
            .validate("supports.prompt_cache")
            .expect("valid capabilities");
        assert!(capabilities.supports_mode(CacheMode::Disk));

        let duplicate = PromptCacheCapabilities {
            modes: vec![CacheMode::Ram, CacheMode::Ram],
            ..capabilities.clone()
        };
        assert!(
            duplicate
                .validate("supports.prompt_cache")
                .expect_err("duplicate mode")
                .to_string()
                .contains("duplicates cache mode")
        );

        let unscoped_disk = PromptCacheCapabilities {
            identity_scoped: false,
            ..capabilities.clone()
        };
        assert!(
            unscoped_disk
                .validate("supports.prompt_cache")
                .expect_err("disk requires identity_scoped")
                .to_string()
                .contains("identity_scoped")
        );

        let empty = PromptCacheCapabilities::default();
        assert!(empty.validate("supports.prompt_cache").is_err());

        let bad_component = CacheComponentDescriptor {
            kind: CacheComponentKind::PrivateState,
            state_bytes: 0,
            ..descriptor_appended()
        };
        assert!(bad_component.validate("component").is_err());

        // Capabilities round-trip through serde (snake_case modes).
        let json = serde_json::to_string(&capabilities).expect("serialize");
        assert!(json.contains("\"modes\":[\"ram\",\"disk\"]"), "{json}");
        let back: PromptCacheCapabilities = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(back, capabilities);
    }

    #[test]
    fn retention_event_schema_is_content_free_and_bounded() {
        let mut event = CacheRetentionEvent {
            sequence: 1,
            action: CacheRetentionAction::Removed,
            reason: CacheRetentionReason::ByteCapacity,
            checkpoint_id: 9,
            boundary: 2048,
            purpose: CacheRetentionPurpose::History,
            rank: 1,
            last_used: 42,
            unique_bytes_freed: 1024,
            retained_records: 10,
            ledger_bytes: 4096,
            retained_payload_bytes: 2048,
        };
        event.validate().expect("event valid");
        let json = serde_json::to_string(&event).expect("event serializes");
        assert!(
            !json.contains("tokens"),
            "event must not carry prompt tokens: {json}"
        );
        assert!(json.contains("\"reason\":\"byte_capacity\""), "{json}");
        let round_trip: CacheRetentionEvent = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(round_trip, event);

        event.retained_records = CACHE_RETENTION_RECORD_LIMIT + 1;
        assert!(event.validate().is_err());

        assert_eq!(CacheRetentionPurpose::Retry.base_rank(), 0);
        assert_eq!(CacheRetentionPurpose::History.base_rank(), 1);
        assert_eq!(CacheRetentionPurpose::Continuation.base_rank(), 2);
        assert_eq!(CacheRetentionPurpose::BranchPoint.base_rank(), 3);
    }

    #[test]
    fn manifest_round_trip_and_checksum_validation() {
        let manifest = sample_manifest();
        manifest.validate().expect("sample valid");
        let encoded = encode_cache_manifest(&manifest).expect("encode");
        assert!(encoded.len() > CACHE_MANIFEST_CHECKSUM_BYTES);
        let decoded = decode_cache_manifest(&encoded).expect("decode");
        assert_eq!(decoded, manifest);

        // Flipped payload byte fails checksum.
        let mut corrupted = encoded.clone();
        corrupted[0] ^= 0xff;
        assert!(matches!(
            decode_cache_manifest(&corrupted),
            Err(CacheManifestError::ChecksumMismatch)
        ));

        // Flipped trailer byte fails checksum.
        let mut trailer_flipped = encoded.clone();
        *trailer_flipped.last_mut().expect("trailer byte") ^= 0x01;
        assert!(matches!(
            decode_cache_manifest(&trailer_flipped),
            Err(CacheManifestError::ChecksumMismatch)
        ));

        // Truncated and oversized inputs are rejected before parsing.
        assert!(matches!(
            decode_cache_manifest(&encoded[..CACHE_MANIFEST_CHECKSUM_BYTES]),
            Err(CacheManifestError::Truncated(_))
        ));
        let oversized = vec![0_u8; CACHE_MANIFEST_MAX_BYTES + 1];
        assert!(matches!(
            decode_cache_manifest(&oversized),
            Err(CacheManifestError::TooLarge(_))
        ));
    }

    #[test]
    fn manifest_rejects_bad_geometry_and_references() {
        let manifest = sample_manifest();

        let mut bad_schema = manifest.clone();
        bad_schema.schema = "strixd.cache-manifest.v0".to_string();
        assert!(bad_schema.validate().is_err());

        let mut wrong_chunks = manifest.clone();
        wrong_chunks.components[0].chunks.pop();
        assert!(wrong_chunks.validate().is_err());

        let mut duplicate_ref = manifest.clone();
        duplicate_ref.components[0].chunks[1].file_id =
            duplicate_ref.components[0].chunks[0].file_id.clone();
        assert!(duplicate_ref.validate().is_err());

        let mut missing_tail = manifest.clone();
        missing_tail.components[0].tail = None;
        assert!(missing_tail.validate().is_err());

        let mut unsorted = manifest.clone();
        unsorted.components.swap(0, 1);
        assert!(unsorted.validate().is_err());

        let mut bad_payload = manifest.clone();
        bad_payload.components[0].tail.as_mut().expect("tail").bytes = 15;
        assert!(bad_payload.validate().is_err());

        let mut wrong_private = manifest.clone();
        wrong_private.components[1]
            .private_state
            .as_mut()
            .expect("private")
            .bytes = 31;
        assert!(wrong_private.validate().is_err());
    }

    #[test]
    fn publish_is_no_replace_checksummed_and_cleans_temporary_files() {
        let manifest = sample_manifest();
        let encoded = encode_cache_manifest(&manifest).expect("encode");
        let dir = std::env::temp_dir().join(format!(
            "strixd-cache-manifest-test-{}-{}",
            std::process::id(),
            TEMP_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let file_name = "0123456789abcdef0123456789abcdef.manifest";
        let published = publish_cache_manifest(&dir, file_name, &encoded).expect("publish");
        assert_eq!(fs::read(&published).expect("read publish"), encoded);
        let leftovers: Vec<_> = fs::read_dir(&dir)
            .expect("read dir")
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| name.starts_with(".tmp-"))
            .collect();
        assert!(leftovers.is_empty(), "leftovers: {leftovers:?}");

        // Second publish must refuse and leave the original bytes untouched.
        let mut second = manifest.clone();
        second.checkpoint_id = 8;
        let second_bytes = encode_cache_manifest(&second).expect("encode second");
        assert!(matches!(
            publish_cache_manifest(&dir, file_name, &second_bytes),
            Err(CacheManifestError::AlreadyExists(_))
        ));
        assert_eq!(fs::read(&published).expect("read original"), encoded);

        // Invalid checksum is rejected before touching the filesystem.
        let mut corrupted = encoded.clone();
        corrupted[0] ^= 1;
        assert!(matches!(
            publish_cache_manifest(&dir, "second.manifest", &corrupted),
            Err(CacheManifestError::ChecksumMismatch)
        ));
        assert!(!dir.join("second.manifest").exists());

        // Unsafe destination names are refused.
        for name in ["", ".", "..", ".hidden", "../escape", "sub/file", "a b"] {
            assert!(
                matches!(
                    publish_cache_manifest(&dir, name, &encoded),
                    Err(CacheManifestError::InvalidName(_))
                ),
                "name {name:?} must be rejected"
            );
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn mb08_contract_docs_and_attribution_are_present() {
        let cache_doc = include_str!("../../../docs/cache-contracts.md");
        for needle in [
            "supports.prompt_cache",
            "--cache-disk",
            "--cache-disk-max-age",
            "--cache-events",
            "--cache-disk-staging-bytes",
            "no-replace",
            "fsync",
            "THIRD_PARTY_NOTICES.md",
            "235c2736e5a3eb2a1a9e14245f09733e7db81d3b3",
        ] {
            assert!(cache_doc.contains(needle), "cache doc missing {needle}");
        }
        let guard_doc = include_str!("../../../docs/strix-halo-memory-guard.md");
        for needle in [
            "MemFree - CmaFree",
            "order-9",
            "4 GiB",
            "gfx1151",
            "remap",
            "TLB",
            "host_memory_guard",
        ] {
            assert!(guard_doc.contains(needle), "guard doc missing {needle}");
        }
        let speculation_doc = include_str!("../../../docs/lossless-speculation.md");
        for needle in ["lossless", "ProposeSampled", "PlanDrafts", "live"] {
            assert!(
                speculation_doc
                    .to_lowercase()
                    .contains(&needle.to_lowercase()),
                "speculation doc missing {needle}"
            );
        }
        let npu_doc = include_str!("../../../docs/npu-heterogeneous-playbook.md");
        for needle in ["CPU + NPU", "XDNA 2", "amdxdna", "Q4", "checklist"] {
            assert!(npu_doc.contains(needle), "npu doc missing {needle}");
        }
        let notices = include_str!("../../../THIRD_PARTY_NOTICES.md");
        assert!(notices.contains("Copyright (c) 2026 gufo contributors"));
        assert!(notices.contains("MIT"));
        assert!(notices.contains("235c2736e5a3eb2a1a9e14245f09733e7db81d3b3"));
        let license = include_str!("../../../licenses/MBufo-MIT.txt");
        assert!(license.contains("Permission is hereby granted"));
        assert!(license.contains("Copyright (c) 2026 gufo contributors"));
    }

    #[test]
    fn sample_payload_helper_is_valid_hex_reference() {
        let p = payload("ab");
        assert_eq!(p.file_id.len(), 32);
        assert_eq!(p.bytes, 64);
    }
}
