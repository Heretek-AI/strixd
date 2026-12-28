//! Resumable HTTP / Hugging Face Hub downloader for the `Tier Store`.
//!
//! Downloads stream into a `.part` sibling of the destination and are
//! atomically renamed onto it once complete, so a partially written
//! destination file is never visible. An existing `.part` file resumes
//! via an HTTP `Range` request; progress is reported on a channel and,
//! when a [`Store`] draft is supplied, persisted to the `downloads`
//! table (state `downloading`, then `complete` or `failed` — a row is
//! never left claiming progress that did not happen). Before streaming,
//! the destination filesystem's free space is checked against the
//! remaining bytes (total minus any resumable prefix); unknown-length
//! streams are checked per chunk. Local write failures prune the
//! unusable `.part` fail-closed and persist the bytes actually left on
//! disk.

use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use futures_util::StreamExt;
use sha2::{Digest, Sha256};
use strixd_core::budget::{UPSTREAM_CONNECT_TIMEOUT, UPSTREAM_READ_IDLE};
use strixd_store::{DownloadRecord, Store};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::mpsc::UnboundedSender;

use crate::error::RuntimeError;
use crate::tier_store::part_path;

/// Linux `O_NOFOLLOW` (`0400000` octal, verified with
/// `python3 -c "import os; print(oct(os.O_NOFOLLOW))"`): opening a
/// symlink with this flag fails with `ELOOP` instead of following it.
/// Combined with an `lstat` pre-check of the `.part` path, this makes
/// the append/resume open refuse to write through a planted symlink.
const O_NOFOLLOW: i32 = 0o400_000;

/// One monotonic progress update for a download.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DownloadProgress {
    /// Bytes written to the `.part` file so far (including a resumed
    /// prefix).
    pub downloaded: u64,
    /// Total expected size when the server reported one.
    pub total: Option<u64>,
}

/// Remaining bytes required for a download: the declared total minus
/// any already-downloaded resumable prefix (`total - resume_from`),
/// saturating at zero.
#[must_use]
pub fn required_download_bytes(total_bytes: u64, resume_from: u64) -> u64 {
    total_bytes.saturating_sub(resume_from)
}

/// Fails closed when the destination filesystem has fewer free bytes
/// than the download still requires.
///
/// # Errors
///
/// Returns [`RuntimeError::InsufficientDisk`] when
/// `available_bytes < required_bytes`.
pub fn ensure_disk_space(available_bytes: u64, required_bytes: u64) -> Result<(), RuntimeError> {
    if available_bytes < required_bytes {
        Err(RuntimeError::InsufficientDisk {
            required_bytes,
            available_bytes,
        })
    } else {
        Ok(())
    }
}

/// Length of a resumable `.part` prefix for `url`: the file must be a
/// regular file (never a symlink) with a matching identity sidecar
/// (`<part>.meta`), mirroring [`load_resume_identity`]. Unknown or
/// mismatched prefixes count as zero because a download would truncate
/// and restart from byte zero.
#[must_use]
pub fn resumable_prefix_len(part: &Path, url: &str) -> u64 {
    match std::fs::symlink_metadata(part) {
        Ok(metadata) if metadata.is_file() => match meta_load(part) {
            Some(meta) if meta.url == url => metadata.len(),
            _ => 0,
        },
        _ => 0,
    }
}

/// Parent directory of a destination path (the filesystem whose free
/// space matters for writes).
fn destination_parent(path: &Path) -> &Path {
    path.parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
}

/// Process-wide registry of in-flight destination locks.
///
/// `Downloader` is `Clone` (cheap client handle), so per-instance
/// state cannot serialize concurrent downloads to the same `.part`
/// path — two clones racing on one destination could interleave
/// truncation, verification and rename. A static registry keyed by
/// the canonical destination path covers every clone in-process.
static DESTINATION_LOCKS: std::sync::OnceLock<
    std::sync::Mutex<std::collections::HashSet<PathBuf>>,
> = std::sync::OnceLock::new();

fn destination_locks() -> &'static std::sync::Mutex<std::collections::HashSet<PathBuf>> {
    DESTINATION_LOCKS.get_or_init(|| std::sync::Mutex::new(std::collections::HashSet::new()))
}

/// Exclusive ownership of one destination for the guard's lifetime.
struct DestinationGuard {
    key: PathBuf,
}

impl DestinationGuard {
    fn acquire(key: PathBuf) -> Result<Self, RuntimeError> {
        let mut locks = destination_locks()
            .lock()
            .map_err(|_| RuntimeError::InvalidUrl("destination lock poisoned".to_string()))?;
        if !locks.insert(key.clone()) {
            return Err(RuntimeError::DestinationBusy { path: key });
        }
        Ok(Self { key })
    }
}

impl Drop for DestinationGuard {
    fn drop(&mut self) {
        if let Ok(mut locks) = destination_locks().lock() {
            locks.remove(&self.key);
        }
    }
}

/// Source of free-space measurements on a destination filesystem.
///
/// Production uses [`fs4::available_space`] (a safe `statvfs` wrapper);
/// tests can inject a deterministic probe via
/// [`Downloader::with_space_probe`].
type AvailableSpaceFn = dyn Fn(&Path) -> std::io::Result<u64> + Send + Sync;

#[derive(Clone)]
struct SpaceProbe {
    override_fn: Option<Arc<AvailableSpaceFn>>,
}

impl fmt::Debug for SpaceProbe {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SpaceProbe")
            .field("overridden", &self.override_fn.is_some())
            .finish()
    }
}

impl SpaceProbe {
    const fn system() -> Self {
        Self { override_fn: None }
    }

    fn with_fn<F>(probe: F) -> Self
    where
        F: Fn(&Path) -> std::io::Result<u64> + Send + Sync + 'static,
    {
        Self {
            override_fn: Some(Arc::new(probe)),
        }
    }

    fn available(&self, path: &Path) -> Result<u64, RuntimeError> {
        match &self.override_fn {
            Some(probe) => probe(path).map_err(RuntimeError::Io),
            None => fs4::available_space(path).map_err(RuntimeError::Io),
        }
    }
}

/// HTTP downloader with an injectable [`reqwest::Client`] (tests inject
/// a plain client pointed at a loopback mock server).
#[derive(Debug, Clone)]
pub struct Downloader {
    client: reqwest::Client,
    space: SpaceProbe,
}

impl Default for Downloader {
    fn default() -> Self {
        // `with_default_client` is the fallible form; `Default` cannot
        // report the error, so it panics with the cause named (client
        // build failure is a host-configuration catastrophe, not data).
        Self::with_default_client().expect("failed to build default downloader client")
    }
}

/// Redirect policy: follow at most 10 redirects, and only to targets
/// that pass the scheme/host rules — `https` anywhere, or `http` only
/// on loopback hosts — AND never downgrade: once any previous hop used
/// `https`, every subsequent target must also be `https`. The target
/// decision is taken from the parsed URL (`host_str()` brackets IPv6
/// hosts, hence `[::1]` in the loopback check).
pub(crate) fn redirect_policy() -> reqwest::redirect::Policy {
    reqwest::redirect::Policy::custom(|attempt| {
        // Reqwest pushes the initial URL onto `previous` before the
        // first check, so `len() > 10` allows exactly 10 follows.
        if attempt.previous().len() > 10 {
            return attempt.error("too many redirects");
        }
        let url = attempt.url();
        let loopback = url.host_str().is_some_and(is_loopback_host);
        let was_https = attempt
            .previous()
            .iter()
            .any(|prev| prev.scheme() == "https");
        let allowed = url.scheme() == "https" || (url.scheme() == "http" && loopback && !was_https);
        if allowed {
            attempt.follow()
        } else {
            attempt.stop()
        }
    })
}

impl Downloader {
    /// Creates a downloader around an injected client.
    #[must_use]
    pub const fn new(client: reqwest::Client) -> Self {
        Self {
            client,
            space: SpaceProbe::system(),
        }
    }

    /// Creates a downloader around an injected client and free-space
    /// probe (deterministic disk-preflight tests).
    #[must_use]
    pub fn with_space_probe<F>(client: reqwest::Client, probe: F) -> Self
    where
        F: Fn(&Path) -> std::io::Result<u64> + Send + Sync + 'static,
    {
        Self {
            client,
            space: SpaceProbe::with_fn(probe),
        }
    }

    /// Free bytes available on the filesystem containing `path`.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError::Io`] when the filesystem statistics
    /// cannot be read.
    pub fn available_space(&self, path: &Path) -> Result<u64, RuntimeError> {
        self.space.available(path)
    }

    /// Probes the upstream source for its total byte size without
    /// downloading the body: `HEAD` first (`Content-Length`), then a
    /// `GET` with `Range: bytes=0-0` (which yields either a `206`
    /// `Content-Range` total or a `200` `Content-Length`). Returns
    /// `Ok(None)` when the server reports no length.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError::InvalidUrl`] for a disallowed URL and
    /// [`RuntimeError::Http`] when the probe request fails.
    pub async fn probe_total_bytes(&self, url: &str) -> Result<Option<u64>, RuntimeError> {
        let parsed = validate_download_url(url)?;
        if let Ok(response) = self.client.head(parsed.clone()).send().await
            && response.status().is_success()
            && let Some(length) = response.content_length()
        {
            return Ok(Some(length));
        }
        let response = self
            .client
            .get(parsed)
            .header(reqwest::header::RANGE, "bytes=0-0")
            .send()
            .await?;
        let status = response.status();
        if status == reqwest::StatusCode::PARTIAL_CONTENT
            && let Some((_, _, total)) = parse_content_range(response.headers())
        {
            return Ok(Some(total));
        }
        if status.is_success() {
            if let Some(length) = response.content_length() {
                return Ok(Some(length));
            }
            if let Some((_, _, total)) = parse_content_range(response.headers()) {
                return Ok(Some(total));
            }
        }
        Ok(None)
    }

    /// Creates a downloader with a default client: a 10-second connect
    /// timeout, a 30-second read (idle) timeout so a trickling stream
    /// cannot hang forever, no total request timeout (a multi-gigabyte
    /// stream must not be cut off by an overall deadline), and a
    /// redirect policy that only follows `https://` targets — or, from
    /// a loopback start, loopback `http://` targets — so a redirect
    /// can never downgrade to cleartext or reach a non-loopback host.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError::Http`] when the client cannot be built
    /// (for example, native TLS roots are unavailable) instead of
    /// silently falling back to a policy-free client.
    pub fn with_default_client() -> Result<Self, RuntimeError> {
        let client = reqwest::Client::builder()
            .connect_timeout(UPSTREAM_CONNECT_TIMEOUT)
            .read_timeout(UPSTREAM_READ_IDLE)
            .redirect(redirect_policy())
            .build()?;
        Ok(Self {
            client,
            space: SpaceProbe::system(),
        })
    }

