//! Errors returned by the `Tier Store` manager and downloader.

use std::path::PathBuf;

use thiserror::Error;

/// Errors from `Tier Store` resolution and resumable downloads.
#[derive(Debug, Error)]
pub enum RuntimeError {
    #[error("Tier Store directory is not configured for the requested tier")]
    TierNotConfigured,
    #[error("path escapes the Tier Store: {path}")]
    PathEscape {
        /// The offending path.
        path: PathBuf,
    },
    #[error("symlink rejected in Tier Store path: {path}")]
    SymlinkRejected {
        /// The offending path.
        path: PathBuf,
    },
    #[error("invalid URL: {0}")]
    InvalidUrl(String),
    #[error("SHA-256 mismatch: expected {expected}, actual {actual}")]
    Sha256Mismatch {
        /// Expected `SHA-256` hex digest.
        expected: String,
        /// Actual `SHA-256` hex digest of the downloaded bytes.
        actual: String,
    },
    #[error("invalid partial-content response for {url}: {detail}")]
    InvalidPartialContent {
        /// The requested URL.
        url: String,
        /// Why the partial response was rejected.
        detail: String,
    },
    #[error("incomplete download for {url}: expected {expected} bytes, got {actual}")]
    IncompleteDownload {
        /// The requested URL.
        url: String,
        /// Expected total length when the server reported one.
        expected: u64,
        /// Bytes actually written.
        actual: u64,
    },
    #[error("destination is already being downloaded: {path}")]
    DestinationBusy {
        /// The contested destination path.
        path: PathBuf,
    },
    #[error("published bytes but completion persistence failed: {detail}")]
    PublishPersistFailed {
        /// The store error that prevented marking the row complete.
        detail: String,
    },
    #[error(transparent)]
    Http(#[from] reqwest::Error),
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Store(#[from] strixd_store::StoreError),
}
