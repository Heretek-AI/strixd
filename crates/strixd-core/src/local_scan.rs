//! Bounded local GGUF catalog scan (PB-08/MB-06): scans the configured
//! Tier Store roots for `.gguf` files, groups split shards, pairs
//! `mmproj`/draft companions with the main model in the same directory,
//! and explains incomplete shard sets honestly instead of labelling them
//! with a misleading "runtime only" tooltip.
//!
//! Security posture: only configured Tier Store roots are scanned, directory
//! symlinks are never followed (no cycles, no escapes), and recursion is
//! bounded to [`MAX_SCAN_DEPTH`].

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use serde::Serialize;

/// Maximum directory depth below a scan root (root = 0).
pub const MAX_SCAN_DEPTH: usize = 4;

/// One scan root and whether it exists on disk.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ScanRoot {
    pub path: PathBuf,
    pub exists: bool,
}

/// Companion artifact paired with a main model (`mmproj` or draft).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ScanCompanion {
    pub name: String,
    pub path: PathBuf,
    pub role: String,
    pub size_bytes: u64,
    pub shard_total: Option<u32>,
    pub shards_present: Option<u32>,
    pub actionable: bool,
    pub reason: Option<String>,
}

/// One main catalog entry (or an unpaired companion) from a local scan.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ScanEntry {
    pub name: String,
    pub path: PathBuf,
    pub role: String,
    pub size_bytes: u64,
    pub shard_total: Option<u32>,
    pub shards_present: Option<u32>,
    pub actionable: bool,
    pub reason: Option<String>,
    pub companions: Vec<ScanCompanion>,
}

/// Result of scanning the configured local Tier Store roots.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LocalScan {
    pub scan_roots: Vec<ScanRoot>,
    pub entries: Vec<ScanEntry>,
}

#[derive(Debug, Clone)]
struct RawFile {
    path: PathBuf,
    name: String,
    size_bytes: u64,
}

#[derive(Debug, Clone)]
struct Group {
    name: String,
    path: PathBuf,
    role: String,
    size_bytes: u64,
    shard_total: Option<u32>,
    shards_present: Option<u32>,
}

impl Group {
    fn actionable(&self) -> bool {
        match (self.shards_present, self.shard_total) {
            (Some(present), Some(total)) => present >= total,
            _ => true,
        }
    }

    fn incomplete_reason(&self) -> Option<String> {
        match (self.shards_present, self.shard_total) {
            (Some(present), Some(total)) if present < total => Some(format!(
                "incomplete split GGUF: {present} of {total} shards present"
            )),
            _ => None,
        }
    }
}

/// Splits a standard llama.cpp split name (`prefix-00001-of-00003.gguf`)
/// into `(prefix, index, total)`. Non-split names return `None`.
fn parse_split_name(name: &str) -> Option<(String, u32, u32)> {
    let stem = name.strip_suffix(".gguf")?;
    let (left, total_text) = stem.rsplit_once("-of-")?;
    let (prefix, index_text) = left.rsplit_once('-')?;
    if prefix.is_empty()
        || index_text.len() != 5
        || total_text.len() != 5
        || !index_text.bytes().all(|b| b.is_ascii_digit())
        || !total_text.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let index = index_text.parse::<u32>().ok()?;
    let total = total_text.parse::<u32>().ok()?;
    if index == 0 || total == 0 || index > total {
        return None;
    }
    Some((prefix.to_string(), index, total))
}

/// Classifies a GGUF stem by companion role. Main model files are
/// `model`; projector files (`mmproj`/`projector`) are `mmproj`; draft /
/// `MTP` / `DFlash` / `DSpark` / `Eagle` companions are `draft`.
#[must_use]
pub fn classify_role(stem: &str) -> &'static str {
    let lower = stem.to_ascii_lowercase();
    if lower.contains("mmproj") || lower.contains("projector") {
        "mmproj"
    } else if lower.contains("draft")
        || lower.contains("dflash")
        || lower.contains("dspark")
        || lower.contains("mtp")
        || lower.contains("eagle")
    {
        "draft"
    } else {
        "model"
    }
}

fn common_prefix_len(left: &str, right: &str) -> usize {
    left.bytes()
        .zip(right.bytes())
        .take_while(|(a, b)| a.eq_ignore_ascii_case(b))
        .count()
}

