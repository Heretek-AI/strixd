//! `Tier Store` path resolution with strict containment.
//!
//! A `Recipe` artifact is destined for exactly one of the two configured
//! `Tier Store` roots: `model_dir` for general weights, or
//! `nvme_tier_dir` for high-throughput `NVMe` artifacts. The destination
//! file name is the final path segment of the artifact `source` (see
//! [`destination_filename`]); resolution never creates directories other
//! than the two configured roots themselves, and the returned path is
//! always inside the canonicalized root.

use std::path::{Component, Path, PathBuf};

use strixd_core::{ArtifactTier, RecipeArtifact, TierStore};

use crate::error::RuntimeError;

/// Resolves `Recipe` artifacts to contained paths inside the `Tier Store`.
#[derive(Debug, Clone)]
pub struct TierStoreManager {
    /// The `Tier Store` layout from configuration (`model_dir` and the
    /// optional `nvme_tier_dir`).
    pub store_config: TierStore,
}

impl TierStoreManager {
    /// Creates a manager for the given `Tier Store` configuration.
    #[must_use]
    pub const fn new(store_config: TierStore) -> Self {
        Self { store_config }
    }

    /// Path of the in-progress `.part` file for a finished destination.
    #[must_use]
    pub fn part_path(dest: &Path) -> PathBuf {
        part_path(dest)
    }

    /// Final destination path (the destination itself; [`part_path`]
    /// files are atomically renamed onto it).
    #[must_use]
    pub fn final_path(dest: &Path) -> PathBuf {
        final_path(dest)
    }

