//! `Runner` registry client: fetches `runners.json`, selects a
//! `RunnerRelease` by `Engine`/`Channel`, and verifies artifact
//! `SHA-256` digests. URL validation and the redirect policy are
//! shared with the `Tier Store` downloader (`https://` anywhere,
//! loopback `http://` only, never a downgrade redirect).

use std::path::Path;

use strixd_core::budget::{UPSTREAM_CONNECT_TIMEOUT, UPSTREAM_READ_IDLE};
use strixd_core::{Channel, Engine, RunnerEntry, RunnerManifest, RunnerRelease};

use crate::downloader::{redirect_policy, sha256_hex, validate_download_url};
use crate::error::RuntimeError;

/// Client for the `strixd.runners.v1` registry manifest.
#[derive(Debug, Clone)]
pub struct RunnerRegistryClient {
    client: reqwest::Client,
}

impl Default for RunnerRegistryClient {
    fn default() -> Self {
        Self::with_default_client().expect("failed to build default registry client")
    }
}

impl RunnerRegistryClient {
    /// Creates a client from an injected [`reqwest::ClientBuilder`],
    /// installing the shared no-downgrade redirect policy before
    /// building. A pre-built `Client`'s redirect policy cannot be
    /// replaced, so injection takes the builder (tests point it at
    /// loopback mocks; the policy still applies).
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError::Http`] when the builder cannot build.
    pub fn new(builder: reqwest::ClientBuilder) -> Result<Self, RuntimeError> {
        let client = builder.redirect(redirect_policy()).build()?;
        Ok(Self { client })
    }

    /// Creates a client from an already-built client WITHOUT any
    /// redirect-policy guarantee (test seam only; production callers
    /// must use [`Self::new`] or [`Self::with_default_client`]).
    #[must_use]
    pub const fn with_client_unchecked(client: reqwest::Client) -> Self {
        Self { client }
    }

    /// Creates a client mirroring the downloader policy: the
    /// shared upstream connect/read-idle budgets
    /// (`strixd_core::budget`, S-06) and the shared no-downgrade
    /// redirect policy.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError::Http`] when the client cannot be built.
    pub fn with_default_client() -> Result<Self, RuntimeError> {
        let client = reqwest::Client::builder()
            .connect_timeout(UPSTREAM_CONNECT_TIMEOUT)
            .read_timeout(UPSTREAM_READ_IDLE)
            .redirect(redirect_policy())
            .build()?;
        Ok(Self { client })
    }

    /// Fetches and parses the manifest at `url`.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError::InvalidUrl`] for non-`https` (or
    /// non-loopback `http`) URLs, [`RuntimeError::Http`] on transport
    /// or status failures, and [`RuntimeError::InvalidManifest`]
    /// when the body does not parse as `strixd.runners.v1`.
    pub async fn fetch_manifest(&self, url: &str) -> Result<RunnerManifest, RuntimeError> {
        let parsed = validate_download_url(url)?;
        let response = self.client.get(parsed).send().await?.error_for_status()?;
        let text = response.text().await?;
        RunnerManifest::from_json(&text)
            .map_err(|error| RuntimeError::InvalidManifest(error.to_string()))
    }

    /// Selects the release for `(engine, configuration, channel)`.
    ///
    /// `configuration: None` must match exactly one entry for the
    /// `Engine`, otherwise [`RuntimeError::AmbiguousRunner`] is
    /// returned. A missing entry is [`RuntimeError::RunnerNotFound`]
    /// and a `null` release on the requested `Channel` is
    /// [`RuntimeError::ChannelUnavailable`].
    ///
    /// # Errors
    ///
    /// Returns the selection errors described above.
    pub fn select_release(
        manifest: &RunnerManifest,
        engine: Engine,
        configuration: Option<&str>,
        channel: Channel,
    ) -> Result<(RunnerEntry, RunnerRelease), RuntimeError> {
        let candidates: Vec<&RunnerEntry> = manifest
            .runners
            .iter()
            .filter(|entry| entry.engine == engine)
            .filter(|entry| configuration.is_none_or(|want| entry.configuration == want))
            .collect();
        match candidates.as_slice() {
            [] => Err(RuntimeError::RunnerNotFound {
                detail: format!(
                    "no runner for engine {} configuration {}",
                    engine.as_str(),
                    configuration.unwrap_or("<any>")
                ),
            }),
            [only] => {
                let release = match channel {
                    Channel::Nightly => only.channels.nightly.clone(),
                    Channel::Verified => only.channels.verified.clone(),
                };
                release
                    .ok_or_else(|| RuntimeError::ChannelUnavailable {
                        runner_id: only.id.clone(),
                        channel: channel_name(channel).to_string(),
                    })
                    .map(|release| ((*only).clone(), release))
            }
            many => Err(RuntimeError::AmbiguousRunner {
                detail: format!(
                    "engine {} configuration {} matches {} runners: {}",
                    engine.as_str(),
                    configuration.unwrap_or("<any>"),
                    many.len(),
                    many.iter()
                        .map(|entry| entry.id.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
            }),
        }
    }

    /// Verifies the file at `path` against `release.sha256` when one
    /// is present; a release without a digest verifies trivially.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError::Sha256Mismatch`] when the streamed
    /// digest differs (compared case-insensitively), or
    /// [`RuntimeError::Io`] when the file cannot be read.
    pub async fn verify_artifact_sha256(
        path: &Path,
        release: &RunnerRelease,
    ) -> Result<(), RuntimeError> {
        let Some(expected) = &release.sha256 else {
            return Ok(());
        };
        let actual = sha256_hex(path).await?;
        if actual.eq_ignore_ascii_case(expected) {
            Ok(())
        } else {
            Err(RuntimeError::Sha256Mismatch {
                expected: expected.clone(),
                actual,
            })
        }
    }
}

const fn channel_name(channel: Channel) -> &'static str {
    match channel {
        Channel::Nightly => "nightly",
        Channel::Verified => "verified",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sha2::{Digest, Sha256};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use crate::downloader::to_hex;

    const SHA_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const SHA_B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    fn manifest_json() -> String {
        format!(
            r#"{{
  "schema": "strixd.runners.v1",
  "rocm_base": {{
    "target": "gfx1151",
    "source_index": "https://nightly.repo.amd.com/rocm/core/tarball/",
    "channels": {{"nightly": null, "verified": null}}
  }},
  "runners": [
    {{
      "id": "libosmos-rocm-gfx1151",
      "engine": "libosmos",
      "upstream_repo": "mrsirg97-rgb/libosmos",
      "configuration": "rocm-gfx1151",
      "recipe_dir": "runners/libosmos",
      "channels": {{
        "nightly": {{"version": "1.0.0", "url": "https://example.invalid/libosmos.deb", "sha256": "{SHA_A}"}},
        "verified": {{"version": "0.9.0", "url": "https://example.invalid/libosmos-stable.deb", "sha256": "{SHA_B}"}}
      }}
    }},
    {{
      "id": "llama-cpp-rocm-gfx1151",
      "engine": "llama-cpp",
      "upstream_repo": "ggml-org/llama.cpp",
      "configuration": "rocm-gfx1151",
      "recipe_dir": "runners/llama-cpp",
      "channels": {{"nightly": null, "verified": null}}
    }},
    {{
      "id": "llama-cpp-vulkan",
      "engine": "llama-cpp",
      "upstream_repo": "ggml-org/llama.cpp",
      "configuration": "vulkan",
      "recipe_dir": "runners/llama-cpp",
      "channels": {{
        "nightly": {{"version": "2.0.0", "url": "https://example.invalid/llama-vulkan.deb", "sha256": "{SHA_B}"}},
        "verified": null
      }}
    }}
  ]
}}"#
        )
    }

    fn manifest() -> RunnerManifest {
        RunnerManifest::from_json(&manifest_json()).expect("fixture manifest")
    }

    #[test]
    fn select_release_picks_nightly_and_verified_channels() {
        let manifest = manifest();
        let (entry, release) = RunnerRegistryClient::select_release(
            &manifest,
            Engine::Libosmos,
            None,
            Channel::Nightly,
        )
        .expect("nightly libosmos");
        assert_eq!(entry.id, "libosmos-rocm-gfx1151");
        assert_eq!(release.version.as_deref(), Some("1.0.0"));
        assert_eq!(release.sha256.as_deref(), Some(SHA_A));

        let (_, release) = RunnerRegistryClient::select_release(
            &manifest,
            Engine::Libosmos,
            Some("rocm-gfx1151"),
            Channel::Verified,
        )
        .expect("verified libosmos");
        assert_eq!(release.version.as_deref(), Some("0.9.0"));
        assert_eq!(release.sha256.as_deref(), Some(SHA_B));
    }

    #[test]
    fn select_release_missing_channel_and_ambiguous_engine_error() {
        let manifest = manifest();
        let error = RunnerRegistryClient::select_release(
            &manifest,
            Engine::LlamaCpp,
            Some("rocm-gfx1151"),
            Channel::Nightly,
        )
        .expect_err("null nightly release must fail");
        assert!(
            matches!(&error, RuntimeError::ChannelUnavailable { runner_id, channel }
                if runner_id == "llama-cpp-rocm-gfx1151" && channel == "nightly"),
            "got {error:?}"
        );

        let error = RunnerRegistryClient::select_release(
            &manifest,
            Engine::LlamaCpp,
            None,
            Channel::Nightly,
        )
        .expect_err("two llama configurations must be ambiguous");
        assert!(
            matches!(error, RuntimeError::AmbiguousRunner { .. }),
            "got {error:?}"
        );

        let (entry, _) = RunnerRegistryClient::select_release(
            &manifest,
            Engine::LlamaCpp,
            Some("vulkan"),
            Channel::Nightly,
        )
        .expect("vulkan disambiguates");
        assert_eq!(entry.id, "llama-cpp-vulkan");

        let error =
            RunnerRegistryClient::select_release(&manifest, Engine::Gufo, None, Channel::Nightly)
                .expect_err("absent engine must fail");
        assert!(
            matches!(error, RuntimeError::RunnerNotFound { .. }),
            "got {error:?}"
        );
    }

    fn sha256_of(bytes: &[u8]) -> String {
        let mut hasher = Sha256::new();
        hasher.update(bytes);
        to_hex(&hasher.finalize())
    }

    #[tokio::test]
    async fn verify_artifact_sha256_match_mismatch_and_absent_digest() {
        let root = std::env::temp_dir().join(format!(
            "strixd-registry-sha-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        tokio::fs::create_dir_all(&root).await.expect("temp root");
        let path = root.join("artifact.bin");
        let payload = b"runner artifact payload";
        tokio::fs::write(&path, payload)
            .await
            .expect("write artifact");
        let good = RunnerRelease {
            version: Some("1.0.0".to_string()),
            url: Some("https://example.invalid/a.deb".to_string()),
            sha256: Some(sha256_of(payload).to_uppercase()),
        };
        RunnerRegistryClient::verify_artifact_sha256(&path, &good)
            .await
            .expect("matching uppercase digest verifies");

        let bad = RunnerRelease {
            sha256: Some(sha256_of(b"other payload")),
            ..good.clone()
        };
        let error = RunnerRegistryClient::verify_artifact_sha256(&path, &bad)
            .await
            .expect_err("mismatched digest must fail");
        assert!(
            matches!(&error, RuntimeError::Sha256Mismatch { expected, actual }
                if expected == &sha256_of(b"other payload") && actual == &sha256_of(payload)),
            "got {error:?}"
        );

        let absent = RunnerRelease::default();
        RunnerRegistryClient::verify_artifact_sha256(&path, &absent)
            .await
            .expect("absent digest verifies trivially");
        let _ = tokio::fs::remove_dir_all(&root).await;
    }

    async fn serve_once(body: String) -> (String, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind mock");
        let addr = listener.local_addr().expect("mock addr");
        let handle = tokio::spawn(async move {
            if let Ok((mut socket, _)) = listener.accept().await {
                let mut request = [0_u8; 2048];
                let _ = socket.read(&mut request).await;
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = socket.write_all(response.as_bytes()).await;
                let _ = socket.flush().await;
            }
        });
        (format!("http://{addr}/runners.json"), handle)
    }

    #[tokio::test]
    async fn fetch_manifest_parses_served_json_and_rejects_bad_inputs() {
        let client = RunnerRegistryClient::with_client_unchecked(reqwest::Client::new());
        let (url, handle) = serve_once(manifest_json()).await;
        let fetched = client.fetch_manifest(&url).await.expect("fetch manifest");
        assert_eq!(fetched.runners.len(), 3);
        handle.abort();

        let error = client
            .fetch_manifest("ftp://127.0.0.1/runners.json")
            .await
            .expect_err("ftp url must be rejected");
        assert!(
            matches!(error, RuntimeError::InvalidUrl(_)),
            "got {error:?}"
        );

        let (url, handle) = serve_once("not json".to_string()).await;
        let error = client
            .fetch_manifest(&url)
            .await
            .expect_err("invalid manifest body must fail");
        assert!(
            matches!(error, RuntimeError::InvalidManifest(_)),
            "got {error:?}"
        );
        handle.abort();
    }
}