/// Pairing affinity between a companion stem and a candidate main model:
/// actionable complete mains first, then substring containment, then shared
/// tokens (`qwen4` matches `mmproj-qwen4-BF16`), then longest common prefix.
fn companion_affinity(companion_stem: &str, main: &Group) -> (bool, bool, usize, usize) {
    let companion_lower = companion_stem.to_ascii_lowercase();
    let main_lower = group_stem(main).to_ascii_lowercase();
    let contained = companion_lower.contains(&main_lower) || main_lower.contains(&companion_lower);
    let companion_tokens: Vec<&str> = companion_lower
        .split(['-', '_', '.'])
        .filter(|token| token.len() >= 3)
        .collect();
    let overlap = main_lower
        .split(['-', '_', '.'])
        .filter(|token| token.len() >= 3 && companion_tokens.contains(token))
        .count();
    (
        main.actionable(),
        contained,
        overlap,
        common_prefix_len(&companion_lower, &main_lower),
    )
}

fn collect_files(root: &Path, depth: usize, out: &mut Vec<RawFile>) {
    if depth > MAX_SCAN_DEPTH {
        return;
    }
    let Ok(reader) = fs::read_dir(root) else {
        return;
    };
    let mut entries: Vec<_> = reader.filter_map(Result::ok).collect();
    entries.sort_by_key(std::fs::DirEntry::file_name);
    for entry in entries {
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            // Fail closed: never follow symlinked directories (cycles) or
            // symlinked model files outside the configured Tier Store root.
            continue;
        }
        if meta.is_dir() {
            collect_files(&path, depth + 1, out);
            continue;
        }
        if !meta.is_file() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().to_string();
        if name.starts_with('.') || !name.to_ascii_lowercase().ends_with(".gguf") {
            continue;
        }
        out.push(RawFile {
            path,
            name,
            size_bytes: meta.len(),
        });
    }
}

fn build_groups(files: Vec<RawFile>) -> Vec<Group> {
    // Group split shards by (parent dir, prefix, total); non-split files
    // pass through as single-file groups. BTreeMap keeps deterministic
    // ordering independent of readdir.
    let mut groups: BTreeMap<(PathBuf, String, u32), BTreeMap<u32, RawFile>> = BTreeMap::new();
    let mut singles: Vec<RawFile> = Vec::new();
    for file in files {
        let parent = file
            .path
            .parent()
            .unwrap_or_else(|| Path::new(""))
            .to_path_buf();
        if let Some((prefix, index, total)) = parse_split_name(&file.name) {
            groups
                .entry((parent, prefix, total))
                .or_default()
                .insert(index, file);
        } else {
            singles.push(file);
        }
    }
    let mut out = Vec::new();
    for ((parent, prefix, total), mut shards) in groups {
        let present = u32::try_from(shards.len()).unwrap_or(u32::MAX);
        let size_bytes = shards.values().map(|shard| shard.size_bytes).sum();
        let first = shards
            .pop_first()
            .map(|(_, shard)| shard)
            .expect("group has at least one shard");
        out.push(Group {
            name: format!("{prefix}.gguf"),
            path: parent.join(first.name),
            role: classify_role(&prefix).to_string(),
            size_bytes,
            shard_total: Some(total),
            shards_present: Some(present),
        });
    }
    for file in singles {
        let stem = if file.name.to_ascii_lowercase().ends_with(".gguf") {
            &file.name[..file.name.len() - 5]
        } else {
            file.name.as_str()
        };
        let role = classify_role(stem).to_string();
        out.push(Group {
            name: file.name,
            path: file.path,
            role,
            size_bytes: file.size_bytes,
            shard_total: None,
            shards_present: None,
        });
    }
    out.sort_by(|a, b| a.path.cmp(&b.path));
    out
}

fn companion_from_group(group: &Group) -> ScanCompanion {
    ScanCompanion {
        name: group.name.clone(),
        path: group.path.clone(),
        role: group.role.clone(),
        size_bytes: group.size_bytes,
        shard_total: group.shard_total,
        shards_present: group.shards_present,
        actionable: group.actionable(),
        reason: group.incomplete_reason(),
    }
}

fn group_stem(group: &Group) -> &str {
    group
        .name
        .strip_suffix(".gguf")
        .unwrap_or(group.name.as_str())
}