    /// Resolves `artifact` to its contained destination path.
    ///
    /// The configured root for the artifact's tier is created if missing
    /// (only the root itself — no other directory is created here),
    /// canonicalized with `realpath`, and every existing component of
    /// the final path is `lstat`-ed (never an `exists()` early return).
    /// A final component that already exists as a symlink is rejected
    /// outright, so a symlink planted in the root can never redirect a
    /// download outside the `Tier Store`.
    /// Resolves an explicit literal file name inside the tier root.
    ///
    /// Unlike [`Self::resolve`], no source parsing happens: `@`,
    /// percent sequences, and other source syntax in `file_name`
    /// are preserved verbatim. The name must be a single plain
    /// component (no separators, `.`/`..`, empty, trailing `.part`)
    /// and containment/symlink checks match `resolve`.
    pub fn resolve_literal(
        &self,
        tier: ArtifactTier,
        file_name: &str,
    ) -> Result<PathBuf, RuntimeError> {
        let root = match tier {
            ArtifactTier::ModelDir => self.store_config.model_dir.clone(),
            ArtifactTier::NvmeTierDir => self
                .store_config
                .nvme_tier_dir
                .clone()
                .ok_or(RuntimeError::TierNotConfigured)?,
        };
        if file_name.is_empty()
            || file_name == "."
            || file_name == ".."
            || file_name.contains('/')
            || file_name.contains('\\')
            || file_name.contains('\0')
            || file_name.chars().any(char::is_control)
        {
            return Err(RuntimeError::PathEscape {
                path: PathBuf::from(file_name),
            });
        }
        #[allow(clippy::case_sensitive_file_extension_comparisons)]
        if file_name.ends_with(".part") {
            return Err(RuntimeError::PathEscape {
                path: PathBuf::from(file_name),
            });
        }
        std::fs::create_dir_all(&root)?;
        lstat_existing_components(&root)?;
        let canonical_root = std::fs::canonicalize(&root)?;
        if !std::fs::metadata(&canonical_root)?.is_dir() {
            return Err(RuntimeError::PathEscape {
                path: canonical_root,
            });
        }
        let dest = canonical_root.join(file_name);
        let rel = dest
            .strip_prefix(&canonical_root)
            .map_err(|_| RuntimeError::PathEscape { path: dest.clone() })?;
        ensure_contained_rel(rel, file_name, &dest)?;
        match std::fs::symlink_metadata(&dest) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                Err(RuntimeError::SymlinkRejected { path: dest })
            }
            Ok(metadata) if !metadata.is_file() => Err(RuntimeError::PathEscape { path: dest }),
            Ok(_) => Ok(dest),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(dest),
            Err(error) => Err(error.into()),
        }
    }

    /// Resolves an artifact to its contained destination path for
    /// launching (catalog model-path derivation only).
    ///
    /// Unlike [`Self::resolve`] (download destinations, file-only),
    /// a destination that already exists may be a regular file
    /// **or a directory**: some `Engine`s serve from a pack
    /// directory (e.g. `libosmos` `local://pack` installed as one
    /// directory), and `LaunchRequest::model_path` documents the
    /// pack directory for `libosmos`. Containment and symlink
    /// rules are identical to `resolve`: the final component may
    /// not be a symlink, every existing component is `lstat`-ed,
    /// and the destination stays inside the canonicalized tier
    /// root. A missing destination still resolves (the download
    /// path), so boot never creates it here.
    pub fn resolve_launch_path(&self, artifact: &RecipeArtifact) -> Result<PathBuf, RuntimeError> {
        self.resolve_inner(artifact, false)
    }

    /// Resolves a download destination: the destination must be a
    /// regular file (or not exist yet) — never a directory.
    pub fn resolve(&self, artifact: &RecipeArtifact) -> Result<PathBuf, RuntimeError> {
        self.resolve_inner(artifact, true)
    }

    fn resolve_inner(
        &self,
        artifact: &RecipeArtifact,
        file_only: bool,
    ) -> Result<PathBuf, RuntimeError> {
        let root = match artifact.tier {
            ArtifactTier::ModelDir => self.store_config.model_dir.clone(),
            ArtifactTier::NvmeTierDir => self
                .store_config
                .nvme_tier_dir
                .clone()
                .ok_or(RuntimeError::TierNotConfigured)?,
        };
        let filename = destination_filename(&artifact.source)?;
        // Reserve the staging namespace: a final artifact literally
        // named `<name>.part` would collide with `<name>`'s staging
        // file (truncation + rename-away of a completed artifact).
        #[allow(clippy::case_sensitive_file_extension_comparisons)]
        if filename.ends_with(".part") {
            return Err(RuntimeError::PathEscape {
                path: PathBuf::from(&artifact.source),
            });
        }
        // Only the two configured roots themselves may be created here.
        std::fs::create_dir_all(&root)?;
        // `lstat` every existing component of the configured root and
        // reject any component that is neither a directory nor a
        // symlink-to-directory (symlinked ancestors are legitimate,
        // e.g. a symlinked temp parent; canonicalization below then
        // pins the real root). Non-directory components are escapes.
        lstat_existing_components(&root)?;
        let canonical_root = std::fs::canonicalize(&root)?;
        if !std::fs::metadata(&canonical_root)?.is_dir() {
            return Err(RuntimeError::PathEscape {
                path: canonical_root,
            });
        }
        let dest = canonical_root.join(&filename);
        let rel = dest
            .strip_prefix(&canonical_root)
            .map_err(|_| RuntimeError::PathEscape { path: dest.clone() })?;
        ensure_contained_rel(rel, &filename, &dest)?;
        match std::fs::symlink_metadata(&dest) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                Err(RuntimeError::SymlinkRejected { path: dest })
            }
            // Download destinations must stay files; launch paths
            // may also be pack directories (never other kinds).
            Ok(metadata) if file_only && !metadata.is_file() => {
                Err(RuntimeError::PathEscape { path: dest })
            }
            Ok(metadata) if !file_only && !metadata.is_file() && !metadata.is_dir() => {
                Err(RuntimeError::PathEscape { path: dest })
            }
            Ok(_) => Ok(dest),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(dest),
            Err(error) => Err(error.into()),
        }
    }
}

/// Path of the in-progress `.part` file for `dest` (same directory, with
/// `.part` appended to the full file name).
#[must_use]
pub fn part_path(dest: &Path) -> PathBuf {
    let mut os = dest.as_os_str().to_os_string();
    os.push(".part");
    PathBuf::from(os)
}

/// Final destination path for `dest` (identity: downloads rename the
/// `.part` file onto this path).
#[must_use]
pub fn final_path(dest: &Path) -> PathBuf {
    dest.to_path_buf()
}