    /// Downloads `url` to `dest`, resuming from an existing `.part`
    /// sibling when present.
    ///
    /// * Resume: if the `.part` file holds `n > 0` bytes, a
    ///   `Range: bytes=n-` header is sent. A `206` response appends; a
    ///   `200` response (server ignored the range) truncates and
    ///   restarts; a `416` response finalizes the `.part` file when it
    ///   is provably complete (matching `SHA-256`, or a `Content-Range`
    ///   total equal to the local size) and otherwise restarts once.
    /// * Only `https://` URLs are fetched, plus `http://` to loopback
    ///   hosts (`127.0.0.1`, `::1`, `localhost`) so tests can run a
    ///   local mock server. Anything else is [`RuntimeError::InvalidUrl`].
    /// * Before streaming, the destination filesystem must have free
    ///   space for `total - resumed_prefix` bytes
    ///   ([`RuntimeError::InsufficientDisk`] otherwise); when the total
    ///   is unknown, each chunk is checked before writing. A local
    ///   write error (e.g. `ENOSPC`) removes the `.part` file and its
    ///   identity sidecar and records the bytes still on disk (zero),
    ///   while transport errors keep the valid prefix for resume.
    /// * When `expected_sha256` is `Some`, the `.part` file is hashed
    ///   after streaming; a mismatch deletes the `.part` file and
    ///   returns [`RuntimeError::Sha256Mismatch`].
    /// * On success the `.part` file is atomically renamed onto `dest`
    ///   (same filesystem) and `dest` is returned.
    /// * When `store` is `Some((store, draft))`, the draft row is
    ///   inserted (or updated, for a resumed download reusing the same
    ///   id) in state `downloading`, updated per chunk, and finally
    ///   marked `complete` or `failed`.
    pub async fn download(
        &self,
        url: &str,
        dest: &Path,
        expected_sha256: Option<String>,
        progress: UnboundedSender<DownloadProgress>,
        store: Option<(&Store, DownloadRecord)>,
    ) -> Result<PathBuf, RuntimeError> {
        let store_ref: Option<&Store> = store.as_ref().map(|(store, _)| *store);
        let part = part_path(dest);
        if dest
            .file_name()
            .is_some_and(|name| name.to_string_lossy().ends_with(".part"))
        {
            return Err(RuntimeError::InvalidUrl(format!(
                "destination must not end in .part (staging suffix): {}",
                dest.display()
            )));
        }
        // Exclusive destination ownership BEFORE inspecting `.part`:
        // concurrent calls (including cloned Downloaders) to the same
        // destination fail fast instead of interleaving writes.
        let _guard = DestinationGuard::acquire(dest.to_path_buf())?;
        // Materialize the row first so validation failures below still
        // leave a truthful `failed` row instead of a stale draft. The
        // normalized expected digest is recorded up front (when it is
        // well-formed) so the row is truthful even on early failure.
        let normalized_early = normalize_expected_sha256(expected_sha256.clone(), url)
            .ok()
            .flatten();
        let mut record =
            prepare_record(store.as_ref(), url, dest, normalized_early.as_deref(), 0).await?;
        if let (Some(rec), Some(exp)) = (record.as_mut(), normalized_early.as_deref()) {
            rec.sha256 = Some(exp.to_string());
        }
        let outcome = self
            .run_download(
                url,
                dest,
                &part,
                expected_sha256,
                &progress,
                store_ref,
                &mut record,
            )
            .await;
        match outcome {
            Ok(finished) => Ok(finished),
            // Bytes already published at `dest`: do NOT apply the
            // pre-publication `failed` transition.
            Err(error @ RuntimeError::PublishPersistFailed { .. }) => Err(error),
            Err(error) => {
                // Preserve the record's already-persisted byte counts:
                // inner paths may have updated the row (including a
                // SHA-mismatch that deleted `.part`), and recomputing
                // from disk here would clobber truthful values.
                let (downloaded_now, total_now) = record.as_ref().map_or((0, None), |rec| {
                    (
                        u64::try_from(rec.downloaded_bytes).unwrap_or(0),
                        rec.total_bytes.and_then(|t| u64::try_from(t).ok()),
                    )
                });
                persist_state(store_ref, &mut record, downloaded_now, total_now, "failed").await;
                Err(error)
            }
        }
    }

    #[allow(clippy::too_many_arguments, unused_assignments)]
    async fn run_download(
        &self,
        url: &str,
        dest: &Path,
        part: &Path,
        expected_sha256: Option<String>,
        progress: &UnboundedSender<DownloadProgress>,
        store: Option<&Store>,
        record: &mut Option<DownloadRecord>,
    ) -> Result<PathBuf, RuntimeError> {
        let parsed = validate_download_url(url)?;
        let expected = normalize_expected_sha256(expected_sha256, url)?;
        if let (Some(rec), Some(exp)) = (record.as_mut(), expected.as_deref()) {
            rec.sha256 = Some(exp.to_string());
        }
        let mut downloaded = existing_part_len(part).await?;
        let mut resume_meta = load_resume_identity(part, url, &mut downloaded).await?;
        if let Some(rec) = record.as_mut() {
            rec.downloaded_bytes = i64::try_from(downloaded).unwrap_or(i64::MAX);
        }
        persist_state(store, record, downloaded, None, "downloading")
            .await
            .into_result()?;
        let total: Option<u64>;
        let mut restarted = false;
        loop {
            let request = build_download_request(
                &self.client,
                &parsed,
                url,
                downloaded,
                restarted,
                resume_meta.as_ref(),
            )?;
            let response = request.send().await?;
            let status = response.status();

            if status == reqwest::StatusCode::RANGE_NOT_SATISFIABLE {
                if handle_range_not_satisfiable(
                    response,
                    part,
                    dest,
                    downloaded,
                    expected.as_deref(),
                    restarted,
                    progress,
                    store,
                    record,
                )
                .await?
                {
                    return Ok(dest.to_path_buf());
                }
                restarted = true;
                downloaded = 0;
                continue;
            }

            let append = status == reqwest::StatusCode::PARTIAL_CONTENT;
            if status != reqwest::StatusCode::OK && !append {
                return Err(http_status_error(response));
            }
            // Validate the 206 slice BEFORE writing a single byte.
            let mut expected_slice: Option<u64> = None;
            let mut restarted_part_bytes = 0_u64;
            if append {
                let (slice_total, slice_len) = validate_partial_slice(&response, url, downloaded)?;
                total = Some(slice_total);
                expected_slice = Some(slice_len);
            } else {
                restarted_part_bytes = existing_part_allocated_bytes(part).await;
                downloaded = 0;
                total = response.content_length();
            }
            if let Err((error, on_disk)) = self
                .preflight_response_space(dest, part, total, downloaded, restarted_part_bytes)
                .await
            {
                persist_state(store, record, on_disk, total, "failed").await;
                return Err(error);
            }
            // Persist response identity for future resumes (a 200 to a
            // resume request restarts from zero via stream truncation).
            resume_meta = persist_response_identity(part, url, &response);
            let before = downloaded;
            downloaded = stream_response(
                response,
                part,
                append,
                downloaded,
                total,
                progress,
                store,
                record,
                &self.space,
            )
            .await?;
            let slice_gate = expected_slice.map(|slice_len| (before, slice_len));
            validate_streamed_length(part, url, slice_gate, downloaded, total, record).await?;
            break;
        }
        finalize_part(
            part,
            dest,
            expected.as_deref(),
            downloaded,
            total,
            progress,
            store,
            record,
        )
        .await?;
        Ok(dest.to_path_buf())
    }

    /// Disk-space preflight for one response before any byte is
    /// written. A 200 restart truncates the old `.part`, so its
    /// allocated blocks (`restarted_part_bytes`) join the effective
    /// free space; a 206 resume only needs the remaining slice.
    /// Returns the error together with the truthful on-disk byte
    /// count to persist on the failed row.
    async fn preflight_response_space(
        &self,
        dest: &Path,
        part: &Path,
        total: Option<u64>,
        downloaded: u64,
        restarted_part_bytes: u64,
    ) -> Result<(), (RuntimeError, u64)> {
        let Some(total_bytes) = total else {
            return Ok(());
        };
        let required = required_download_bytes(total_bytes, downloaded);
        if required == 0 {
            return Ok(());
        }
        let space_path = destination_parent(dest);
        let available = match self.space.available(space_path) {
            Ok(available) => available,
            Err(error) => {
                let on_disk = existing_part_len(part).await.unwrap_or(downloaded);
                return Err((error, on_disk));
            }
        };
        let effective_available = available.saturating_add(restarted_part_bytes);
        if let Err(error) = ensure_disk_space(effective_available, required) {
            let on_disk = existing_part_len(part).await.unwrap_or(downloaded);
            return Err((error, on_disk));
        }
        Ok(())
    }
}

/// Post-stream gates: a `206` slice must match its declared length
/// (rolling back rejected bytes), and any server-reported total must
/// equal the bytes actually on disk before finalization.
async fn validate_streamed_length(
    part: &Path,
    url: &str,
    slice_gate: Option<(u64, u64)>,
    downloaded: u64,
    total: Option<u64>,
    record: &mut Option<DownloadRecord>,
) -> Result<(), RuntimeError> {
    if let Some((before, slice_len)) = slice_gate {
        check_streamed_slice(part, url, before, downloaded, Some(slice_len), record).await?;
    }
    if let Some(expected_total) = total
        && downloaded != expected_total
    {
        return Err(RuntimeError::IncompleteDownload {
            url: url.to_string(),
            expected: expected_total,
            actual: downloaded,
        });
    }
    Ok(())
}

/// Validates a `206` response's slice against the resume offset and
/// returns the declared total. Rejects missing/malformed
/// `Content-Range`, a start that differs from the offset,
/// out-of-bounds end/total, and a `Content-Length` that disagrees
/// with the slice length — all before any byte is written.
fn validate_partial_slice(
    response: &reqwest::Response,
    url: &str,
    downloaded: u64,
) -> Result<(u64, u64), RuntimeError> {
    let invalid = |detail: String| RuntimeError::InvalidPartialContent {
        url: url.to_string(),
        detail,
    };
    let (start, end, total) = parse_content_range(response.headers())
        .ok_or_else(|| invalid("missing or malformed Content-Range header".to_string()))?;
    if start != downloaded {
        return Err(invalid(format!(
            "Content-Range starts at {start}, resume offset is {downloaded}"
        )));
    }
    if end < start || end >= total {
        return Err(invalid(format!(
            "Content-Range {start}-{end}/{total} is out of bounds"
        )));
    }
    let expected_slice = end - start + 1;
    if response
        .content_length()
        .is_some_and(|len| len != expected_slice)
    {
        return Err(invalid(format!(
            "Content-Length {:?} does not match slice length {expected_slice}",
            response.content_length()
        )));
    }
    Ok((total, expected_slice))
}

/// Builds one download request, adding `Range` (plus `If-Range` when
/// resume validators are held) for a resumed attempt.
fn build_download_request(
    client: &reqwest::Client,
    parsed: &reqwest::Url,
    url: &str,
    downloaded: u64,
    restarted: bool,
    resume_meta: Option<&PartMeta>,
) -> Result<reqwest::RequestBuilder, RuntimeError> {
    let mut request = client.get(parsed.clone());
    if downloaded > 0 && !restarted {
        let range = format!("bytes={downloaded}-");
        let value = reqwest::header::HeaderValue::from_str(&range)
            .map_err(|_| RuntimeError::InvalidUrl(url.to_string()))?;
        request = request.header(reqwest::header::RANGE, value);
        if let Some(meta) = resume_meta {
            let validator = meta.etag.as_ref().or(meta.last_modified.as_ref());
            if let Some(validator) = validator
                && let Ok(header) = reqwest::header::HeaderValue::from_str(validator)
            {
                request = request.header(reqwest::header::IF_RANGE, header);
            }
        }
    }
    Ok(request)
}

