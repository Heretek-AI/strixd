//! `Runner` registry client: fetches `runners.json`, selects a
//! `RunnerRelease` by `Engine`/`Channel`, and verifies artifact
//! `SHA-256` digests. URL validation, DNS policy, and the redirect
//! policy are shared with the `Tier Store` downloader (public
//! `https://` only, never a downgrade redirect).

use std::path::Path;

use strixd_core::budget::{UPSTREAM_CONNECT_TIMEOUT, UPSTREAM_READ_IDLE};
use strixd_core::{Channel, Engine, RunnerEntry, RunnerManifest, RunnerRelease};

use crate::downloader::{
    public_only_resolver, redirect_policy, sha256_hex, validate_download_url,
    validate_download_url_for_tests,
};
use crate::error::RuntimeError;

/// Client for the `strixd.runners.v1` registry manifest.
#[derive(Debug, Clone)]
pub struct RunnerRegistryClient {
    client: reqwest::Client,
    allow_loopback_for_tests: bool,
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
        let client = builder
            .dns_resolver(public_only_resolver())
            .redirect(redirect_policy())
            .build()?;
        Ok(Self {
            client,
            allow_loopback_for_tests: false,
        })
    }

    /// Creates a client from an already-built client WITHOUT any
    /// redirect-policy guarantee (test seam only; production callers
    /// must use [`Self::new`] or [`Self::with_default_client`]).
    #[must_use]
    pub const fn with_client_unchecked(client: reqwest::Client) -> Self {
        Self {
            client,
            allow_loopback_for_tests: true,
        }
    }

    /// Creates a client mirroring the downloader policy: the
    /// shared upstream connect/read-idle budgets
    /// (`strixd_core::budget`, S-06), the public-only DNS resolver,
    /// and the shared no-downgrade redirect policy.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError::Http`] when the client cannot be built.
    pub fn with_default_client() -> Result<Self, RuntimeError> {
        let client = reqwest::Client::builder()
            .connect_timeout(UPSTREAM_CONNECT_TIMEOUT)
            .read_timeout(UPSTREAM_READ_IDLE)
            .dns_resolver(public_only_resolver())
            .redirect(redirect_policy())
            .build()?;
        Ok(Self {
            client,
            allow_loopback_for_tests: false,
        })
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
        let parsed = if self.allow_loopback_for_tests {
            validate_download_url_for_tests(url)?
        } else {
            validate_download_url(url)?
        };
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
    /// After the single entry and a populated release are picked
    /// (a `null` release is [`RuntimeError::ChannelUnavailable`]
    /// and the floor is never evaluated), the S-35
    /// `supports.min_build` floor applies: refusal is
    /// [`RuntimeError::RunnerBuildBelowFloor`] only when the
    /// release `version` carries a llama.cpp-style `b<N>` build
    /// (sibling `BUILD_RE` rule, see
    /// `version_build_number`) that parses strictly below the
    /// floor. A version with no parseable `b<N>` — date, semver,
    /// or `HEAD`-sha shaped — passes the floor check, mirroring
    /// the sibling publication gate (`_floor_errors`).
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
                let release = release.ok_or_else(|| RuntimeError::ChannelUnavailable {
                    runner_id: only.id.clone(),
                    channel: channel_name(channel).to_string(),
                })?;
                if let Some(floor) = only
                    .supports
                    .as_ref()
                    .and_then(|supports| supports.min_build)
                    && let Some(VersionBuild::Parsed(actual)) =
                        release.version.as_deref().map(version_build_number)
                    && actual < floor
                {
                    return Err(RuntimeError::RunnerBuildBelowFloor {
                        runner_id: only.id.clone(),
                        required: floor,
                        actual,
                    });
                }
                Ok(((*only).clone(), release))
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

/// Outcome of extracting a llama.cpp-style `b<N>` build from a
/// release `version` (see [`version_build_number`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum VersionBuild {
    /// No word-boundary `b<N>` pattern is present.
    NoMatch,
    /// A `b<N>` pattern matched but its digit run overflows
    /// `u64` — overflow-as-above-floor (satisfies any floor).
    Overflow,
    /// A `b<N>` pattern matched and parsed.
    Parsed(u64),
}