/// Enforces the normalized-relative boundary: the relative path from the
/// canonical root must be exactly one normal file-name component — not
/// empty, not `..`, not absolute, and with no nested separators.
fn ensure_contained_rel(rel: &Path, filename: &str, dest: &Path) -> Result<(), RuntimeError> {
    let escape = || RuntimeError::PathEscape {
        path: dest.to_path_buf(),
    };
    if rel.as_os_str().is_empty()
        || rel == Path::new("..")
        || rel.starts_with("..")
        || rel.is_absolute()
    {
        return Err(escape());
    }
    let mut components = rel.components();
    match (components.next(), components.next()) {
        (Some(Component::Normal(name)), None) if name == filename => Ok(()),
        _ => Err(escape()),
    }
}

/// `lstat`s each existing component of `path`, stopping at the first
/// missing one. Every existing component must be a directory (or a
/// symlink, resolved later by canonicalization); a regular-file or
/// other non-directory component is a [`RuntimeError::PathEscape`].
fn lstat_existing_components(path: &Path) -> Result<(), RuntimeError> {
    let mut current = PathBuf::new();
    for component in path.components() {
        current.push(component.as_os_str());
        match std::fs::symlink_metadata(&current) {
            Ok(metadata) if metadata.is_dir() || metadata.file_type().is_symlink() => {}
            Ok(_) => {
                return Err(RuntimeError::PathEscape {
                    path: current.clone(),
                });
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error.into()),
        }
    }
    Ok(())
}

/// Derives the destination file name from an artifact `source`.
///
/// The scheme (`https://`, `hf://`, `local://`, …), query, and fragment
/// are stripped; an `@revision` suffix on the final segment is dropped;
/// the final segment is percent-decoded. Absolute sources, empty
/// segments, and any `..` segment (raw or percent-encoded) are rejected
/// with [`RuntimeError::PathEscape`] rather than silently flattened.
fn destination_filename(source: &str) -> Result<String, RuntimeError> {
    let escape = || RuntimeError::PathEscape {
        path: PathBuf::from(source),
    };
    if source.is_empty()
        || source.starts_with('/')
        || source.starts_with('\\')
        || source
            .chars()
            .any(|ch| ch.is_whitespace() || ch.is_control())
    {
        return Err(escape());
    }
    let after_scheme = match source.split_once("://") {
        Some((_, rest)) => rest,
        None => source,
    };
    let no_query = after_scheme.split(['?', '#']).next().unwrap_or_default();
    if no_query.is_empty() {
        return Err(escape());
    }
    // Strip an `hf://…@revision` suffix BEFORE basename selection:
    // slash-separated revisions (@refs/pr/1) must not leak their last
    // component as the file name. Mirrors hf_resolve_url (last `@`).
    let no_revision = if source.starts_with("hf://") {
        match no_query.rsplit_once('@') {
            Some((before, _revision)) => before,
            None => no_query,
        }
    } else {
        no_query
    };
    if no_revision.is_empty() {
        return Err(escape());
    }
    let segments: Vec<&str> = no_revision.split('/').collect();
    if segments
        .iter()
        .any(|segment| segment.is_empty() || *segment == "..")
    {
        return Err(escape());
    }
    // Percent-encoded traversal (`%2e%2e`, `%2f`) must be rejected in
    // every segment, not just the final one flattened into the root.
    for segment in &segments {
        let decoded = percent_decode(segment).ok_or_else(escape)?;
        if decoded == ".."
            || decoded.contains('/')
            || decoded.contains('\\')
            || decoded.contains('\0')
        {
            return Err(escape());
        }
    }
    let last = segments.last().ok_or_else(escape)?;
    let stem = last.split('@').next().unwrap_or_default();
    let decoded = percent_decode(stem).ok_or_else(escape)?;
    if decoded.is_empty()
        || decoded == "."
        || decoded == ".."
        || decoded.contains('/')
        || decoded.contains('\\')
        || decoded.contains('\0')
        || decoded.chars().any(char::is_control)
    {
        return Err(escape());
    }
    Ok(decoded)
}