/// Post-stream slice gate: bytes actually streamed must equal the
/// declared slice length (catches chunked responses with no
/// `Content-Length`). On mismatch, roll back ONLY the rejected
/// response's bytes (truncate to the pre-response offset) so a retry
/// cannot publish them; ordinary transport failures never reach here
/// and keep the valid prefix.
async fn check_streamed_slice(
    part: &Path,
    url: &str,
    before: u64,
    downloaded: u64,
    expected_slice: Option<u64>,
    record: &mut Option<DownloadRecord>,
) -> Result<(), RuntimeError> {
    let Some(slice_len) = expected_slice else {
        return Ok(());
    };
    if downloaded - before == slice_len {
        return Ok(());
    }
    truncate_part_to(part, before).await?;
    if let Some(rec) = record.as_mut() {
        rec.downloaded_bytes = i64::try_from(before).unwrap_or(i64::MAX);
    }
    Err(RuntimeError::InvalidPartialContent {
        url: url.to_string(),
        detail: format!(
            "streamed {} bytes, declared slice is {slice_len} bytes",
            downloaded - before
        ),
    })
}

/// Persists the response validators (`ETag`/`Last-Modified`, when
/// sent) beside `.part` for future `If-Range` resumes; returns the
/// stored identity on success.
fn persist_response_identity(
    part: &Path,
    url: &str,
    response: &reqwest::Response,
) -> Option<PartMeta> {
    let (etag, last_modified) = response_validators(response);
    let meta = PartMeta {
        url: url.to_string(),
        etag,
        last_modified,
    };
    meta_store(part, &meta).ok().map(|()| meta)
}

/// Loads the resume identity for an existing `.part` prefix: only a
/// sidecar whose URL matches may be appended to (validators then go
/// out as `If-Range`, or the expected `SHA-256` gates finalize).
/// Unknown identity truncates the prefix and restarts clean.
async fn load_resume_identity(
    part: &Path,
    url: &str,
    downloaded: &mut u64,
) -> Result<Option<PartMeta>, RuntimeError> {
    if *downloaded == 0 {
        return Ok(None);
    }
    match meta_load(part) {
        Some(meta) if meta.url == url => Ok(Some(meta)),
        _ => {
            truncate_part(part).await?;
            meta_remove(part);
            *downloaded = 0;
            Ok(None)
        }
    }
}

/// Handles a `416 Range Not Satisfiable` response. Returns `true` when
/// the local `.part` was provably complete (matching `SHA-256`) and has
/// been finalized; `false` when the caller should restart the download
/// from offset zero. Only a matching `SHA-256` proves completeness — a
/// server-asserted length alone proves nothing about identity.
#[allow(clippy::too_many_arguments)]
async fn handle_range_not_satisfiable(
    response: reqwest::Response,
    part: &Path,
    dest: &Path,
    downloaded: u64,
    expected: Option<&str>,
    restarted: bool,
    progress: &UnboundedSender<DownloadProgress>,
    store: Option<&Store>,
    record: &mut Option<DownloadRecord>,
) -> Result<bool, RuntimeError> {
    let complete = downloaded > 0
        && matches!(expected, Some(exp) if sha256_hex(part).await.is_ok_and(|actual| actual.eq_ignore_ascii_case(exp)));
    if complete {
        finalize_part(
            part,
            dest,
            expected,
            downloaded,
            content_range_total(&response),
            progress,
            store,
            record,
        )
        .await?;
        return Ok(true);
    }
    if restarted {
        return Err(http_status_error(response));
    }
    truncate_part(part).await?;
    meta_remove(part);
    if let Some(rec) = record.as_mut() {
        rec.total_bytes = None;
        rec.downloaded_bytes = 0;
    }
    persist_state(store, record, 0, None, "downloading")
        .await
        .into_result()?;
    Ok(false)
}

/// Inserts (or, for a reused draft id, updates) the download row in
/// state `downloading` and returns the working record.
async fn prepare_record(
    store: Option<&(&Store, DownloadRecord)>,
    url: &str,
    dest: &Path,
    expected: Option<&str>,
    downloaded: u64,
) -> Result<Option<DownloadRecord>, RuntimeError> {
    let Some((store, draft)) = store else {
        return Ok(None);
    };
    let mut record = (*draft).clone();
    if record.source.is_empty() {
        record.source = url.to_string();
    }
    record.dest_path = dest.display().to_string();
    if let Some(expected) = expected {
        record.sha256 = Some(expected.to_string());
    }
    record.state = "downloading".to_string();
    record.downloaded_bytes = i64::try_from(downloaded).unwrap_or(i64::MAX);
    if record.created_at == 0 {
        record.created_at = now_unix_ms();
    }
    record.updated_at = now_unix_ms();
    match store.get_download(&record.id).await? {
        Some(_) => {
            store.update_download(&record).await?;
        }
        None => {
            store.insert_download(&record).await?;
        }
    }
    Ok(Some(record))
}

/// Classification of a stream failure: transport/read errors keep the
/// valid `.part` prefix for resume; local write errors prune the
/// unusable partial fail-closed.
#[derive(Debug)]
enum StreamFailure {
    Transport(RuntimeError),
    LocalWrite(RuntimeError),
}

/// Streams a response body into the `.part` file (appending for a
/// resumed `206`, truncating for a fresh or restarted `200`), sending
/// progress and persisting per chunk. Any failure marks the store row
/// `failed` before the error is returned. The `.part` file is kept on
/// transport/read failures so a later attempt can resume; a local
/// write failure (e.g. `ENOSPC`) discards the partial and records the
/// bytes actually left on disk.
#[allow(clippy::too_many_arguments)]
async fn stream_response(
    response: reqwest::Response,
    part: &Path,
    append: bool,
    downloaded: u64,
    total: Option<u64>,
    progress: &UnboundedSender<DownloadProgress>,
    store: Option<&Store>,
    record: &mut Option<DownloadRecord>,
    space: &SpaceProbe,
) -> Result<u64, RuntimeError> {
    let _ = progress.send(DownloadProgress { downloaded, total });
    let mut file = match open_part(part, append).await {
        Ok(file) => file,
        Err(error) => {
            persist_state(store, record, downloaded, total, "failed").await;
            return Err(error);
        }
    };
    let mut context = StreamContext {
        part,
        total,
        progress,
        store,
        record,
        space,
    };
    context
        .stream_response_with_writer(&mut file, response, downloaded)
        .await
}

/// Invariant streaming context for one response: destination `.part`
/// path, declared total, progress sink, store row, and free-space
/// probe. Grouped so the streaming helpers stay within argument limits
/// without lint exemptions.
struct StreamContext<'a> {
    part: &'a Path,
    total: Option<u64>,
    progress: &'a UnboundedSender<DownloadProgress>,
    store: Option<&'a Store>,
    record: &'a mut Option<DownloadRecord>,
    space: &'a SpaceProbe,
}

impl StreamContext<'_> {
    async fn stream_response_with_writer<W: tokio::io::AsyncWrite + Unpin>(
        &mut self,
        file: &mut W,
        response: reqwest::Response,
        downloaded: u64,
    ) -> Result<u64, RuntimeError> {
        let mut committed = downloaded;
        let parent = destination_parent(self.part);
        let outcome = self
            .stream_chunks(file, response, parent, &mut committed)
            .await;
        match outcome {
            Ok(()) => Ok(committed),
            Err(StreamFailure::Transport(error)) => {
                persist_state(self.store, self.record, committed, self.total, "failed").await;
                Err(error)
            }
            Err(StreamFailure::LocalWrite(error)) => {
                // Fail closed on a local write failure: remove the unusable
                // `.part` (and its identity sidecar) so the filesystem is
                // not left full, and record only bytes still on disk.
                let remaining = discard_unusable_part(self.part).await;
                persist_state(self.store, self.record, remaining, self.total, "failed").await;
                Err(error)
            }
        }
    }

    async fn stream_chunks<W: tokio::io::AsyncWrite + Unpin>(
        &mut self,
        file: &mut W,
        response: reqwest::Response,
        parent: &Path,
        committed: &mut u64,
    ) -> Result<(), StreamFailure> {
        let mut stream = response.bytes_stream();
        while let Some(chunk) = stream.next().await {
            let bytes = chunk.map_err(|error| StreamFailure::Transport(error.into()))?;
            let length = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
            if self.total.is_none() {
                // Unknown total: fail closed before writing a chunk that
                // free space cannot hold.
                let available = self
                    .space
                    .available(parent)
                    .map_err(StreamFailure::LocalWrite)?;
                ensure_disk_space(available, length).map_err(StreamFailure::LocalWrite)?;
            }
            write_chunk(file, &bytes)
                .await
                .map_err(|error| StreamFailure::LocalWrite(error.into()))?;
            *committed = committed.saturating_add(length);
            let _ = self.progress.send(DownloadProgress {
                downloaded: *committed,
                total: self.total,
            });
            persist_state(
                self.store,
                self.record,
                *committed,
                self.total,
                "downloading",
            )
            .await
            .into_result()
            .map_err(StreamFailure::Transport)?;
        }
        file.flush()
            .await
            .map_err(|error| StreamFailure::LocalWrite(error.into()))?;
        Ok(())
    }
}

/// Writes one chunk and waits for the blocking write to complete
/// (`flush` drains `tokio::fs::File`'s background write and surfaces
/// deferred `ENOSPC`/I/O errors). Bytes are counted only after this
/// returns `Ok`, so progress never over-reports persisted data.
async fn write_chunk<W: tokio::io::AsyncWrite + Unpin>(
    file: &mut W,
    bytes: &[u8],
) -> std::io::Result<()> {
    file.write_all(bytes).await?;
    file.flush().await
}

/// Removes (or zeroes) an unusable `.part` after a local write error
/// and returns the bytes still persisted on disk.
async fn discard_unusable_part(part: &Path) -> u64 {
    meta_remove(part);
    match tokio::fs::remove_file(part).await {
        Ok(()) => 0,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => 0,
        Err(_) => {
            if truncate_part(part).await.is_ok() {
                0
            } else {
                existing_part_len(part).await.unwrap_or(0)
            }
        }
    }
}

/// Builds an `hf://owner/repo/path[@revision]` Hub source into its
/// `https://huggingface.co/{owner}/{repo}/resolve/{revision}/{path}`
/// resolve URL. The revision defaults to `main`.
///
/// Strict validation (mirroring `strixd-core` `is_valid_revision` and
/// the `Tier Store` segment rules, since the sibling schema rejects
/// all of these too): backslashes, `?`/`#`, and percent-escapes that
/// decode to `/`, `\`, `..`, `.`, or control characters are rejected
/// in every segment, so URL normalization can never collapse the
/// `resolve/{revision}/` prefix away. The revision (after the **last**
/// `@`) must satisfy the full Hub revision grammar.
pub fn hf_resolve_url(source: &str) -> Result<String, RuntimeError> {
    let invalid = || RuntimeError::InvalidUrl(source.to_string());
    let rest = source.strip_prefix("hf://").ok_or_else(invalid)?;
    if rest.is_empty()
        || rest.starts_with('/')
        || rest.contains('\\')
        || rest.contains(['?', '#'])
        || rest.chars().any(|ch| ch.is_whitespace() || ch.is_control())
    {
        return Err(invalid());
    }
    let (before_revision, revision) = match rest.rsplit_once('@') {
        Some((before, revision)) => (before, revision),
        None => (rest, "main"),
    };
    if !is_valid_hub_revision(revision) {
        return Err(invalid());
    }
    let mut segments = before_revision.split('/');
    let owner = segments.next().ok_or_else(invalid)?;
    let repo = segments.next().ok_or_else(invalid)?;
    if !is_safe_path_segment(owner) || !is_safe_path_segment(repo) {
        return Err(invalid());
    }
    let path_segments: Vec<&str> = segments.collect();
    if path_segments.is_empty()
        || path_segments
            .iter()
            .any(|segment| !is_safe_path_segment(segment))
    {
        return Err(invalid());
    }
    Ok(format!(
        "https://huggingface.co/{owner}/{repo}/resolve/{}/{}",
        percent_encode_segment(revision),
        path_segments.join("/")
    ))
}