/// Extracts the llama.cpp-style `b<N>` build from a release
/// `version`, mirroring the sibling publication gate's
/// `BUILD_RE = (?<![A-Za-z0-9])b(\d+)(?![A-Za-z0-9])` bit-compatibly
/// (regex-free): the leftmost `b` preceded by start-or-non-
/// alphanumeric and followed by a run of ASCII digits then
/// end-or-non-alphanumeric. Returns [`VersionBuild::NoMatch`]
/// when no such build is present (date/semver/`HEAD`-sha
/// versions — the floor check then passes, exactly as the
/// sibling `_floor_errors` skips a non-match),
/// [`VersionBuild::Overflow`] when a matched digit run
/// overflows `u64` (the match counts as satisfying any
/// `min_build`, as the sibling's arbitrary-precision `int`
/// compare would), and [`VersionBuild::Parsed`] for a parsed
/// build.
fn version_build_number(version: &str) -> VersionBuild {
    let bytes = version.as_bytes();
    for (index, byte) in bytes.iter().enumerate() {
        if *byte != b'b' {
            continue;
        }
        if index > 0 && bytes[index - 1].is_ascii_alphanumeric() {
            continue;
        }
        let digits_start = index + 1;
        let mut digits_end = digits_start;
        while digits_end < bytes.len() && bytes[digits_end].is_ascii_digit() {
            digits_end += 1;
        }
        if digits_end == digits_start {
            continue;
        }
        if digits_end < bytes.len() && bytes[digits_end].is_ascii_alphanumeric() {
            continue;
        }
        // All bytes in the run are ASCII digits, so slicing is safe.
        return match version[digits_start..digits_end].parse::<u64>() {
            Ok(parsed) => VersionBuild::Parsed(parsed),
            Err(_) => VersionBuild::Overflow,
        };
    }
    VersionBuild::NoMatch
}

#[cfg(test)]
mod tests {
    use super::*;
    use sha2::{Digest, Sha256};
    use strixd_core::RunnerSupports;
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

    fn llama_rocm_manifest(
        supports: Option<RunnerSupports>,
        nightly: Option<RunnerRelease>,
    ) -> RunnerManifest {
        let mut manifest = manifest();
        let entry = manifest
            .runners
            .iter_mut()
            .find(|entry| entry.id == "llama-cpp-rocm-gfx1151")
            .expect("llama rocm entry");
        entry.supports = supports;
        entry.channels.nightly = nightly;
        manifest
    }

    fn release_with_version(version: Option<&str>) -> RunnerRelease {
        RunnerRelease {
            version: version.map(ToString::to_string),
            url: Some("https://example.invalid/llama.deb".to_string()),
            sha256: Some(SHA_A.to_string()),
        }
    }

    fn supports_with_min_build(min_build: Option<u64>) -> RunnerSupports {
        RunnerSupports {
            draft_kinds: vec![],
            min_build,
            accel: None,
            prompt_cache: None,
        }
    }

    fn select_llama_rocm(
        manifest: &RunnerManifest,
    ) -> Result<(RunnerEntry, RunnerRelease), RuntimeError> {
        RunnerRegistryClient::select_release(
            manifest,
            Engine::LlamaCpp,
            Some("rocm-gfx1151"),
            Channel::Nightly,
        )
    }

    #[test]
    fn select_release_refuses_build_below_supports_floor() {
        // S-35 Depth-0 ruling: matched b999 < min_build 1000 refuses,
        // naming the entry and both builds.
        let manifest = llama_rocm_manifest(
            Some(supports_with_min_build(Some(1000))),
            Some(release_with_version(Some("b999"))),
        );
        let error = select_llama_rocm(&manifest).expect_err("b999 must be refused");
        assert!(
            matches!(&error, RuntimeError::RunnerBuildBelowFloor { runner_id, required, actual }
                if runner_id == "llama-cpp-rocm-gfx1151" && *required == 1000 && *actual == 999),
            "got {error:?}"
        );
        let message = error.to_string();
        assert!(
            message.contains("llama-cpp-rocm-gfx1151")
                && message.contains("b999")
                && message.contains("b1000"),
            "got {message}"
        );
    }

