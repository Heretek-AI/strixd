//! Resumable HTTP / Hugging Face Hub downloader for the `Tier Store`.
//!
//! Downloads stream into a `.part` sibling of the destination and are
//! atomically renamed onto it once complete, so a partially written
//! destination file is never visible. An existing `.part` file resumes
//! via an HTTP `Range` request; progress is reported on a channel and,
//! when a [`Store`] draft is supplied, persisted to the `downloads`
//! table (state `downloading`, then `complete` or `failed` — a row is
//! never left claiming progress that did not happen).

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use futures_util::StreamExt;
use sha2::{Digest, Sha256};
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

/// HTTP downloader with an injectable [`reqwest::Client`] (tests inject
/// a plain client pointed at a loopback mock server).
#[derive(Debug, Clone)]
pub struct Downloader {
    client: reqwest::Client,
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
        Self { client }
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
            .connect_timeout(Duration::from_secs(10))
            .read_timeout(Duration::from_secs(30))
            .redirect(redirect_policy())
            .build()?;
        Ok(Self { client })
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

    #[allow(clippy::too_many_arguments)]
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
        if let Some(rec) = record.as_mut() {
            rec.downloaded_bytes = i64::try_from(downloaded).unwrap_or(i64::MAX);
        }
        persist_state(store, record, downloaded, None, "downloading")
            .await
            .into_result()?;

        let total: Option<u64>;
        let mut restarted = false;
        loop {
            let mut request = self.client.get(parsed.clone());
            if downloaded > 0 && !restarted {
                let range = format!("bytes={downloaded}-");
                let value = reqwest::header::HeaderValue::from_str(&range)
                    .map_err(|_| RuntimeError::InvalidUrl(url.to_string()))?;
                request = request.header(reqwest::header::RANGE, value);
            }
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
            if append {
                let offset = downloaded;
                let (slice_total, slice_len) = validate_partial_slice(&response, url, offset)?;
                total = Some(slice_total);
                expected_slice = Some(slice_len);
            } else {
                downloaded = 0;
                total = response.content_length();
            }
            let before = downloaded;
            downloaded = stream_response(
                response, part, append, downloaded, total, progress, store, record,
            )
            .await?;
            // Slice gate (206 only): bytes actually streamed must equal
            // the declared slice length — catches chunked responses
            // with no Content-Length header, where the total gate alone
            // cannot distinguish prefix+wrong-slice from prefix+slice.
            if append
                && let Some(slice_len) = expected_slice
                && downloaded - before != slice_len
            {
                return Err(RuntimeError::InvalidPartialContent {
                    url: url.to_string(),
                    detail: format!(
                        "streamed {} bytes, declared slice is {slice_len} bytes",
                        downloaded - before
                    ),
                });
            }
            // Length gate: a server-reported total must match the bytes
            // actually on disk before anything can be finalized.
            if let Some(expected_total) = total
                && downloaded != expected_total
            {
                return Err(RuntimeError::IncompleteDownload {
                    url: url.to_string(),
                    expected: expected_total,
                    actual: downloaded,
                });
            }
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

/// Streams a response body into the `.part` file (appending for a
/// resumed `206`, truncating for a fresh or restarted `200`), sending
/// progress and persisting per chunk. Any failure marks the store row
/// `failed` before the error is returned; the `.part` file is kept so
/// a later attempt can resume.
#[allow(clippy::too_many_arguments)]
async fn stream_response(
    response: reqwest::Response,
    part: &Path,
    append: bool,
    mut downloaded: u64,
    total: Option<u64>,
    progress: &UnboundedSender<DownloadProgress>,
    store: Option<&Store>,
    record: &mut Option<DownloadRecord>,
) -> Result<u64, RuntimeError> {
    let _ = progress.send(DownloadProgress { downloaded, total });
    let result = async {
        let mut file = open_part(part, append).await?;
        let mut stream = response.bytes_stream();
        while let Some(chunk) = stream.next().await {
            let bytes = chunk?;
            file.write_all(&bytes).await?;
            let length = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
            downloaded = downloaded.saturating_add(length);
            let _ = progress.send(DownloadProgress { downloaded, total });
            persist_state(store, record, downloaded, total, "downloading")
                .await
                .into_result()?;
        }
        file.flush().await?;
        Ok::<u64, RuntimeError>(downloaded)
    }
    .await;
    match result {
        Ok(finished) => Ok(finished),
        Err(error) => {
            persist_state(store, record, downloaded, total, "failed").await;
            Err(error)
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
        "https://huggingface.co/{owner}/{repo}/resolve/{revision}/{}",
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
) -> Result<(), RuntimeError> {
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
    persist_state(store, record, downloaded, total, "complete")
        .await
        .into_result()?;
    Ok(())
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
    async fn resume_sends_range_and_appends() {
        let root = temp_root("resume");
        let dest = resolved_dest(&root);
        let prefix_len = 10;
        std::fs::write(part_path(&dest), &CONTENT[..prefix_len]).expect("seed .part");
        let server = spawn_mock(CONTENT.to_vec(), RangeMode::Honor).await;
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
        let server = spawn_mock(CONTENT.to_vec(), RangeMode::Ignore).await;
        let (sender, _receiver) = unbounded_channel();
        let downloader = Downloader::new(reqwest::Client::new());
        downloader
            .download(&server.url, &dest, Some(sha256_of(CONTENT)), sender, None)
            .await
            .expect("restarted download");
        assert_eq!(server.ranges(), vec![Some("bytes=10-".to_string())]);
        assert_eq!(
            std::fs::read(&dest).expect("dest bytes"),
            CONTENT,
            "200 response must truncate the garbage prefix, not append"
        );
        server.stop();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn complete_part_finalizes_on_416() {
        let root = temp_root("range416");
        let dest = resolved_dest(&root);
        std::fs::write(part_path(&dest), CONTENT).expect("seed complete .part");
        let server = spawn_mock(CONTENT.to_vec(), RangeMode::Honor).await;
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
        std::fs::write(part_path(&dest), &CONTENT[..10]).expect("seed part");
        let server = spawn_mock(CONTENT.to_vec(), RangeMode::WrongSlice).await;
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
        std::fs::write(part_path(&dest), &CONTENT[..10]).expect("seed part");
        let server = spawn_mock(CONTENT.to_vec(), RangeMode::ShortBody).await;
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
        std::fs::write(part_path(&dest), &CONTENT[..10]).expect("seed part");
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
        std::fs::write(part_path(&dest), &CONTENT[..10]).expect("seed part");
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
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
}