/// Whether one `hf://` path segment is safe to embed in a Hub resolve
/// URL: non-empty, not `.`/`..` raw or percent-decoded, contains no
/// decoded `/`, `\`, `NUL`, or control characters, no `@`, and only
/// `[A-Za-z0-9._-]` plus `%XX` escapes that decode into that set.
fn is_safe_path_segment(segment: &str) -> bool {
    if segment.is_empty()
        || segment == "."
        || segment == ".."
        || segment.contains('@')
        || !segment.is_ascii()
        || segment
            .chars()
            .any(|ch| ch.is_whitespace() || ch.is_control())
    {
        return false;
    }
    // Percent-decoded form must also be a plain safe segment (this is
    // what stops %2e%2e, %2f, %5c normalization escapes).
    let Some(decoded) = percent_decode(segment) else {
        return false;
    };
    !decoded.is_empty()
        && decoded != "."
        && decoded != ".."
        && !decoded.contains('/')
        && !decoded.contains('\\')
        && !decoded.contains('\0')
        && !decoded.contains('@')
        && decoded
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-'))
}

/// Full Hub revision grammar, mirroring `strixd-core`
/// `is_valid_revision` / `$defs/revision`: ASCII slash-separated
/// components starting alphanumeric, continuing `[A-Za-z0-9._-]`,
/// rejecting `..`, trailing `.`, trailing `.lock`, whitespace,
/// control, and non-ASCII characters.
fn is_valid_hub_revision(value: &str) -> bool {
    if value.is_empty()
        || value.contains("..")
        || value.ends_with('.')
        || value.as_bytes().ends_with(b".lock")
        || !value.is_ascii()
        || value
            .chars()
            .any(|ch| ch.is_whitespace() || u32::from(ch) < 32 || u32::from(ch) == 127)
    {
        return false;
    }
    value.split('/').all(|component| {
        let mut bytes = component.bytes();
        matches!(bytes.next(), Some(byte) if byte.is_ascii_alphanumeric())
            && bytes.all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
    })
}

/// Percent-encodes a whole string as ONE URL path segment (the
/// `huggingface_hub` `quote(revision, safe="")` behavior): `/` in a
/// slash-separated revision becomes `%2F`, keeping the revision a
/// single segment of `/resolve/{revision}/`.
fn percent_encode_segment(value: &str) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-') {
            out.push(byte as char);
        } else {
            let _ = write!(out, "%{byte:02X}");
        }
    }
    out
}

/// Percent-decodes one path segment (`%XX` hex; `+` stays literal).
/// Returns `None` on malformed escapes or invalid `UTF-8`.
fn percent_decode(value: &str) -> Option<String> {
    let bytes = value.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            let high = *bytes.get(index + 1)?;
            let low = *bytes.get(index + 2)?;
            out.push((hex_value(high)? << 4) | hex_value(low)?);
            index += 3;
        } else {
            out.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(out).ok()
}

const fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// Path of the resume-identity sidecar for a `.part` file
/// (`<dest>.part.meta`): stores the source URL plus the response
/// validators (`ETag`/`Last-Modified`, when the server sent any) so a
/// later resume can send `If-Range` and prove the prefix still
/// belongs to the same representation.
fn meta_path(part: &Path) -> PathBuf {
    let mut os = part.as_os_str().to_os_string();
    os.push(".meta");
    PathBuf::from(os)
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PartMeta {
    url: String,
    etag: Option<String>,
    last_modified: Option<String>,
}

fn meta_load(part: &Path) -> Option<PartMeta> {
    let raw = std::fs::read_to_string(meta_path(part)).ok()?;
    let mut url = None;
    let mut etag = None;
    let mut last_modified = None;
    for line in raw.lines() {
        if let Some(value) = line.strip_prefix("url=") {
            url = Some(value.to_string());
        } else if let Some(value) = line.strip_prefix("etag=") {
            etag = Some(value.to_string());
        } else if let Some(value) = line.strip_prefix("last-modified=") {
            last_modified = Some(value.to_string());
        }
    }
    url.map(|url| PartMeta {
        url,
        etag,
        last_modified,
    })
}

fn meta_store(part: &Path, meta: &PartMeta) -> Result<(), RuntimeError> {
    use std::fmt::Write as _;
    use std::io::Write as _;
    let mut body = format!("url={}\n", meta.url);
    if let Some(etag) = &meta.etag {
        let _ = writeln!(body, "etag={etag}");
    }
    if let Some(last_modified) = &meta.last_modified {
        let _ = writeln!(body, "last-modified={last_modified}");
    }
    // O_NOFOLLOW: refuse to write identity through a planted symlink.
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(O_NOFOLLOW);
    }
    let mut file = options.open(meta_path(part))?;
    file.write_all(body.as_bytes())?;
    Ok(())
}

fn meta_remove(part: &Path) {
    let _ = std::fs::remove_file(meta_path(part));
}

fn response_validators(response: &reqwest::Response) -> (Option<String>, Option<String>) {
    let get = |name: &str| {
        response
            .headers()
            .get(name)
            .and_then(|value| value.to_str().ok())
            .map(str::to_string)
    };
    (
        get(reqwest::header::ETAG.as_str()),
        get(reqwest::header::LAST_MODIFIED.as_str()),
    )
}

/// Validates a download URL: `https://` with a non-empty host (mirroring
/// the `strixd-core` HTTPS check), or `http://` only for the loopback
/// hosts `127.0.0.1`, `::1`, and `localhost` (mock test servers).
///
/// The decision is taken ONLY from the parsed [`reqwest::Url`] (WHATWG
/// semantics: `\` is a path delimiter for special schemes, so manual
/// authority splitting can disagree with the parser and be bypassed —
/// e.g. `http://127.0.0.2\@127.0.0.1/…`). Backslashes and userinfo are
/// rejected outright, and the parsed host/scheme are re-checked.
pub(crate) fn validate_download_url(url: &str) -> Result<reqwest::Url, RuntimeError> {
    let invalid = || RuntimeError::InvalidUrl(url.to_string());
    if url.is_empty()
        || url.contains('\\')
        || url.chars().any(|ch| ch.is_whitespace() || ch.is_control())
    {
        return Err(invalid());
    }
    // Reject an empty authority (`https:///…`) before WHATWG parsing
    // normalizes it into a host (`https://model.gguf/`).
    let after_scheme = url
        .split_once("://")
        .map(|(_, rest)| rest)
        .ok_or_else(invalid)?;
    if after_scheme.is_empty() || after_scheme.starts_with(['/', '?', '#']) {
        return Err(invalid());
    }
    let parsed = reqwest::Url::parse(url).map_err(|_| invalid())?;
    if parsed.username() != "" || parsed.password().is_some() {
        return Err(invalid());
    }
    let host = parsed.host_str().ok_or_else(invalid)?;
    if host.is_empty() {
        return Err(invalid());
    }
    let loopback = is_loopback_host(host);
    let allowed = parsed.scheme() == "https" || (parsed.scheme() == "http" && loopback);
    if !allowed {
        return Err(invalid());
    }
    Ok(parsed)
}

/// Whether `host` (in `url`-crate `host_str()` form, where IPv6 hosts
/// keep their brackets, e.g. `[::1]`) names a loopback host.
fn is_loopback_host(host: &str) -> bool {
    matches!(
        host.to_ascii_lowercase().as_str(),
        "127.0.0.1" | "::1" | "[::1]" | "localhost"
    )
}

fn normalize_expected_sha256(
    expected_sha256: Option<String>,
    url: &str,
) -> Result<Option<String>, RuntimeError> {
    match expected_sha256 {
        None => Ok(None),
        Some(value) => {
            let trimmed = value.trim();
            if trimmed.len() == 64 && trimmed.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                Ok(Some(trimmed.to_ascii_lowercase()))
            } else {
                Err(RuntimeError::InvalidUrl(format!(
                    "expected SHA-256 for {url} must be 64 hex characters"
                )))
            }
        }
    }
}

/// Size of an existing `.part` file, rejecting symlinks and non-files.
/// Uses `symlink_metadata` (never `exists()`): `NotFound` means a fresh
/// download at offset zero.
async fn existing_part_len(part: &Path) -> Result<u64, RuntimeError> {
    match tokio::fs::symlink_metadata(part).await {
        Ok(metadata) if metadata.file_type().is_symlink() => Err(RuntimeError::SymlinkRejected {
            path: part.to_path_buf(),
        }),
        Ok(metadata) if metadata.is_file() => Ok(metadata.len()),
        Ok(_) => Err(RuntimeError::PathEscape {
            path: part.to_path_buf(),
        }),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(0),
        Err(error) => Err(error.into()),
    }
}

/// Bytes actually allocated to an existing `.part` file (what a 200
/// restart's truncation can reclaim; sparse files reclaim less than
/// their apparent length, so free-space math never overestimates).
async fn existing_part_allocated_bytes(part: &Path) -> u64 {
    match tokio::fs::symlink_metadata(part).await {
        Ok(metadata) if metadata.is_file() => metadata_allocated_bytes(&metadata),
        _ => 0,
    }
}

#[cfg(unix)]
fn metadata_allocated_bytes(metadata: &std::fs::Metadata) -> u64 {
    use std::os::unix::fs::MetadataExt;
    metadata.blocks().saturating_mul(512)
}

#[cfg(not(unix))]
fn metadata_allocated_bytes(metadata: &std::fs::Metadata) -> u64 {
    metadata.len()
}

/// Opens the `.part` file for writing with `O_NOFOLLOW`: append mode
/// resumes after the existing prefix; otherwise the file is truncated
/// for a clean restart. An `ELOOP` from the kernel means a symlink was
/// planted at the `.part` path and is reported as
/// [`RuntimeError::SymlinkRejected`].
async fn open_part(path: &Path, append: bool) -> Result<tokio::fs::File, RuntimeError> {
    let mut options = tokio::fs::OpenOptions::new();
    options.write(true).create(true);
    #[cfg(unix)]
    options.custom_flags(O_NOFOLLOW);
    if append {
        options.append(true);
    } else {
        options.truncate(true);
    }
    match options.open(path).await {
        Ok(file) => Ok(file),
        Err(error) if error.raw_os_error() == Some(40) => Err(RuntimeError::SymlinkRejected {
            path: path.to_path_buf(),
        }),
        Err(error) => Err(error.into()),
    }
}

async fn truncate_part(path: &Path) -> Result<(), RuntimeError> {
    let file = open_part(path, false).await?;
    drop(file);
    Ok(())
}

/// Truncates `.part` back to `len` bytes (rejected-slice rollback),
/// refusing to follow a symlink swapped in at the path.
async fn truncate_part_to(path: &Path, len: u64) -> Result<(), RuntimeError> {
    let file = open_part(path, true).await?;
    file.set_len(len).await?;
    Ok(())
}

/// Lowercase hex encoding (`sha2 0.11` digests no longer implement
/// `LowerHex` directly).
pub(crate) fn to_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(HEX[usize::from(byte >> 4)] as char);
        out.push(HEX[usize::from(byte & 0x0f)] as char);
    }
    out
}