/// Scans one existing root directory into entries (grouping + pairing).
fn scan_one_root(root: &Path) -> Vec<ScanEntry> {
    let mut entries = Vec::new();
    let mut files = Vec::new();
    collect_files(root, 0, &mut files);
    let groups = build_groups(files);
    let mut main_indices: Vec<usize> = groups
        .iter()
        .enumerate()
        .filter(|(_, group)| group.role == "model")
        .map(|(index, _)| index)
        .collect();
    let mut companions_by_main: BTreeMap<usize, Vec<ScanCompanion>> = BTreeMap::new();
    let mut orphans: Vec<Group> = Vec::new();
    for group in &groups {
        if group.role == "model" {
            continue;
        }
        // Pair with the main model in the same directory sharing the
        // best filename affinity; if no main exists in that directory
        // the companion is surfaced as an unpaired entry.
        let companion_stem = group_stem(group);
        let companion_parent = group.path.parent();
        let best = groups
            .iter()
            .enumerate()
            .filter(|(candidate_index, candidate)| {
                candidate.role == "model"
                    && candidate.path.parent() == companion_parent
                    && main_indices.contains(candidate_index)
            })
            .max_by(|(left_index, left), (right_index, right)| {
                companion_affinity(companion_stem, left)
                    .cmp(&companion_affinity(companion_stem, right))
                    .then_with(|| right.path.cmp(&left.path))
                    .then_with(|| right_index.cmp(left_index))
            })
            .map(|(candidate_index, _)| candidate_index);
        if let Some(main_index) = best {
            companions_by_main
                .entry(main_index)
                .or_default()
                .push(companion_from_group(group));
        } else {
            orphans.push(group.clone());
        }
    }
    main_indices.sort_by(|left, right| groups[*left].path.cmp(&groups[*right].path));
    for index in main_indices {
        let group = &groups[index];
        let mut companions = companions_by_main.remove(&index).unwrap_or_default();
        companions.sort_by(|a, b| a.path.cmp(&b.path));
        entries.push(ScanEntry {
            name: group.name.clone(),
            path: group.path.clone(),
            role: group.role.clone(),
            size_bytes: group.size_bytes,
            shard_total: group.shard_total,
            shards_present: group.shards_present,
            actionable: group.actionable(),
            reason: group.incomplete_reason(),
            companions,
        });
    }
    for group in orphans {
        let reason = match group.incomplete_reason() {
            Some(incomplete) => format!("unpaired {} companion; {incomplete}", group.role),
            None => format!(
                "unpaired {} companion (no main GGUF in directory)",
                group.role
            ),
        };
        entries.push(ScanEntry {
            name: group.name.clone(),
            path: group.path.clone(),
            role: group.role.clone(),
            size_bytes: group.size_bytes,
            shard_total: group.shard_total,
            shards_present: group.shards_present,
            actionable: false,
            reason: Some(reason),
            companions: Vec::new(),
        });
    }
    entries
}