/// Percent-decodes one path segment (`%XX` hex byte sequences; `+` is a
/// literal plus in a path segment, not a space). Returns `None` on a
/// malformed escape or invalid `UTF-8`.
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    fn temp_root(tag: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |duration| duration.as_nanos());
        let count = COUNTER.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!(
            "strixd-runtime-tier-{tag}-{}-{nanos}-{count}",
            std::process::id()
        ))
    }

    fn artifact(source: &str, tier: ArtifactTier) -> RecipeArtifact {
        RecipeArtifact {
            kind: "weights".to_string(),
            tier,
            source: source.to_string(),
            revision: None,
            sha256: None,
        }
    }

    fn manager(model_dir: PathBuf, nvme_tier_dir: Option<PathBuf>) -> TierStoreManager {
        TierStoreManager::new(TierStore {
            model_dir,
            nvme_tier_dir,
        })
    }

    #[test]
    fn resolve_derives_basename_for_https_hf_and_local_sources() {
        let root = temp_root("basename");
        let mgr = manager(root.clone(), None);
        let https = mgr
            .resolve(&artifact(
                "https://example.com/models/model.gguf?token=x",
                ArtifactTier::ModelDir,
            ))
            .expect("https resolve");
        assert_eq!(
            https.file_name().expect("file name"),
            std::ffi::OsStr::new("model.gguf")
        );
        let hf = mgr
            .resolve(&artifact(
                "hf://owner/repo/models/model.gguf@v1.2",
                ArtifactTier::ModelDir,
            ))
            .expect("hf resolve");
        assert_eq!(
            hf.file_name().expect("file name"),
            std::ffi::OsStr::new("model.gguf")
        );
        // Slash-shaped revision stripping: basename must be the model
        // file, never the revision's last component ("1").
        let hf_slash = mgr
            .resolve(&artifact(
                "hf://o/r/model.gguf@refs/pr/1",
                ArtifactTier::ModelDir,
            ))
            .expect("hf slash resolve");
        assert_eq!(
            hf_slash.file_name().expect("file name"),
            std::ffi::OsStr::new("model.gguf")
        );
        // Staging namespace reserved: *.part destinations rejected.
        for source in [
            "https://example.com/model.gguf.part",
            "hf://o/r/model.gguf.part@v1",
        ] {
            let err = mgr
                .resolve(&artifact(source, ArtifactTier::ModelDir))
                .expect_err(".part destination must be rejected");
            assert!(
                matches!(err, RuntimeError::PathEscape { .. }),
                "{source} gave {err:?}"
            );
        }
        let local = mgr
            .resolve(&artifact(
                "local://weights/my%20model.gguf",
                ArtifactTier::ModelDir,
            ))
            .expect("local resolve");
        assert_eq!(
            local.file_name().expect("file name"),
            std::ffi::OsStr::new("my model.gguf")
        );
        let canonical = std::fs::canonicalize(&root).expect("canonical root");
        assert!(https.starts_with(&canonical));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn resolve_launch_path_allows_pack_directory_but_download_resolve_stays_file_only() {
        // Regression (CodeRabbit #93 finding 0): `libosmos` pack
        // artifacts install as a DIRECTORY (`local://pack` ->
        // model_dir/pack). Download resolution must keep rejecting
        // it, launch resolution must accept it.
        let root = temp_root("packdir");
        std::fs::create_dir_all(&root).expect("create tier root");
        let canonical_root = std::fs::canonicalize(&root).expect("canonical root");
        let pack_dir = canonical_root.join("pack");
        std::fs::create_dir_all(pack_dir.join("nested")).expect("create pack dir");
        let mgr = manager(root.clone(), None);
        let pack_artifact = artifact("local://pack", ArtifactTier::ModelDir);

        let launch = mgr
            .resolve_launch_path(&pack_artifact)
            .expect("pack directory launch path");
        assert_eq!(launch, pack_dir);
        assert!(launch.is_dir());

        let err = mgr
            .resolve(&pack_artifact)
            .expect_err("download resolve must stay file-only");
        assert!(matches!(err, RuntimeError::PathEscape { .. }), "{err:?}");

        // Regular files still resolve for launch; missing
        // destinations still resolve (download path) for both.
        std::fs::write(canonical_root.join("model.gguf"), b"weights").expect("write weights");
        let file_artifact = artifact("local://model.gguf", ArtifactTier::ModelDir);
        assert_eq!(
            mgr.resolve_launch_path(&file_artifact)
                .expect("file launch path"),
            canonical_root.join("model.gguf")
        );
        let missing_artifact = artifact("local://missing-pack", ArtifactTier::ModelDir);
        assert_eq!(
            mgr.resolve_launch_path(&missing_artifact)
                .expect("missing launch path resolves"),
            canonical_root.join("missing-pack")
        );

        // Symlink escape stays rejected for launch paths too.
        let outside = temp_root("pack-outside");
        std::fs::create_dir_all(&outside).expect("create outside root");
        std::fs::write(outside.join("secret"), b"x").expect("write outside secret");
        #[cfg(unix)]
        std::os::unix::fs::symlink(outside.join("secret"), canonical_root.join("evil"))
            .expect("plant symlink");
        #[cfg(unix)]
        {
            let evil_artifact = artifact("local://evil", ArtifactTier::ModelDir);
            let err = mgr
                .resolve_launch_path(&evil_artifact)
                .expect_err("symlinked launch destination must be rejected");
            assert!(
                matches!(err, RuntimeError::SymlinkRejected { .. }),
                "{err:?}"
            );
        }
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&outside);
    }

    #[test]
    fn resolve_rejects_traversal_and_absolute_sources() {
        let root = temp_root("traversal");
        let mgr = manager(root.clone(), None);
        for source in [
            "../../etc/passwd",
            "../passwd",
            "/etc/passwd",
            "https://example.com/../../etc/passwd",
            "https://example.com/%2e%2e/passwd",
            "https://example.com/%2fetc%2fpasswd",
            "https://example.com/",
            "",
        ] {
            let err = mgr
                .resolve(&artifact(source, ArtifactTier::ModelDir))
                .expect_err("traversal must be rejected");
            assert!(
                matches!(err, RuntimeError::PathEscape { .. }),
                "{source} gave {err:?}"
            );
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn resolve_rejects_symlink_escape_in_root() {
        let root = temp_root("symlink");
        std::fs::create_dir_all(&root).expect("root");
        let outside = temp_root("outside");
        std::fs::create_dir_all(&outside).expect("outside dir");
        let outside_file = outside.join("secret.gguf");
        std::fs::write(&outside_file, b"secret").expect("outside file");
        std::os::unix::fs::symlink(&outside_file, root.join("model.gguf")).expect("plant symlink");
        let mgr = manager(root.clone(), None);
        let err = mgr
            .resolve(&artifact(
                "https://example.com/model.gguf",
                ArtifactTier::ModelDir,
            ))
            .expect_err("symlink escape must be rejected");
        assert!(
            matches!(err, RuntimeError::SymlinkRejected { .. }),
            "got {err:?}"
        );
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&outside);
    }

    #[test]
    fn resolve_nvme_tier_requires_configuration() {
        let root = temp_root("nvme");
        let nvme = temp_root("nvme-tier");
        let unconfigured = manager(root.clone(), None);
        let err = unconfigured
            .resolve(&artifact(
                "https://example.com/model.gguf",
                ArtifactTier::NvmeTierDir,
            ))
            .expect_err("unconfigured NVMe tier must fail");
        assert!(
            matches!(err, RuntimeError::TierNotConfigured),
            "got {err:?}"
        );
        let configured = manager(root.clone(), Some(nvme.clone()));
        let dest = configured
            .resolve(&artifact(
                "https://example.com/model.gguf",
                ArtifactTier::NvmeTierDir,
            ))
            .expect("configured NVMe resolve");
        let canonical_nvme = std::fs::canonicalize(&nvme).expect("canonical nvme root");
        assert!(dest.starts_with(&canonical_nvme), "dest {dest:?}");
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&nvme);
    }

    #[test]
    fn part_and_final_paths_share_directory() {
        let dest = Path::new("/tiers/models/model.gguf");
        assert_eq!(
            TierStoreManager::part_path(dest),
            PathBuf::from("/tiers/models/model.gguf.part")
        );
        assert_eq!(TierStoreManager::final_path(dest), dest);
        assert_eq!(part_path(dest), TierStoreManager::part_path(dest));
    }
}