/// Streams the `.part` file through `SHA-256` and returns the lowercase
/// hex digest. Opened with `O_NOFOLLOW` (matching `open_part`) so a
/// symlink swapped in after streaming hashes as an error, never as the
/// outside file's contents.
pub(crate) async fn sha256_hex(path: &Path) -> Result<String, RuntimeError> {
    let mut options = tokio::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    options.custom_flags(O_NOFOLLOW);
    let mut file = options.open(path).await?;
    let mut hasher = Sha256::new();
    let mut buffer = [0_u8; 8192];
    loop {
        let read = file.read(&mut buffer).await?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(to_hex(&hasher.finalize()))
}

/// Parses the total from a response's `Content-Range` header.
fn content_range_total(response: &reqwest::Response) -> Option<u64> {
    parse_content_range(response.headers()).map(|(_, _, total)| total)
}

/// Parses a `Content-Range` header (`bytes 10-19/100`) into
/// `(start, end_inclusive, total)`; a `*` range start (the `416` form
/// `bytes */100`) yields `(u64::MAX, 0, total)` so callers can still
/// read the total; a `*` total yields `None`.
fn parse_content_range(headers: &reqwest::header::HeaderMap) -> Option<(u64, u64, u64)> {
    let value = headers.get(reqwest::header::CONTENT_RANGE)?.to_str().ok()?;
    let rest = value.strip_prefix("bytes ")?;
    let (range, total) = rest.rsplit_once('/')?;
    let total: u64 = total.trim().parse().ok()?;
    if range.trim() == "*" {
        return Some((u64::MAX, 0, total));
    }
    let (start, end) = range.split_once('-')?;
    Some((start.trim().parse().ok()?, end.trim().parse().ok()?, total))
}

/// Converts a non-success response into a [`RuntimeError`], preferring
/// the `reqwest` status error.
fn http_status_error(response: reqwest::Response) -> RuntimeError {
    let status = response.status();
    match response.error_for_status() {
        Err(error) => error.into(),
        Ok(_) => std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("unexpected HTTP status {status}"),
        )
        .into(),
    }
}

/// Verifies (when expected), atomically renames `.part` onto `dest`,
/// sends the final progress update, and marks the store row complete.
/// Every failure path marks the row `failed` first; a `SHA-256`
/// mismatch also deletes the `.part` file.
#[allow(clippy::too_many_arguments)]
async fn finalize_part(
    part: &Path,
    dest: &Path,
    expected: Option<&str>,
    downloaded: u64,
    total: Option<u64>,
    progress: &UnboundedSender<DownloadProgress>,
    store: Option<&Store>,
    record: &mut Option<DownloadRecord>,
) -> Result<bool, RuntimeError> {
    // Returns `true` once bytes are published at `dest` (renamed);
    // a persistence failure AFTER publication is reported as
    // PublishPersistFailed so callers never mark a published file
    // `failed`.
    match tokio::fs::symlink_metadata(dest).await {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            persist_state(store, record, downloaded, total, "failed").await;
            return Err(RuntimeError::SymlinkRejected {
                path: dest.to_path_buf(),
            });
        }
        Ok(metadata) if metadata.is_dir() => {
            persist_state(store, record, downloaded, total, "failed").await;
            return Err(RuntimeError::PathEscape {
                path: dest.to_path_buf(),
            });
        }
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            persist_state(store, record, downloaded, total, "failed").await;
            return Err(error.into());
        }
    }
    if let Some(expected) = expected {
        let actual = match sha256_hex(part).await {
            Ok(actual) => actual,
            Err(error) => {
                persist_state(store, record, downloaded, total, "failed").await;
                return Err(error);
            }
        };
        if !actual.eq_ignore_ascii_case(expected) {
            let _ = tokio::fs::remove_file(part).await;
            meta_remove(part);
            persist_state(store, record, downloaded, total, "failed").await;
            return Err(RuntimeError::Sha256Mismatch {
                expected: expected.to_string(),
                actual,
            });
        }
    }
    if let Err(error) = tokio::fs::rename(part, dest).await {
        persist_state(store, record, downloaded, total, "failed").await;
        return Err(error.into());
    }
    let _ = progress.send(DownloadProgress { downloaded, total });
    if let Err(error) = persist_state(store, record, downloaded, total, "complete")
        .await
        .into_result()
    {
        // Bytes ARE published; only the completion row failed. Surface
        // that distinctly instead of letting the caller mark `failed`.
        meta_remove(part);
        return Err(RuntimeError::PublishPersistFailed {
            detail: error.to_string(),
        });
    }
    meta_remove(part);
    Ok(true)
}

/// Outcome of a best-effort store update that can also be propagated.
struct PersistOutcome(Result<(), RuntimeError>);

impl PersistOutcome {
    /// Discards the result (used for `failed`-state marking, where the
    /// original download error is what matters).
    fn into_result(self) -> Result<(), RuntimeError> {
        self.0
    }
}

/// Refreshes the store row for `record` with the current byte counts.
/// Errors are returned inside the outcome so callers can either
/// propagate them as the download error or ignore them when marking a
/// row `failed` after some other failure already happened.
async fn persist_state(
    store: Option<&Store>,
    record: &mut Option<DownloadRecord>,
    downloaded: u64,
    total: Option<u64>,
    state: &str,
) -> PersistOutcome {
    if let (Some(store), Some(record)) = (store, record.as_mut()) {
        record.downloaded_bytes = i64::try_from(downloaded).unwrap_or(i64::MAX);
        record.total_bytes = total.map(|t| i64::try_from(t).unwrap_or(i64::MAX));
        record.state = state.to_string();
        record.updated_at = now_unix_ms();
        match store.update_download(record).await {
            Ok(_) => PersistOutcome(Ok(())),
            Err(error) => PersistOutcome(Err(error.into())),
        }
    } else {
        PersistOutcome(Ok(()))
    }
}