    #[test]
    fn select_release_allows_builds_at_and_above_supports_floor() {
        for version in ["b1000", "b1001"] {
            let manifest = llama_rocm_manifest(
                Some(supports_with_min_build(Some(1000))),
                Some(release_with_version(Some(version))),
            );
            let (entry, release) =
                select_llama_rocm(&manifest).unwrap_or_else(|err| panic!("{version}: {err:?}"));
            assert_eq!(entry.id, "llama-cpp-rocm-gfx1151");
            assert_eq!(release.version.as_deref(), Some(version));
        }
    }

    #[test]
    fn select_release_floor_passes_without_parseable_build() {
        // Depth-0 ruling (mirrors the sibling gate `_floor_errors`):
        // no word-boundary b<N> match — date, semver, missing
        // version, or alphanumerically-glued `b` — never refuses.
        for version in [
            Some("2026.1"),
            Some("v1.2.3"),
            Some("xb123"),
            Some("b123x"),
            None,
        ] {
            let manifest = llama_rocm_manifest(
                Some(supports_with_min_build(Some(1000))),
                Some(release_with_version(version)),
            );
            let (_, release) = select_llama_rocm(&manifest)
                .unwrap_or_else(|err| panic!("version {version:?}: {err:?}"));
            assert_eq!(release.version.as_deref(), version);
        }
        // Overflow-as-above-floor: a 30-digit run cannot parse as
        // u64 and counts as satisfying the floor (sibling int
        // compare would find it far above).
        let huge = format!("b{}", "9".repeat(30));
        let manifest = llama_rocm_manifest(
            Some(supports_with_min_build(Some(1000))),
            Some(release_with_version(Some(&huge))),
        );
        select_llama_rocm(&manifest).expect("overflowing build number must pass");
    }

    #[test]
    fn select_release_without_floor_passes_any_build() {
        for supports in [None, Some(supports_with_min_build(None))] {
            let manifest = llama_rocm_manifest(supports, Some(release_with_version(Some("b1"))));
            select_llama_rocm(&manifest).expect("no floor must pass any build");
        }
    }

    #[test]
    fn select_release_null_channel_never_evaluates_floor() {
        let manifest = llama_rocm_manifest(Some(supports_with_min_build(Some(1000))), None);
        let error = select_llama_rocm(&manifest).expect_err("null nightly must fail");
        assert!(
            matches!(&error, RuntimeError::ChannelUnavailable { runner_id, channel }
                if runner_id == "llama-cpp-rocm-gfx1151" && channel == "nightly"),
            "got {error:?}"
        );
    }

    #[test]
    fn version_build_number_matches_sibling_regex_boundaries() {
        // Sibling BUILD_RE `(?<![A-Za-z0-9])b(\d+)(?![A-Za-z0-9])`, leftmost.
        for (version, expected) in [
            ("b42", 42),
            ("nightly-b42", 42),
            ("b42-nightly", 42),
            ("v1.2.3-b7", 7),
            ("b007", 7),
            ("b42-b9", 42),
        ] {
            assert_eq!(
                version_build_number(version),
                VersionBuild::Parsed(expected),
                "{version:?}"
            );
        }
        for version in ["ab42", "b42x", "xb123", "b123x", "1.2.3", "", "b", "b12b34"] {
            assert_eq!(
                version_build_number(version),
                VersionBuild::NoMatch,
                "{version:?}"
            );
        }
        let huge = format!("b{}", "9".repeat(30));
        assert_eq!(
            version_build_number(&huge),
            VersionBuild::Overflow,
            "overflow match"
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

    #[tokio::test]
    async fn fetch_manifest_rejects_loopback_under_production_policy() {
        let client = RunnerRegistryClient::new(reqwest::Client::builder()).expect("client");
        let (url, handle) = serve_once(manifest_json()).await;
        let error = client
            .fetch_manifest(&url)
            .await
            .expect_err("loopback manifest URL must be rejected in production");
        assert!(
            matches!(error, RuntimeError::InvalidUrl(_)),
            "got {error:?}"
        );
        handle.abort();
    }
}
