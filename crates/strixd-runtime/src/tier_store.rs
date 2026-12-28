//! `Tier Store` path resolution with strict containment.
//!
//! A `Recipe` artifact is destined for exactly one of the two configured
//! `Tier Store` roots: `model_dir` for general weights, or
//! `nvme_tier_dir` for high-throughput `NVMe` artifacts. New recipe-scoped
//! resolution places every artifact under a sanitized per-recipe subdir
//! (`<tier>/<sanitized-recipe-id>/<basename>`) so multi-file recipes cannot
//! collide on shared basenames (`mmproj-BF16.gguf`, local pack names).
//! Legacy flat paths remain readable for migration/backward compatibility;
//! [`TierStoreManager::migrate_legacy_artifact`] atomically moves a flat file
//! into its recipe-scoped directory. Resolution never follows symlinks and
//! always keeps the returned path inside the canonicalized root.

use std::path::{Component, Path, PathBuf};

use strixd_core::{ArtifactTier, RecipeArtifact, RecipeComponent, TierStore};

use crate::error::RuntimeError;

/// Result of migrating one flat legacy artifact into its recipe subdir.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MigrationOutcome {
    /// Legacy flat artifact existed and was atomically renamed into the
    /// recipe-scoped directory.
    Moved,
    /// The recipe-scoped destination already exists (nothing moved).
    AlreadyScoped,
    /// No legacy flat artifact exists (nothing to migrate).
    Missing,
    /// Both legacy and recipe-scoped destinations exist; left untouched
    /// for operator resolution rather than overwriting either file.
    Conflict,
}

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

    /// Sanitized, injective single-component subdirectory name for a
    /// `Recipe` id. Allowed characters pass through; everything else
    /// (including `/`) is percent-escaped so distinct recipe ids never
    /// collapse onto the same directory and traversal is impossible.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError::PathEscape`] when `recipe_id` is empty,
    /// `.`/`..`, or contains control characters.
    pub fn recipe_subdir(recipe_id: &str) -> Result<String, RuntimeError> {
        let escape = || RuntimeError::PathEscape {
            path: PathBuf::from(recipe_id),
        };
        if recipe_id.is_empty()
            || recipe_id == "."
            || recipe_id == ".."
            || recipe_id.chars().any(char::is_control)
        {
            return Err(escape());
        }
        let mut out = String::with_capacity(recipe_id.len());
        for byte in recipe_id.bytes() {
            if byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-') {
                out.push(byte as char);
            } else {
                use std::fmt::Write as _;
                let _ = write!(out, "%{byte:02X}");
            }
        }
        if out.is_empty() || out == "." || out == ".." {
            return Err(escape());
        }
        Ok(out)
    }

    /// Resolves a literal legacy flat file name inside the tier root
    /// (no source parsing; `@`, percent sequences preserved verbatim).
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError::PathEscape`] / [`RuntimeError::SymlinkRejected`]
    /// on invalid names or containment violations.
    pub fn resolve_literal(
        &self,
        tier: ArtifactTier,
        file_name: &str,
    ) -> Result<PathBuf, RuntimeError> {
        validate_staging_name(file_name, file_name)?;
        self.resolve_path(tier, None, file_name, true)
    }

    /// Resolves a literal file name inside a recipe-scoped subdir.
    ///
    /// # Errors
    ///
    /// Same containment/symlink rules as [`Self::resolve_literal`].
    pub fn resolve_recipe_literal(
        &self,
        recipe_id: &str,
        tier: ArtifactTier,
        file_name: &str,
    ) -> Result<PathBuf, RuntimeError> {
        validate_staging_name(file_name, file_name)?;
        let subdir = Self::recipe_subdir(recipe_id)?;
        self.resolve_path(tier, Some(&subdir), file_name, true)
    }

    /// Resolves an artifact to its legacy flat contained launch path.
    /// Kept for backward-compatible callers/tests and migration probes.
    ///
    /// # Errors
    ///
    /// Containment, tier, and path errors from [`RuntimeError`].
    pub fn resolve_launch_path(&self, artifact: &RecipeArtifact) -> Result<PathBuf, RuntimeError> {
        let filename = destination_filename(&artifact.source)?;
        validate_staging_name(&filename, &artifact.source)?;
        self.resolve_path(artifact.tier, None, &filename, false)
    }

    /// Resolves a legacy flat download destination (file-only).
    ///
    /// # Errors
    ///
    /// Containment, tier, and path errors from [`RuntimeError`].
    pub fn resolve(&self, artifact: &RecipeArtifact) -> Result<PathBuf, RuntimeError> {
        let filename = destination_filename(&artifact.source)?;
        validate_staging_name(&filename, &artifact.source)?;
        self.resolve_path(artifact.tier, None, &filename, true)
    }

    /// Resolves a recipe artifact to its contained **launch** path in the
    /// per-recipe subdir. If the scoped path does not exist yet but a
    /// legacy flat artifact does, the legacy flat path is returned so
    /// pre-migration downloads keep launching; otherwise the future scoped
    /// path is returned.
    ///
    /// # Errors
    ///
    /// Containment, tier, and path errors from [`RuntimeError`].
    pub fn resolve_recipe_artifact(
        &self,
        recipe_id: &str,
        artifact: &RecipeArtifact,
    ) -> Result<PathBuf, RuntimeError> {
        let filename = destination_filename(&artifact.source)?;
        validate_staging_name(&filename, &artifact.source)?;
        self.resolve_recipe_with_legacy(recipe_id, artifact.tier, &filename, false, true)
    }

    /// Resolves a recipe artifact to its contained **download** path
    /// (file-only, always recipe-scoped; never legacy flat).
    ///
    /// # Errors
    ///
    /// Containment, tier, and path errors from [`RuntimeError`].
    pub fn resolve_recipe_download(
        &self,
        recipe_id: &str,
        artifact: &RecipeArtifact,
    ) -> Result<PathBuf, RuntimeError> {
        let filename = destination_filename(&artifact.source)?;
        validate_staging_name(&filename, &artifact.source)?;
        self.resolve_recipe_with_legacy(recipe_id, artifact.tier, &filename, true, false)
    }

    /// Resolves an optional `RecipeComponent` (drafter/vision/overlay)
    /// for launch, defaulting an absent component tier to `model_dir`.
    ///
    /// # Errors
    ///
    /// Containment, tier, and path errors from [`RuntimeError`].
    pub fn resolve_recipe_component_launch(
        &self,
        recipe_id: &str,
        component: &RecipeComponent,
    ) -> Result<PathBuf, RuntimeError> {
        let tier = component.tier.unwrap_or(ArtifactTier::ModelDir);
        let filename = destination_filename(&component.source)?;
        validate_staging_name(&filename, &component.source)?;
        self.resolve_recipe_with_legacy(recipe_id, tier, &filename, false, true)
    }

    /// Resolves an optional `RecipeComponent` for download (file-only,
    /// always recipe-scoped, never legacy flat).
    ///
    /// # Errors
    ///
    /// Containment, tier, and path errors from [`RuntimeError`].
    pub fn resolve_recipe_component_download(
        &self,
        recipe_id: &str,
        component: &RecipeComponent,
    ) -> Result<PathBuf, RuntimeError> {
        let tier = component.tier.unwrap_or(ArtifactTier::ModelDir);
        let filename = destination_filename(&component.source)?;
        validate_staging_name(&filename, &component.source)?;
        self.resolve_recipe_with_legacy(recipe_id, tier, &filename, true, false)
    }

    /// Atomically migrates one legacy flat artifact into its recipe-scoped
    /// destination. Creates only the recipe subdir under the canonical tier
    /// root, refuses symlinks, and never overwrites an existing scoped file.
    ///
    /// # Errors
    ///
    /// Containment, tier, path, or filesystem rename errors.
    pub fn migrate_legacy_artifact(
        &self,
        recipe_id: &str,
        artifact: &RecipeArtifact,
    ) -> Result<MigrationOutcome, RuntimeError> {
        let filename = destination_filename(&artifact.source)?;
        validate_staging_name(&filename, &artifact.source)?;
        let subdir = Self::recipe_subdir(recipe_id)?;
        let legacy = self.resolve_path(artifact.tier, None, &filename, false)?;
        let scoped = self.resolve_path(artifact.tier, Some(&subdir), &filename, false)?;
        let legacy_exists = existence(&legacy)?;
        let scoped_exists = existence(&scoped)?;
        match (legacy_exists, scoped_exists) {
            (true, true) => Ok(MigrationOutcome::Conflict),
            (false, true) => Ok(MigrationOutcome::AlreadyScoped),
            (true, false) => {
                std::fs::rename(&legacy, &scoped)?;
                Ok(MigrationOutcome::Moved)
            }
            (false, false) => Ok(MigrationOutcome::Missing),
        }
    }

    fn resolve_recipe_with_legacy(
        &self,
        recipe_id: &str,
        tier: ArtifactTier,
        filename: &str,
        file_only: bool,
        allow_legacy_fallback: bool,
    ) -> Result<PathBuf, RuntimeError> {
        let subdir = Self::recipe_subdir(recipe_id)?;
        let scoped = self.resolve_path(tier, Some(&subdir), filename, file_only)?;
        if !allow_legacy_fallback || existence(&scoped)? {
            return Ok(scoped);
        }
        let legacy = self.resolve_path(tier, None, filename, file_only)?;
        if existence(&legacy)? {
            return Ok(legacy);
        }
        Ok(scoped)
    }

    fn resolve_path(
        &self,
        tier: ArtifactTier,
        subdir: Option<&str>,
        file_name: &str,
        file_only: bool,
    ) -> Result<PathBuf, RuntimeError> {
        validate_plain_name(file_name)?;
        if let Some(subdir) = subdir {
            validate_plain_name(subdir)?;
        }
        let root = match tier {
            ArtifactTier::ModelDir => self.store_config.model_dir.clone(),
            ArtifactTier::NvmeTierDir => self
                .store_config
                .nvme_tier_dir
                .clone()
                .ok_or(RuntimeError::TierNotConfigured)?,
        };
        strixd_core::fs_perms::create_dir_all_with_mode(
            &root,
            strixd_core::fs_perms::STATE_DIR_MODE,
        )?;
        lstat_existing_components(&root)?;
        let canonical_root = std::fs::canonicalize(&root)?;
        if !std::fs::metadata(&canonical_root)?.is_dir() {
            return Err(RuntimeError::PathEscape {
                path: canonical_root,
            });
        }
        let base = if let Some(subdir) = subdir {
            let candidate = canonical_root.join(subdir);
            let rel =
                candidate
                    .strip_prefix(&canonical_root)
                    .map_err(|_| RuntimeError::PathEscape {
                        path: candidate.clone(),
                    })?;
            ensure_contained_rel(rel, &[subdir], &candidate)?;
            match std::fs::symlink_metadata(&candidate) {
                Ok(metadata) if metadata.file_type().is_symlink() => {
                    return Err(RuntimeError::SymlinkRejected { path: candidate });
                }
                Ok(metadata) if metadata.is_dir() => {}
                Ok(_) => {
                    return Err(RuntimeError::PathEscape { path: candidate });
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    match strixd_core::fs_perms::create_dir_with_mode(
                        &candidate,
                        strixd_core::fs_perms::STATE_DIR_MODE,
                    ) {
                        Ok(()) => {}
                        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                            match std::fs::symlink_metadata(&candidate) {
                                Ok(metadata)
                                    if metadata.is_dir() && !metadata.file_type().is_symlink() => {}
                                Ok(metadata) if metadata.file_type().is_symlink() => {
                                    return Err(RuntimeError::SymlinkRejected { path: candidate });
                                }
                                _ => return Err(RuntimeError::PathEscape { path: candidate }),
                            }
                        }
                        Err(error) => return Err(error.into()),
                    }
                }
                Err(error) => return Err(error.into()),
            }
            candidate
        } else {
            canonical_root.clone()
        };
        let dest = base.join(file_name);
        let rel = dest
            .strip_prefix(&canonical_root)
            .map_err(|_| RuntimeError::PathEscape { path: dest.clone() })?;
        let expected: Vec<&str> = match subdir {
            Some(subdir) => vec![subdir, file_name],
            None => vec![file_name],
        };
        ensure_contained_rel(rel, &expected, &dest)?;
        match std::fs::symlink_metadata(&dest) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                Err(RuntimeError::SymlinkRejected { path: dest })
            }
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

fn validate_plain_name(name: &str) -> Result<(), RuntimeError> {
    if name.is_empty()
        || name == "."
        || name == ".."
        || name.contains('/')
        || name.contains('\\')
        || name.contains('\0')
        || name.chars().any(char::is_control)
    {
        return Err(RuntimeError::PathEscape {
            path: PathBuf::from(name),
        });
    }
    Ok(())
}

fn validate_staging_name(filename: &str, source: &str) -> Result<(), RuntimeError> {
    #[allow(clippy::case_sensitive_file_extension_comparisons)]
    if filename.ends_with(".part") {
        return Err(RuntimeError::PathEscape {
            path: PathBuf::from(source),
        });
    }
    Ok(())
}

fn existence(path: &Path) -> Result<bool, RuntimeError> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() => Err(RuntimeError::SymlinkRejected {
            path: path.to_path_buf(),
        }),
        Ok(_) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.into()),
    }
}

/// Enforces the normalized-relative boundary: `rel` must be exactly the
/// expected sequence of normal file-name components (one flat name or
/// `<recipe-subdir>/<filename>`), never empty, `..`, absolute, or nested
/// beyond the expected depth.
fn ensure_contained_rel(rel: &Path, expected: &[&str], dest: &Path) -> Result<(), RuntimeError> {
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
    let components: Vec<&std::ffi::OsStr> = rel
        .components()
        .map(|component| match component {
            Component::Normal(name) => Some(name),
            _ => None,
        })
        .collect::<Option<Vec<_>>>()
        .ok_or_else(escape)?;
    if components.len() != expected.len() {
        return Err(escape());
    }
    for (component, want) in components.iter().zip(expected) {
        if *component != std::ffi::OsStr::new(want) {
            return Err(escape());
        }
    }
    Ok(())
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

    #[test]
    fn recipe_subdirs_are_sanitized_injective_and_collision_free() {
        assert_eq!(
            TierStoreManager::recipe_subdir("gufo/qwen4-35b-a3b").expect("subdir"),
            "gufo%2Fqwen4-35b-a3b"
        );
        assert_ne!(
            TierStoreManager::recipe_subdir("a/b-c").expect("subdir1"),
            TierStoreManager::recipe_subdir("a-b/c").expect("subdir2")
        );
        for bad in ["", ".", "..", "a\nb"] {
            assert!(
                matches!(
                    TierStoreManager::recipe_subdir(bad),
                    Err(RuntimeError::PathEscape { .. })
                ),
                "{bad:?} must be rejected"
            );
        }
        let root = temp_root("recipe-subdir");
        let mgr = manager(root.clone(), None);
        let shared = artifact("hf://owner/repo/mmproj-BF16.gguf", ArtifactTier::ModelDir);
        let first = mgr
            .resolve_recipe_download("gufo/qwen3.8-27b", &shared)
            .expect("first scoped path");
        let second = mgr
            .resolve_recipe_download("gufo/qwen4-35b-a3b", &shared)
            .expect("second scoped path");
        assert_ne!(first, second, "shared basenames must not collide");
        let canonical = std::fs::canonicalize(&root).expect("canonical root");
        assert!(first.starts_with(&canonical));
        assert!(second.starts_with(&canonical));
        assert_eq!(first.file_name().expect("file name"), "mmproj-BF16.gguf");
        assert!(first.parent().expect("parent").is_dir());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn resolve_recipe_component_and_legacy_fallback() {
        let root = temp_root("component");
        let nvme = temp_root("component-nvme");
        let mgr = manager(root.clone(), Some(nvme.clone()));
        let component = strixd_core::RecipeComponent {
            tier: Some(ArtifactTier::ModelDir),
            source: "hf://owner/repo/drafter.gguf@v1".to_string(),
            revision: None,
            sha256: None,
        };
        let scoped = mgr
            .resolve_recipe_component_launch("project-maya/inkling", &component)
            .expect("component scoped");
        let canonical = std::fs::canonicalize(&root).expect("canonical");
        assert!(scoped.starts_with(canonical.join("project-maya%2Finkling")));
        assert_eq!(scoped.file_name().expect("name"), "drafter.gguf");

        // Legacy flat file exists: launch resolution falls back to it
        // while download resolution stays recipe-scoped.
        std::fs::write(canonical.join("drafter.gguf"), b"legacy").expect("legacy file");
        let launch = mgr
            .resolve_recipe_component_launch("project-maya/inkling", &component)
            .expect("legacy launch fallback");
        assert_eq!(launch, canonical.join("drafter.gguf"));
        let download = mgr
            .resolve_recipe_component_download("project-maya/inkling", &component)
            .expect("scoped download");
        assert!(download.starts_with(canonical.join("project-maya%2Finkling")));
        // Default component tier is model_dir.
        let no_tier = strixd_core::RecipeComponent {
            tier: None,
            source: "local://overlay.gguf".to_string(),
            revision: None,
            sha256: None,
        };
        let overlay = mgr
            .resolve_recipe_component_launch("project-maya/inkling", &no_tier)
            .expect("default tier");
        assert!(overlay.starts_with(canonical.join("project-maya%2Finkling")));
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&nvme);
    }

    #[test]
    fn migrate_legacy_artifact_moves_atomically_and_reports_outcomes() {
        let root = temp_root("migrate");
        let mgr = manager(root.clone(), None);
        let artifact = artifact(
            "hf://owner/repo/engram-BF16.gguf_file",
            ArtifactTier::ModelDir,
        );
        std::fs::create_dir_all(&root).expect("create root");
        let canonical = std::fs::canonicalize(&root).expect("canonical");
        let legacy = canonical.join("engram-BF16.gguf_file");
        std::fs::write(&legacy, b"legacy-bytes").expect("write legacy");

        assert_eq!(
            mgr.migrate_legacy_artifact("libosmos/osmos35b-qat", &artifact)
                .expect("migrate"),
            MigrationOutcome::Moved
        );
        assert!(!legacy.exists(), "legacy flat file must be moved away");
        let scoped = canonical
            .join("libosmos%2Fosmos35b-qat")
            .join("engram-BF16.gguf_file");
        assert_eq!(
            std::fs::read(&scoped).expect("scoped bytes"),
            b"legacy-bytes"
        );
        assert_eq!(
            mgr.migrate_legacy_artifact("libosmos/osmos35b-qat", &artifact)
                .expect("repeat"),
            MigrationOutcome::AlreadyScoped
        );
        assert_eq!(
            mgr.migrate_legacy_artifact("libosmos/osmos35b-qat-bf16", &artifact)
                .expect("missing"),
            MigrationOutcome::Missing
        );
        // Conflict leaves both files untouched.
        std::fs::write(&legacy, b"second-legacy").expect("write second legacy");
        assert_eq!(
            mgr.migrate_legacy_artifact("libosmos/osmos35b-qat", &artifact)
                .expect("conflict"),
            MigrationOutcome::Conflict
        );
        assert_eq!(
            std::fs::read(&scoped).expect("scoped still original"),
            b"legacy-bytes"
        );
        assert_eq!(
            std::fs::read(&legacy).expect("legacy still conflict copy"),
            b"second-legacy"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn literal_staging_names_are_rejected_in_flat_and_recipe_scopes() {
        let root = temp_root("literal-part");
        let mgr = manager(root.clone(), None);
        assert!(matches!(
            mgr.resolve_literal(ArtifactTier::ModelDir, "model.gguf.part"),
            Err(RuntimeError::PathEscape { .. })
        ));
        assert!(matches!(
            mgr.resolve_recipe_literal("gufo/qwen", ArtifactTier::ModelDir, "model.gguf.part"),
            Err(RuntimeError::PathEscape { .. })
        ));
        assert!(
            mgr.resolve_recipe_literal("gufo/qwen", ArtifactTier::ModelDir, "model.gguf")
                .is_ok()
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn tier_store_dirs_are_private_under_umask_000() {
        use std::os::unix::fs::PermissionsExt;
        if std::env::var_os("P2_UMASK_CHILD").is_none() {
            let exe = std::env::current_exe().expect("current test exe");
            let status = std::process::Command::new("sh")
                .arg("-c")
                .arg("umask 000; exec \"$0\" --exact \"$1\" --nocapture")
                .arg(&exe)
                .arg("tier_store::tests::tier_store_dirs_are_private_under_umask_000")
                .env("P2_UMASK_CHILD", "1")
                .status()
                .expect("spawn umask child");
            assert!(status.success(), "child under umask 000 failed: {status}");
            return;
        }
        let root = temp_root("umask-000");
        let mgr = manager(root.clone(), None);
        let dest = mgr
            .resolve_recipe_literal("gufo/qwen", ArtifactTier::ModelDir, "model.gguf")
            .expect("resolve recipe literal");
        let root_mode = std::fs::metadata(&root)
            .expect("stat root")
            .permissions()
            .mode()
            & 0o7777;
        assert_eq!(root_mode, 0o750, "models root must be 0750, not 0777");
        let subdir = dest.parent().expect("recipe subdir");
        let subdir_mode = std::fs::metadata(subdir)
            .expect("stat recipe subdir")
            .permissions()
            .mode()
            & 0o7777;
        assert_eq!(subdir_mode, 0o750, "recipe subdir must be 0750");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn recipe_subdir_symlink_is_rejected() {
        let root = temp_root("subdir-symlink");
        std::fs::create_dir_all(&root).expect("root");
        let outside = temp_root("subdir-outside");
        std::fs::create_dir_all(&outside).expect("outside");
        let canonical = std::fs::canonicalize(&root).expect("canonical");
        std::os::unix::fs::symlink(&outside, canonical.join("gufo%2Fqwen")).expect("symlink");
        let mgr = manager(root.clone(), None);
        let artifact = artifact("https://example.com/model.gguf", ArtifactTier::ModelDir);
        let err = mgr
            .resolve_recipe_download("gufo/qwen", &artifact)
            .expect_err("symlinked recipe dir must be rejected");
        assert!(
            matches!(err, RuntimeError::SymlinkRejected { .. }),
            "{err:?}"
        );
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&outside);
    }
}