fn now_unix_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| {
            i64::try_from(duration.as_millis()).unwrap_or(i64::MAX)
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Arc, Mutex};

    use strixd_core::{ArtifactTier, RecipeArtifact, TierStore};
    use tokio::net::TcpListener;
    use tokio::sync::mpsc::{UnboundedReceiver, unbounded_channel};

    use crate::tier_store::TierStoreManager;

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    fn temp_root(tag: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |duration| duration.as_nanos());
        let count = COUNTER.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!(
            "strixd-runtime-download-{tag}-{}-{nanos}-{count}",
            std::process::id()
        ))
    }

    const CONTENT: &[u8] = b"strixd tier store payload 0123456789 abcdefghij";

    fn sha256_of(bytes: &[u8]) -> String {
        let mut hasher = Sha256::new();
        hasher.update(bytes);
        to_hex(&hasher.finalize())
    }

    fn draft(id: &str, source: &str, dest: &Path, sha256: Option<String>) -> DownloadRecord {
        DownloadRecord {
            id: id.to_string(),
            recipe_id: Some("recipe-1".to_string()),
            source: source.to_string(),
            dest_path: dest.display().to_string(),
            total_bytes: None,
            downloaded_bytes: 0,
            sha256,
            state: "pending".to_string(),
            created_at: 1_700_000_000_000,
            updated_at: 1_700_000_000_000,
        }
    }

    fn drain(receiver: &mut UnboundedReceiver<DownloadProgress>) -> Vec<DownloadProgress> {
        let mut values = Vec::new();
        while let Ok(update) = receiver.try_recv() {
            values.push(update);
        }
        values
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum RangeMode {
        Honor,
        Ignore,
        /// Always answers 206 with the full body and start=0, even when
        /// a resume offset was requested (reviewer probe A).
        WrongSlice,
        /// Answers 206 with a correct range header but a short body
        /// (reviewer probe F).
        ShortBody,
        /// Always redirects to a non-allowlisted loopback host.
        RedirectAway,
    }

    struct MockServer {
        url: String,
        seen_ranges: Arc<Mutex<Vec<Option<String>>>>,
        handle: tokio::task::JoinHandle<()>,
    }

    impl MockServer {
        fn stop(self) {
            self.handle.abort();
        }

        fn ranges(&self) -> Vec<Option<String>> {
            self.seen_ranges.lock().expect("ranges lock").clone()
        }
    }

    fn parse_range_header(request: &str) -> Option<String> {
        for line in request.lines() {
            let Some((name, value)) = line.split_once(':') else {
                continue;
            };
            if name.trim().eq_ignore_ascii_case("range") {
                return Some(value.trim().to_string());
            }
        }
        None
    }

    fn parse_range_start(value: &str) -> Option<usize> {
        value
            .strip_prefix("bytes=")
            .and_then(|rest| rest.split('-').next())
            .and_then(|start| start.trim().parse().ok())
    }

    fn build_response(content: &[u8], mode: RangeMode, range: Option<&str>) -> Vec<u8> {
        if mode == RangeMode::WrongSlice {
            let mut head = format!(
                "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nContent-Range: bytes 0-{}/{}\r\nConnection: close\r\n\r\n",
                content.len(),
                content.len().saturating_sub(1),
                content.len()
            )
            .into_bytes();
            head.extend_from_slice(content);
            return head;
        }
        if mode == RangeMode::ShortBody {
            let start = range.and_then(parse_range_start).unwrap_or(0);
            let body = &content[start..(start + 5).min(content.len())];
            let mut head = format!(
                "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nContent-Range: bytes {}-{}/{}\r\nConnection: close\r\n\r\n",
                body.len(),
                start,
                content.len() - 1,
                content.len()
            )
            .into_bytes();
            head.extend_from_slice(body);
            return head;
        }
        if mode == RangeMode::RedirectAway {
            return "HTTP/1.1 302 Found\r\nLocation: http://127.0.0.2:9/secret\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                .to_string()
                .into_bytes();
        }
        if mode == RangeMode::Honor
            && let Some(start) = range.and_then(parse_range_start)
        {
            if start >= content.len() {
                return format!(
                    "HTTP/1.1 416 Range Not Satisfiable\r\nContent-Range: bytes */{}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    content.len()
                )
                .into_bytes();
            }
            let body = &content[start..];
            let mut head = format!(
                "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nContent-Range: bytes {}-{}/{}\r\nConnection: close\r\n\r\n",
                body.len(),
                start,
                content.len() - 1,
                content.len()
            )
            .into_bytes();
            head.extend_from_slice(body);
            return head;
        }
        let mut head = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            content.len()
        )
        .into_bytes();
        head.extend_from_slice(content);
        head
    }

    async fn spawn_mock(content: Vec<u8>, mode: RangeMode) -> MockServer {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind mock");
        let addr = listener.local_addr().expect("mock addr");
        let seen: Arc<Mutex<Vec<Option<String>>>> = Arc::new(Mutex::new(Vec::new()));
        let seen_loop = seen.clone();
        let content = Arc::new(content);
        let handle = tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let seen_conn = seen_loop.clone();
                let content_conn = content.clone();
                tokio::spawn(async move {
                    let mut request: Vec<u8> = Vec::new();
                    let mut buffer = [0_u8; 2048];
                    loop {
                        match socket.read(&mut buffer).await {
                            Ok(0) | Err(_) => break,
                            Ok(read) => {
                                request.extend_from_slice(&buffer[..read]);
                                if request.windows(4).any(|window| window == b"\r\n\r\n")
                                    || request.len() > 16_384
                                {
                                    break;
                                }
                            }
                        }
                    }
                    let range = parse_range_header(&String::from_utf8_lossy(&request));
                    seen_conn.lock().expect("ranges lock").push(range.clone());
                    let response = build_response(&content_conn, mode, range.as_deref());
                    let _ = socket.write_all(&response).await;
                    let _ = socket.flush().await;
                });
            }
        });
        MockServer {
            url: format!("http://{addr}/model.gguf"),
            seen_ranges: seen,
            handle,
        }
    }

    fn resolved_dest(root: &Path) -> PathBuf {
        let manager = TierStoreManager::new(TierStore {
            model_dir: root.to_path_buf(),
            nvme_tier_dir: None,
        });
        manager
            .resolve(&RecipeArtifact {
                kind: "weights".to_string(),
                tier: ArtifactTier::ModelDir,
                source: "https://example.com/model.gguf".to_string(),
                revision: None,
                sha256: None,
            })
            .expect("resolve dest")
    }

    fn seed_part_with_identity(dest: &Path, bytes: &[u8], url: &str) {
        let part = part_path(dest);
        std::fs::write(&part, bytes).expect("seed part");
        meta_store(
            &part,
            &PartMeta {
                url: url.to_string(),
                etag: None,
                last_modified: None,
            },
        )
        .expect("seed part identity");
    }

    #[tokio::test]
    async fn fresh_download_completes_with_sha_progress_and_store_row() {
        let root = temp_root("fresh");
        let dest = resolved_dest(&root);
        let server = spawn_mock(CONTENT.to_vec(), RangeMode::Honor).await;
        let store = Store::connect_memory().await.expect("memory store");
        let (sender, mut receiver) = unbounded_channel();
        let downloader = Downloader::new(reqwest::Client::new());
        let result = downloader
            .download(
                &server.url,
                &dest,
                Some(sha256_of(CONTENT)),
                sender,
                Some((&store, draft("dl-fresh", &server.url, &dest, None))),
            )
            .await
            .expect("fresh download");
        assert_eq!(result, dest);
        assert_eq!(std::fs::read(&dest).expect("dest bytes"), CONTENT);
        assert!(
            std::fs::metadata(part_path(&dest))
                .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound),
            ".part must be renamed away"
        );
        let updates = drain(&mut receiver);
        assert!(!updates.is_empty(), "progress updates expected");
        assert!(
            updates
                .windows(2)
                .all(|pair| pair[1].downloaded >= pair[0].downloaded),
            "progress must be monotonic: {updates:?}"
        );
        assert_eq!(
            updates.last().expect("last update").downloaded,
            CONTENT.len() as u64
        );
        let row = store
            .get_download("dl-fresh")
            .await
            .expect("get row")
            .expect("row present");
        assert_eq!(row.state, "complete");
        let content_len = i64::try_from(CONTENT.len()).expect("content length fits i64");
        assert_eq!(row.downloaded_bytes, content_len);
        assert_eq!(row.total_bytes, Some(content_len));
        server.stop();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn recipe_scoped_download_creates_nested_subdir_and_renames_atomically() {
        let root = temp_root("recipe-scoped");
        let manager = TierStoreManager::new(TierStore {
            model_dir: root.clone(),
            nvme_tier_dir: None,
        });
        let artifact = RecipeArtifact {
            kind: "weights".to_string(),
            tier: ArtifactTier::ModelDir,
            source: "https://example.com/model.gguf".to_string(),
            revision: None,
            sha256: None,
        };
        let dest = manager
            .resolve_recipe_download("gufo/qwen4-35b-a3b", &artifact)
            .expect("scoped destination");
        assert!(dest.ends_with("gufo%2Fqwen4-35b-a3b/model.gguf"));
        let server = spawn_mock(CONTENT.to_vec(), RangeMode::Honor).await;
        let (sender, _receiver) = unbounded_channel();
        let downloader = Downloader::new(reqwest::Client::new());
        let result = downloader
            .download(&server.url, &dest, Some(sha256_of(CONTENT)), sender, None)
            .await
            .expect("scoped download");
        assert_eq!(result, dest);
        assert_eq!(std::fs::read(&dest).expect("scoped bytes"), CONTENT);
        assert!(
            std::fs::metadata(part_path(&dest)).is_err(),
            ".part must be renamed away"
        );
        server.stop();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn resume_sends_range_and_appends() {
        let root = temp_root("resume");
        let dest = resolved_dest(&root);
        let prefix_len = 10;
        let server = spawn_mock(CONTENT.to_vec(), RangeMode::Honor).await;
        seed_part_with_identity(&dest, &CONTENT[..prefix_len], &server.url);
        let (sender, mut receiver) = unbounded_channel();
        let downloader = Downloader::new(reqwest::Client::new());
        downloader
            .download(&server.url, &dest, Some(sha256_of(CONTENT)), sender, None)
            .await
            .expect("resumed download");
        assert_eq!(
            server.ranges(),
            vec![Some(format!("bytes={prefix_len}-"))],
            "server must observe the resume range"
        );
        assert_eq!(std::fs::read(&dest).expect("dest bytes"), CONTENT);
        let updates = drain(&mut receiver);
        assert_eq!(
            updates.last().expect("last update").downloaded,
            CONTENT.len() as u64
        );
        server.stop();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn server_ignoring_range_restarts_cleanly() {
        let root = temp_root("restart");
        let dest = resolved_dest(&root);
        std::fs::write(part_path(&dest), b"GARBAGE!!!").expect("seed garbage .part");
        // No identity sidecar: unknown prefix is discarded (restart).
        let server = spawn_mock(CONTENT.to_vec(), RangeMode::Ignore).await;
        let (sender, _receiver) = unbounded_channel();
        let downloader = Downloader::new(reqwest::Client::new());
        downloader
            .download(&server.url, &dest, Some(sha256_of(CONTENT)), sender, None)
            .await
            .expect("restarted download");
        assert_eq!(server.ranges(), vec![None::<String>]);
        assert_eq!(
            std::fs::read(&dest).expect("dest bytes"),
            CONTENT,
            "unknown-identity prefix must be discarded, not appended"
        );
        server.stop();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn complete_part_finalizes_on_416() {
        let root = temp_root("range416");
        let dest = resolved_dest(&root);
        let server = spawn_mock(CONTENT.to_vec(), RangeMode::Honor).await;
        seed_part_with_identity(&dest, CONTENT, &server.url);
        let (sender, _receiver) = unbounded_channel();
        let downloader = Downloader::new(reqwest::Client::new());
        downloader
            .download(&server.url, &dest, Some(sha256_of(CONTENT)), sender, None)
            .await
            .expect("416 finalize");
        assert_eq!(
            server.ranges(),
            vec![Some(format!("bytes={}-", CONTENT.len()))]
        );
        assert_eq!(std::fs::read(&dest).expect("dest bytes"), CONTENT);
        server.stop();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn sha_mismatch_rejects_removes_part_and_marks_failed() {
        let root = temp_root("mismatch");
        let dest = resolved_dest(&root);
        let server = spawn_mock(CONTENT.to_vec(), RangeMode::Honor).await;
        let store = Store::connect_memory().await.expect("memory store");
        let wrong_sha = sha256_of(b"different payload");
        let (sender, _receiver) = unbounded_channel();
        let downloader = Downloader::new(reqwest::Client::new());
        let error = downloader
            .download(
                &server.url,
                &dest,
                Some(wrong_sha.clone()),
                sender,
                Some((&store, draft("dl-sha", &server.url, &dest, None))),
            )
            .await
            .expect_err("sha mismatch must fail");
        assert!(
            matches!(
                &error,
                RuntimeError::Sha256Mismatch { expected, actual }
                    if expected == &wrong_sha && actual == &sha256_of(CONTENT)
            ),
            "got {error:?}"
        );
        assert!(
            std::fs::metadata(part_path(&dest)).is_err(),
            ".part must be deleted on sha mismatch"
        );
        assert!(std::fs::metadata(&dest).is_err(), "dest must not appear");
        let row = store
            .get_download("dl-sha")
            .await
            .expect("get row")
            .expect("row present");
        assert_eq!(row.state, "failed");
        // Outer failure persist must not clobber inner byte counts.
        assert_eq!(
            row.downloaded_bytes,
            i64::try_from(CONTENT.len()).expect("len fits")
        );
        assert_eq!(
            row.total_bytes,
            Some(i64::try_from(CONTENT.len()).expect("len fits"))
        );
        server.stop();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn invalid_urls_are_rejected_before_any_request() {
        let root = temp_root("badurl");
        std::fs::create_dir_all(&root).expect("root");
        let dest = root.join("model.gguf");
        let downloader = Downloader::new(reqwest::Client::new());
        for url in [
            "ftp://127.0.0.1/model.gguf",
            "https://",
            "https:///model.gguf",
            "http://example.com/model.gguf",
            "http://127.0.0.1:8080/model.gguf?bad host",
            // Parser-differential probe: WHATWG treats `\` as a path
            // delimiter, so manual authority splitting saw 127.0.0.1
            // while the real parse targeted 127.0.0.2.
            "http://127.0.0.2\\@127.0.0.1/model.gguf",
            "http://127.0.0.1\\@evil.example/model.gguf",
            "https://user:pass@huggingface.co/model.gguf",
        ] {
            let (sender, _receiver) = unbounded_channel();
            // The loopback-with-port entry above has a raw space, hence
            // invalid; keep as rejection case.
            let error = downloader
                .download(url, &dest, None, sender, None)
                .await
                .expect_err("invalid URL must be rejected");
            assert!(
                matches!(error, RuntimeError::InvalidUrl(_)),
                "{url} gave {error:?}"
            );
        }
        assert!(
            std::fs::metadata(part_path(&dest)).is_err(),
            "no .part may be created for invalid URLs"
        );
        // A syntactically valid loopback http URL is accepted by the
        // validator (request then fails to connect or completes).
        assert!(validate_download_url("http://127.0.0.1:9/model.gguf").is_ok());
        assert!(validate_download_url("http://[::1]:9/model.gguf").is_ok());
        assert!(validate_download_url("https://huggingface.co/x").is_ok());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn sha256_hex_matches_known_vector() {
        let root = temp_root("shavec");
        std::fs::create_dir_all(&root).expect("root");
        let file = root.join("abc.bin");
        std::fs::write(&file, b"abc").expect("write abc");
        let digest = sha256_hex(&file).await.expect("hash abc");
        assert_eq!(
            digest,
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn wrong_slice_206_is_rejected_without_sha() {
        let root = temp_root("wrongslice");
        let dest = resolved_dest(&root);
        let server = spawn_mock(CONTENT.to_vec(), RangeMode::WrongSlice).await;
        seed_part_with_identity(&dest, &CONTENT[..10], &server.url);
        let store = Store::connect_memory().await.expect("memory store");
        let (sender, _receiver) = unbounded_channel();
        let downloader = Downloader::new(reqwest::Client::new());
        let error = downloader
            .download(
                &server.url,
                &dest,
                None,
                sender,
                Some((&store, draft("dl-slice", &server.url, &dest, None))),
            )
            .await
            .expect_err("wrong slice must be rejected");
        assert!(
            matches!(error, RuntimeError::InvalidPartialContent { .. }),
            "got {error:?}"
        );
        assert!(std::fs::metadata(&dest).is_err(), "dest must not appear");
        assert_eq!(
            store
                .get_download("dl-slice")
                .await
                .expect("get row")
                .expect("row")
                .state,
            "failed"
        );
        server.stop();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn short_206_body_fails_length_gate() {
        let root = temp_root("shortbody");
        let dest = resolved_dest(&root);
        let server = spawn_mock(CONTENT.to_vec(), RangeMode::ShortBody).await;
        seed_part_with_identity(&dest, &CONTENT[..10], &server.url);
        let (sender, _receiver) = unbounded_channel();
        let downloader = Downloader::new(reqwest::Client::new());
        let error = downloader
            .download(&server.url, &dest, None, sender, None)
            .await
            .expect_err("short body must fail length gate");
        // The slice-length pre-check (Content-Length vs end-start+1)
        // rejects this before streaming; either rejection is correct.
        assert!(
            matches!(
                error,
                RuntimeError::IncompleteDownload { .. }
                    | RuntimeError::InvalidPartialContent { .. }
            ),
            "got {error:?}"
        );
        assert!(std::fs::metadata(&dest).is_err(), "dest must not appear");
        server.stop();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn redirect_to_non_loopback_http_is_not_followed() {
        let root = temp_root("redirect");
        let dest = resolved_dest(&root);
        let server = spawn_mock(CONTENT.to_vec(), RangeMode::RedirectAway).await;
        let (sender, _receiver) = unbounded_channel();
        // Default downloader carries the restrictive redirect policy.
        let downloader = Downloader::with_default_client().expect("default client");
        let result = downloader
            .download(&server.url, &dest, None, sender, None)
            .await;
        assert!(result.is_err(), "redirect away must fail, got {result:?}");
        assert!(std::fs::metadata(&dest).is_err(), "dest must not appear");
        server.stop();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn range_416_without_sha_restarts_instead_of_trusting_length() {
        let root = temp_root("r416");
        let dest = resolved_dest(&root);
        // Garbage prefix with the same length as the real content.
        std::fs::write(part_path(&dest), b"GARBAGEGARBAGE!!").expect("seed garbage");
        let server = spawn_mock(CONTENT.to_vec(), RangeMode::Honor).await;
        // Content is 47 bytes, garbage is 16: server says 416 only when
        // start >= len; with resume offset 16 it serves 206 instead.
        // Use a server whose content length equals the garbage length
        // by trimming CONTENT to 16 bytes for this probe.
        server.stop();
        let server = spawn_mock(CONTENT[..16].to_vec(), RangeMode::Honor).await;
        let (sender, _receiver) = unbounded_channel();
        let downloader = Downloader::new(reqwest::Client::new());
        let finished = downloader
            .download(&server.url, &dest, None, sender, None)
            .await
            .expect("restart after 416 completes");
        assert_eq!(finished, dest);
        assert_eq!(
            std::fs::read(&dest).expect("read dest"),
            CONTENT[..16].to_vec(),
            "416-no-SHA must restart and fetch real bytes, not trust garbage"
        );
        server.stop();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn oversized_slice_body_is_rejected_by_end_bounds() {
        // 206 with start==offset but end/total inconsistent with the
        // bytes actually sent (reviewer probe: bytes 10-12/40 + 30B).
        let root = temp_root("endslice");
        let dest = resolved_dest(&root);
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let body = CONTENT.to_vec();
        let handle = tokio::spawn(async move {
            let Ok((mut socket, _)) = listener.accept().await else {
                return;
            };
            let mut buffer = [0_u8; 2048];
            let _ = socket.read(&mut buffer).await;
            let head = format!(
                "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nContent-Range: bytes 10-12/40\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = socket.write_all(head.as_bytes()).await;
            let _ = socket.write_all(&body).await;
            let _ = socket.flush().await;
        });
        seed_part_with_identity(&dest, &CONTENT[..10], &format!("http://{addr}/model.gguf"));
        let (sender, _receiver) = unbounded_channel();
        let downloader = Downloader::new(reqwest::Client::new());
        let error = downloader
            .download(
                &format!("http://{addr}/model.gguf"),
                &dest,
                None,
                sender,
                None,
            )
            .await
            .expect_err("inconsistent slice must be rejected");
        assert!(
            matches!(error, RuntimeError::InvalidPartialContent { .. }),
            "got {error:?}"
        );
        assert!(std::fs::metadata(&dest).is_err(), "dest must not appear");
        handle.abort();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn chunked_wrong_slice_is_rejected_by_streamed_length() {
        // Same inconsistency as oversized_slice_body (10-12/40 + 30B)
        // but WITHOUT Content-Length (chunked): the streamed-length
        // gate must reject it even though start/total both look right.
        let root = temp_root("chunkedslice");
        let dest = resolved_dest(&root);
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        seed_part_with_identity(&dest, &CONTENT[..10], &format!("http://{addr}/model.gguf"));
        let body = CONTENT.to_vec();
        let handle = tokio::spawn(async move {
            let Ok((mut socket, _)) = listener.accept().await else {
                return;
            };
            let mut buffer = [0_u8; 2048];
            let _ = socket.read(&mut buffer).await;
            let chunk = format!("{:x}\r\n", body.len());
            let _ = socket
                .write_all(
                    format!(
                        "HTTP/1.1 206 Partial Content\r\nTransfer-Encoding: chunked\r\nContent-Range: bytes 10-12/40\r\nConnection: close\r\n\r\n{chunk}"
                    )
                    .as_bytes(),
                )
                .await;
            let _ = socket.write_all(&body).await;
            let _ = socket.write_all(b"\r\n0\r\n\r\n").await;
            let _ = socket.flush().await;
        });
        let (sender, _receiver) = unbounded_channel();
        let downloader = Downloader::new(reqwest::Client::new());
        let error = downloader
            .download(
                &format!("http://{addr}/model.gguf"),
                &dest,
                None,
                sender,
                None,
            )
            .await
            .expect_err("chunked wrong slice must be rejected");
        assert!(
            matches!(error, RuntimeError::InvalidPartialContent { .. }),
            "got {error:?}"
        );
        assert!(std::fs::metadata(&dest).is_err(), "dest must not appear");
        handle.abort();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn concurrent_downloads_to_same_destination_are_serialized() {
        let root = temp_root("busy");
        let dest = resolved_dest(&root);
        let server = spawn_mock(CONTENT.to_vec(), RangeMode::Honor).await;
        let downloader = Downloader::new(reqwest::Client::new());
        let (sender, _receiver) = unbounded_channel();
        let (sender2, _receiver2) = unbounded_channel();
        let first = downloader.clone();
        let url = server.url.clone();
        let dest2 = dest.clone();
        let handle =
            tokio::spawn(async move { first.download(&url, &dest2, None, sender2, None).await });
        // Hold the first download in flight briefly, then race a second
        // call on a CLONED downloader to the same destination.
        tokio::task::yield_now().await;
        let second = downloader
            .download(&server.url, &dest, None, sender, None)
            .await;
        match second {
            Err(RuntimeError::DestinationBusy { .. }) => {}
            Ok(_) => {
                // First may have finished before the second acquired
                // the lock; either way no interleaved corruption: if
                // it succeeded, bytes must be exactly CONTENT.
                assert_eq!(std::fs::read(&dest).expect("dest bytes"), CONTENT);
            }
            Err(other) => panic!("unexpected second-download error: {other:?}"),
        }
        let _ = handle.await;
        server.stop();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn unknown_identity_prefix_is_discarded_not_appended() {
        let root = temp_root("noident");
        let dest = resolved_dest(&root);
        // Prefix bytes with NO sidecar: must restart, never append.
        std::fs::write(part_path(&dest), &CONTENT[..10]).expect("seed no-identity part");
        let server = spawn_mock(CONTENT.to_vec(), RangeMode::Honor).await;
        let (sender, _receiver) = unbounded_channel();
        let downloader = Downloader::new(reqwest::Client::new());
        downloader
            .download(&server.url, &dest, None, sender, None)
            .await
            .expect("restart download");
        assert_eq!(server.ranges(), vec![None::<String>]);
        assert_eq!(std::fs::read(&dest).expect("dest bytes"), CONTENT);
        server.stop();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn hf_resolve_url_builds_and_validates() {
        assert_eq!(
            hf_resolve_url("hf://owner/repo/models/model.gguf@v1.2").expect("hf url"),
            "https://huggingface.co/owner/repo/resolve/v1.2/models/model.gguf"
        );
        assert_eq!(
            hf_resolve_url("hf://owner/repo/model.gguf").expect("hf default revision"),
            "https://huggingface.co/owner/repo/resolve/main/model.gguf"
        );
        // Slash-shaped revisions stay ONE path segment (%2F), matching
        // huggingface_hub quote(revision, safe="").
        assert_eq!(
            hf_resolve_url("hf://o/r/model.gguf@refs/pr/1").expect("slash revision"),
            "https://huggingface.co/o/r/resolve/refs%2Fpr%2F1/model.gguf"
        );
        for source in [
            "hf://owner/model.gguf",
            "hf://owner/repo/",
            "hf://owner/repo/../secret",
            "hf://owner/repo/model.gguf@bad..rev",
            "hf://owner/repo/model.gguf@",
            "https://owner/repo/model.gguf",
            "hf:///repo/model.gguf",
            // Reviewer normalization probes: percent-encoded traversal,
            // backslashes, and malformed revisions must never collapse
            // the resolve/{revision}/ prefix.
            "hf://o/r/%2e%2e/secret",
            "hf://o/r/..\\..\\secret",
            "hf://o/r/model.gguf@%2e%2e",
            "hf://o/r/model.gguf@.",
            "hf://o/r/model.gguf@a.lock",
            "hf://o/r/model.gguf@a.",
            "hf://o/r/model.gguf@/abs/path",
            "hf://o/r/model.gguf@café",
            "hf://o/r/model.gguf@a//b",
            "hf://o/r/model.gguf@a?b=c",
            "hf://o/r/café/model.gguf",
        ] {
            let error = hf_resolve_url(source).expect_err("invalid hf source");
            assert!(
                matches!(error, RuntimeError::InvalidUrl(_)),
                "{source} gave {error:?}"
            );
        }
    }

    /// Simulates `tokio::fs::File`'s delayed write error: `poll_write`
    /// accepts the chunk immediately, while `poll_flush` surfaces the
    /// underlying `ENOSPC`.
    #[derive(Debug, Default)]
    struct FlushFailingWriter {
        accepted: usize,
        flushes: usize,
    }

    impl tokio::io::AsyncWrite for FlushFailingWriter {
        fn poll_write(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
            buf: &[u8],
        ) -> std::task::Poll<std::io::Result<usize>> {
            let this = self.get_mut();
            this.accepted += buf.len();
            std::task::Poll::Ready(Ok(buf.len()))
        }

        fn poll_flush(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            let this = self.get_mut();
            this.flushes += 1;
            std::task::Poll::Ready(Err(std::io::Error::from_raw_os_error(28)))
        }

        fn poll_shutdown(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }
    }

    #[test]
    fn disk_preflight_accounts_for_resume_and_boundary() {
        assert_eq!(required_download_bytes(2_097_152, 0), 2_097_152);
        assert_eq!(required_download_bytes(2_097_152, 1_048_576), 1_048_576);
        assert_eq!(required_download_bytes(100, 250), 0);
        assert!(ensure_disk_space(2_097_152, 2_097_152).is_ok());
        let error = ensure_disk_space(1_048_575, 1_048_576).expect_err("shortfall rejected");
        assert!(
            matches!(
                error,
                RuntimeError::InsufficientDisk {
                    required_bytes: 1_048_576,
                    available_bytes: 1_048_575,
                }
            ),
            "got {error:?}"
        );
    }

    #[tokio::test]
    async fn resumable_prefix_len_requires_matching_meta_identity() {
        let root = temp_root("resume-prefix");
        let dest = resolved_dest(&root);
        let part = part_path(&dest);
        std::fs::write(&part, &CONTENT[..10]).expect("seed part");
        // No sidecar: prefix cannot be trusted as resumable.
        assert_eq!(resumable_prefix_len(&part, "https://example.com/a"), 0);
        meta_store(
            &part,
            &PartMeta {
                url: "https://example.com/a".to_string(),
                etag: None,
                last_modified: None,
            },
        )
        .expect("write meta");
        assert_eq!(resumable_prefix_len(&part, "https://example.com/a"), 10);
        assert_eq!(resumable_prefix_len(&part, "https://example.com/b"), 0);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn download_preflight_rejects_insufficient_disk_before_writing() {
        let root = temp_root("preflight-deny");
        let dest = resolved_dest(&root);
        let server = spawn_mock(CONTENT.to_vec(), RangeMode::Honor).await;
        let store = Store::connect_memory().await.expect("memory store");
        let downloader = Downloader::with_space_probe(reqwest::Client::new(), |_| Ok(10));
        let (sender, _receiver) = unbounded_channel();
        let error = downloader
            .download(
                &server.url,
                &dest,
                None,
                sender,
                Some((&store, draft("dl-deny", &server.url, &dest, None))),
            )
            .await
            .expect_err("insufficient space must reject");
        let expected_total = u64::try_from(CONTENT.len()).expect("len fits");
        assert!(
            matches!(
                error,
                RuntimeError::InsufficientDisk {
                    required_bytes,
                    available_bytes: 10,
                } if required_bytes == expected_total
            ),
            "got {error:?}"
        );
        assert!(
            std::fs::symlink_metadata(part_path(&dest))
                .is_err_and(|error| { error.kind() == std::io::ErrorKind::NotFound }),
            "no .part may be created when preflight rejects"
        );
        assert!(
            std::fs::symlink_metadata(&dest).is_err(),
            "destination must not appear"
        );
        let row = store
            .get_download("dl-deny")
            .await
            .expect("get row")
            .expect("row present");
        assert_eq!(row.state, "failed");
        assert_eq!(row.downloaded_bytes, 0);
        assert_eq!(
            row.total_bytes,
            Some(i64::try_from(CONTENT.len()).expect("len fits"))
        );
        server.stop();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn resume_preflight_requires_only_remaining_bytes() {
        let root = temp_root("preflight-resume");
        let dest = resolved_dest(&root);
        let prefix_len = 20;
        let server = spawn_mock(CONTENT.to_vec(), RangeMode::Honor).await;
        let total = u64::try_from(CONTENT.len()).expect("len fits");
        let remaining = total - u64::try_from(prefix_len).expect("len fits");
        // One byte short of remaining: rejected, keeping the prefix.
        seed_part_with_identity(&dest, &CONTENT[..prefix_len], &server.url);
        let store = Store::connect_memory().await.expect("memory store");
        let short_downloader =
            Downloader::with_space_probe(reqwest::Client::new(), move |_| Ok(remaining - 1));
        let (sender, _receiver) = unbounded_channel();
        let error = short_downloader
            .download(
                &server.url,
                &dest,
                None,
                sender,
                Some((&store, draft("dl-short", &server.url, &dest, None))),
            )
            .await
            .expect_err("one byte short must reject");
        assert!(
            matches!(
                error,
                RuntimeError::InsufficientDisk {
                    required_bytes,
                    available_bytes,
                } if required_bytes == remaining && available_bytes == remaining - 1
            ),
            "got {error:?}"
        );
        assert_eq!(
            std::fs::read(part_path(&dest)).expect("prefix kept"),
            CONTENT[..prefix_len]
        );
        let row = store
            .get_download("dl-short")
            .await
            .expect("get row")
            .expect("row present");
        assert_eq!(row.state, "failed");
        assert_eq!(
            row.downloaded_bytes,
            i64::try_from(prefix_len).expect("len fits")
        );
        // Exactly the remaining bytes: accepted and resumed.
        let exact_downloader =
            Downloader::with_space_probe(reqwest::Client::new(), move |_| Ok(remaining));
        let (sender, _receiver) = unbounded_channel();
        let finished = exact_downloader
            .download(&server.url, &dest, None, sender, None)
            .await
            .expect("exact remaining bytes must pass");
        assert_eq!(finished, dest);
        assert_eq!(std::fs::read(&dest).expect("dest bytes"), CONTENT);
        let expected_range = Some(format!("bytes={prefix_len}-"));
        assert!(
            !server.ranges().is_empty()
                && server.ranges().iter().all(|range| range == &expected_range),
            "every upstream request must resume at the prefix offset: {:?}",
            server.ranges()
        );
        server.stop();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn write_flush_enospc_is_not_counted_as_downloaded() {
        let root = temp_root("enospc-account");
        let dest = resolved_dest(&root);
        let part = part_path(&dest);
        let server = spawn_mock(CONTENT.to_vec(), RangeMode::Honor).await;
        let response = reqwest::Client::new()
            .get(&server.url)
            .send()
            .await
            .expect("mock response");
        let store = Store::connect_memory().await.expect("memory store");
        let (sender, _receiver) = unbounded_channel();
        let mut record = Some(draft("dl-enospc", &server.url, &dest, None));
        let space = SpaceProbe::system();
        let mut context = StreamContext {
            part: &part,
            total: Some(u64::try_from(CONTENT.len()).expect("len fits")),
            progress: &sender,
            store: Some(&store),
            record: &mut record,
            space: &space,
        };
        let mut writer = FlushFailingWriter::default();
        let mut committed = 0_u64;
        let error = context
            .stream_chunks(&mut writer, response, &root, &mut committed)
            .await
            .expect_err("flush ENOSPC must fail");
        assert!(
            matches!(
                error,
                StreamFailure::LocalWrite(RuntimeError::Io(ref io))
                    if io.raw_os_error() == Some(28)
            ),
            "got {error:?}"
        );
        assert_eq!(writer.accepted, CONTENT.len());
        assert_eq!(writer.flushes, 1, "chunk must be flushed before counting");
        assert_eq!(committed, 0, "unflushed bytes must not be counted");
        server.stop();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn local_write_failure_prunes_part_and_records_persisted_bytes() {
        let root = temp_root("enospc-prune");
        let dest = resolved_dest(&root);
        let part = part_path(&dest);
        let server = spawn_mock(CONTENT.to_vec(), RangeMode::Honor).await;
        std::fs::write(&part, &CONTENT[..10]).expect("seed partial");
        meta_store(
            &part,
            &PartMeta {
                url: server.url.clone(),
                etag: None,
                last_modified: None,
            },
        )
        .expect("seed meta");
        let store = Store::connect_memory().await.expect("memory store");
        let mut row = draft("dl-prune", &server.url, &dest, None);
        row.state = "downloading".to_string();
        row.downloaded_bytes = 10;
        store.insert_download(&row).await.expect("insert row");
        let mut record = Some(row);
        let response = reqwest::Client::new()
            .get(&server.url)
            .send()
            .await
            .expect("mock response");
        let (sender, _receiver) = unbounded_channel();
        let mut writer = FlushFailingWriter::default();
        let space = SpaceProbe::system();
        let mut context = StreamContext {
            part: &part,
            total: Some(u64::try_from(CONTENT.len()).expect("len fits")),
            progress: &sender,
            store: Some(&store),
            record: &mut record,
            space: &space,
        };
        let error = context
            .stream_response_with_writer(&mut writer, response, 10)
            .await
            .expect_err("local write failure must surface");
        assert!(
            matches!(error, RuntimeError::Io(ref io) if io.raw_os_error() == Some(28)),
            "got {error:?}"
        );
        assert!(
            std::fs::symlink_metadata(&part)
                .is_err_and(|error| { error.kind() == std::io::ErrorKind::NotFound }),
            "unusable .part must be pruned on a write failure"
        );
        assert!(
            std::fs::symlink_metadata(meta_path(&part))
                .is_err_and(|error| { error.kind() == std::io::ErrorKind::NotFound }),
            "identity sidecar must be pruned with the .part"
        );
        assert!(
            std::fs::symlink_metadata(&dest).is_err(),
            "destination must not appear"
        );
        let persisted = store
            .get_download("dl-prune")
            .await
            .expect("get row")
            .expect("row present");
        assert_eq!(persisted.state, "failed");
        assert_eq!(
            persisted.downloaded_bytes, 0,
            "pruned partial reports zero persisted bytes"
        );
        server.stop();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn unknown_length_stream_fails_before_writing_beyond_free_space() {
        let root = temp_root("unknown-length");
        let dest = resolved_dest(&root);
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let body = CONTENT.to_vec();
        let handle = tokio::spawn(async move {
            let Ok((mut socket, _)) = listener.accept().await else {
                return;
            };
            let mut buffer = [0_u8; 2048];
            let _ = socket.read(&mut buffer).await;
            let _ = socket
                .write_all(b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n")
                .await;
            let _ = socket.write_all(&body).await;
            let _ = socket.flush().await;
        });
        let url = format!("http://{addr}/model.gguf");
        let store = Store::connect_memory().await.expect("memory store");
        let downloader = Downloader::with_space_probe(reqwest::Client::new(), |_| Ok(0));
        let (sender, _receiver) = unbounded_channel();
        let error = downloader
            .download(
                &url,
                &dest,
                None,
                sender,
                Some((&store, draft("dl-unknown", &url, &dest, None))),
            )
            .await
            .expect_err("unknown-length stream must respect free space");
        assert!(
            matches!(
                error,
                RuntimeError::InsufficientDisk {
                    available_bytes: 0,
                    required_bytes,
                } if required_bytes > 0
            ),
            "got {error:?}"
        );
        assert!(
            std::fs::symlink_metadata(part_path(&dest))
                .is_err_and(|error| { error.kind() == std::io::ErrorKind::NotFound }),
            "no partial may remain after the guard rejects"
        );
        let row = store
            .get_download("dl-unknown")
            .await
            .expect("get row")
            .expect("row present");
        assert_eq!(row.state, "failed");
        assert_eq!(row.downloaded_bytes, 0);
        handle.abort();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn probe_total_bytes_falls_back_to_range_get_when_head_is_unsupported() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let handle = tokio::spawn(async move {
            let mut methods = Vec::new();
            for _ in 0..2 {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let mut buffer = [0_u8; 2048];
                let read = socket.read(&mut buffer).await.unwrap_or(0);
                let request = String::from_utf8_lossy(&buffer[..read]).to_string();
                let method = request
                    .lines()
                    .next()
                    .and_then(|line| line.split_whitespace().next())
                    .unwrap_or("")
                    .to_string();
                methods.push(method.clone());
                let response = if method == "HEAD" {
                    "HTTP/1.1 501 Not Implemented\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        .to_string()
                } else {
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        2 * 1024 * 1024
                    )
                };
                let _ = socket.write_all(response.as_bytes()).await;
                let _ = socket.flush().await;
            }
            methods
        });
        let downloader = Downloader::new(reqwest::Client::new());
        let total = downloader
            .probe_total_bytes(&format!("http://{addr}/big.gguf"))
            .await
            .expect("probe");
        assert_eq!(total, Some(2 * 1024 * 1024));
        let methods = handle.await.expect("join");
        assert_eq!(methods, vec!["HEAD".to_string(), "GET".to_string()]);
    }
}