/// Runs a bounded scan over the given roots. Each root appears in
/// `scan_roots` with its existence; entries are grouped per directory.
#[must_use]
pub fn scan_roots(roots: &[PathBuf]) -> LocalScan {
    let mut seen_roots = Vec::new();
    let mut scan_roots = Vec::new();
    for root in roots {
        if root.as_os_str().is_empty() || seen_roots.contains(root) {
            continue;
        }
        seen_roots.push(root.clone());
        scan_roots.push(ScanRoot {
            path: root.clone(),
            exists: root.is_dir(),
        });
    }
    let mut entries = Vec::new();
    for root in &seen_roots {
        if root.is_dir() {
            entries.extend(scan_one_root(root));
        }
    }
    entries.sort_by(|a, b| a.path.cmp(&b.path));
    LocalScan {
        scan_roots,
        entries,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    fn temp_root(tag: &str) -> PathBuf {
        let nonce = COUNTER.fetch_add(1, Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!(
            "strixd-local-scan-{tag}-{}-{nonce}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).expect("create temp root");
        dir
    }

    fn write_file(root: &Path, rel: &str, bytes: usize) {
        let path = root.join(rel);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("parent");
        }
        fs::write(path, vec![0_u8; bytes]).expect("write file");
    }

    #[test]
    fn split_name_parser_handles_only_standard_five_digit_shards() {
        assert_eq!(
            parse_split_name("model-00001-of-00003.gguf"),
            Some(("model".to_string(), 1, 3))
        );
        assert_eq!(parse_split_name("model.gguf"), None);
        assert_eq!(parse_split_name("model-00000-of-00003.gguf"), None);
        assert_eq!(parse_split_name("model-00001-of-0000x.gguf"), None);
    }

    #[test]
    fn classifies_roles_from_filenames() {
        assert_eq!(classify_role("qwen4-35b"), "model");
        assert_eq!(classify_role("mmproj-BF16"), "mmproj");
        assert_eq!(classify_role("Qwen4-projector"), "mmproj");
        assert_eq!(classify_role("draft-dflash2"), "draft");
        assert_eq!(classify_role("model-MTP"), "draft");
        assert_eq!(classify_role("eagle3-head"), "draft");
    }

    #[test]
    fn pairs_companions_and_reports_incomplete_split_honestly() {
        let root = temp_root("fixture");
        write_file(&root, "qwen4/qwen4-35b-00001-of-00002.gguf", 100);
        write_file(&root, "qwen4/qwen4-35b-00002-of-00002.gguf", 50);
        write_file(&root, "qwen4/partial-00001-of-00003.gguf", 10);
        write_file(&root, "qwen4/mmproj-qwen4-BF16.gguf", 20);
        write_file(&root, "qwen4/qwen4-draft-dflash2.gguf", 30);
        write_file(&root, "orphan/mmproj-only.gguf", 5);
        write_file(&root, "notes.txt", 3);
        write_file(&root, "deep/a/b/c/d/too-deep.gguf", 1);
        write_file(&root, "sub/extra.gguf", 7);

        let scan = scan_roots(std::slice::from_ref(&root));
        assert_eq!(scan.scan_roots.len(), 1);
        assert!(scan.scan_roots[0].exists);

        let qwen = scan
            .entries
            .iter()
            .find(|entry| entry.name == "qwen4-35b.gguf")
            .expect("complete split main entry");
        assert_eq!(qwen.role, "model");
        assert_eq!(qwen.shard_total, Some(2));
        assert_eq!(qwen.shards_present, Some(2));
        assert!(qwen.actionable);
        assert_eq!(qwen.reason, None);
        let companion_names: Vec<&str> = qwen
            .companions
            .iter()
            .map(|companion| companion.name.as_str())
            .collect();
        assert_eq!(
            companion_names,
            vec!["mmproj-qwen4-BF16.gguf", "qwen4-draft-dflash2.gguf"]
        );

        let partial = scan
            .entries
            .iter()
            .find(|entry| entry.name == "partial.gguf")
            .expect("incomplete split entry");
        assert!(!partial.actionable);
        assert_eq!(
            partial.reason.as_deref(),
            Some("incomplete split GGUF: 1 of 3 shards present")
        );
        assert!(
            !partial
                .reason
                .as_deref()
                .unwrap_or_default()
                .to_ascii_lowercase()
                .contains("runtime")
        );

        let orphan = scan
            .entries
            .iter()
            .find(|entry| entry.name == "mmproj-only.gguf")
            .expect("orphan companion entry");
        assert!(!orphan.actionable);
        assert!(
            orphan
                .reason
                .as_deref()
                .is_some_and(|reason| reason.contains("unpaired mmproj"))
        );

        // Depth limit: a/b/c/d (4 dirs) is allowed; a/b/c/d/too-deep file
        // sits at depth 5 and must be ignored. notes.txt ignored.
        assert!(scan.entries.iter().any(|entry| entry.name == "extra.gguf"));
        assert!(
            !scan
                .entries
                .iter()
                .any(|entry| entry.name == "too-deep.gguf")
        );
        assert!(!scan.entries.iter().any(|entry| entry.name == "notes.txt"));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn missing_root_is_reported_not_fatal_and_symlinks_are_not_followed() {
        let root = temp_root("symlink");
        let outside = temp_root("outside");
        write_file(&outside, "secret.gguf", 4);
        write_file(&root, "main.gguf", 9);
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&outside, root.join("linkdir")).expect("symlink dir");
            std::os::unix::fs::symlink(outside.join("secret.gguf"), root.join("link.gguf"))
                .expect("symlink file");
        }
        let missing = root.join("does-not-exist");
        let scan = scan_roots(&[root.clone(), missing.clone(), root.clone()]);
        assert_eq!(scan.scan_roots.len(), 2, "dedupe roots");
        assert!(!scan.scan_roots[1].exists);
        let names: Vec<&str> = scan
            .entries
            .iter()
            .map(|entry| entry.name.as_str())
            .collect();
        assert_eq!(names, vec!["main.gguf"]);
        let _ = fs::remove_dir_all(&root);
        let _ = fs::remove_dir_all(&outside);
    }
}
