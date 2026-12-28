use std::fs;
use std::path::PathBuf;

use serde_json::json;

use super::*;
use crate::{Channel, ExecutionMode, MemoryBudget, TierStore};

fn unique_temp_dir(label: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_nanos());
    let dir = std::env::temp_dir().join(format!(
        "strixd-configstore-test-{label}-{}-{nanos}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

fn populated_config() -> StrixdConfig {
    StrixdConfig {
        catalog_path: Some(PathBuf::from("/tmp/catalog.json")),
        container_image: Some("example/image:v1".to_string()),
        container_images: BTreeMap::from([(
            "gufo/rocm-gfx1151-npu".to_string(),
            "example/gufo-npu:v1".to_string(),
        )]),
        tier_store: TierStore {
            model_dir: PathBuf::from(".local/share/strixd/models"),
            nvme_tier_dir: Some(PathBuf::from("/nvme/models")),
        },
        idle_ttl_secs: 900,
        stream_idle_timeout_secs: 240,
        stream_total_timeout_secs: 900,
        mcp: crate::McpConfig {
            enabled: true,
            expose_organ_tools: true,
            tool_defaults: vec![crate::ToolDefaultsEntry {
                capability: crate::ToolCapability::Embedding,
                model_id: "embed".to_string(),
                params: BTreeMap::from([(
                    "dimensions".to_string(),
                    crate::tool_defaults::ParamValue::Int(512),
                )]),
            }],
        },
        startup_models: vec![crate::StartupModel {
            model: "fast-chat".to_string(),
            primary: true,
        }],
        ..StrixdConfig::default()
    }
}

#[test]
fn field_table_covers_every_populated_leaf() {
    // Drift ratchet: flatten a fully-populated config (all
    // Option leaves Some) and require set equality with the
    // table. A new StrixdConfig field without a table row —
    // or a stale row — fails here.
    let leaves = config_leaves(&serde_json::to_value(populated_config()).expect("serialize"));
    let mut leaf_paths: BTreeSet<&str> = leaves
        .keys()
        .map(String::as_str)
        .filter(|path| !path.starts_with("container_images."))
        .collect();
    let map_leaves = leaves
        .keys()
        .any(|path| path.starts_with("container_images."));
    assert!(map_leaves, "map leaf coverage expected");
    if map_leaves {
        leaf_paths.insert("container_images");
    }
    let table_paths: BTreeSet<&str> = SETTINGS_FIELDS.iter().map(|row| row.path).collect();
    assert_eq!(leaf_paths, table_paths);
    for row in SETTINGS_FIELDS {
        if row.path == "mcp.tool_defaults" {
            assert_eq!(row.apply_class, ApplyClass::Immediate, "{}", row.path);
        } else {
            assert_eq!(row.apply_class, ApplyClass::RestartRequired, "{}", row.path);
        }
        assert!(matches!(row.owned_by, Owner::Settings), "{}", row.path);
    }
    for optional in OPTIONAL_SETTING_PATHS {
        assert!(
            table_paths.contains(optional),
            "{optional} must be a table row"
        );
    }
}

#[test]
fn compute_changes_add_change_remove_and_noop() {
    let current = populated_config();
    let patch = json!({
        "bind_addr": "127.0.0.1:9090",
        "catalog_path": null,
        "container_image": "example/image:v1",
        "tier_store": { "nvme_tier_dir": "/nvme/other" },
    });
    let changeset = compute_changeset(&current, &patch).expect("valid patch");
    let paths: Vec<&str> = changeset.changes.iter().map(|c| c.path.as_str()).collect();
    assert_eq!(
        paths,
        vec!["bind_addr", "catalog_path", "tier_store.nvme_tier_dir"]
    );
    assert_eq!(changeset.changes[0].kind, ChangeKind::Changed);
    assert_eq!(changeset.changes[1].kind, ChangeKind::Removed);
    assert_eq!(changeset.changes[1].after, None);
    assert_eq!(changeset.changes[2].kind, ChangeKind::Changed);
    // container_image was patched to its current value.
    assert_eq!(changeset.noop_dropped, 1);
    assert!(changeset.requires_restart());
    assert_eq!(changeset.merged().bind_addr, "127.0.0.1:9090");
    assert_eq!(changeset.merged().catalog_path, None);
}

#[test]
fn compute_adds_previously_absent_optional_leaf() {
    let changeset = compute_changeset(
        &StrixdConfig::default(),
        &json!({ "tier_store": { "nvme_tier_dir": "/nvme/models" } }),
    )
    .expect("valid patch");
    assert_eq!(changeset.changes.len(), 1);
    assert_eq!(changeset.changes[0].kind, ChangeKind::Added);
    assert_eq!(changeset.changes[0].before, None);
    assert_eq!(changeset.changes[0].after, Some(json!("/nvme/models")));
}

#[test]
fn compute_deep_merges_partial_nested_object() {
    let patch = json!({ "memory_budget": { "max_bytes": 300_000_000_000_u64 } });
    let changeset = compute_changeset(&StrixdConfig::default(), &patch).expect("valid");
    assert_eq!(changeset.changes.len(), 1);
    assert_eq!(changeset.changes[0].path, "memory_budget.max_bytes");
    // reserve_bytes untouched by the partial merge.
    assert_eq!(
        changeset.merged().memory_budget.reserve_bytes,
        StrixdConfig::default().memory_budget.reserve_bytes
    );
}

#[test]
fn compute_empty_patch_is_valid_and_empty() {
    let changeset = compute_changeset(&StrixdConfig::default(), &json!({})).expect("valid");
    assert_eq!(changeset.changes, Vec::<FieldChange>::new());
    assert_eq!(changeset.noop_dropped, 0);
    assert!(!changeset.requires_restart());
    assert_eq!(changeset.merged(), &StrixdConfig::default());
}

#[test]
fn compute_rejects_unknown_leaf_naming_path() {
    let error = compute_changeset(&StrixdConfig::default(), &json!({ "bogus": 1 }))
        .expect_err("unknown leaf");
    match error {
        CoreError::SettingsInvalid { path, hint, .. } => {
            assert_eq!(path, "bogus");
            assert_eq!(hint, None);
        }
        other => panic!("unexpected error: {other}"),
    }
}

#[test]
fn compute_rejects_null_on_required_leaf() {
    let error = compute_changeset(&StrixdConfig::default(), &json!({ "bind_addr": null }))
        .expect_err("null on required field");
    match error {
        CoreError::SettingsInvalid { path, .. } => assert_eq!(path, "bind_addr"),
        other => panic!("unexpected error: {other}"),
    }
}

#[test]
fn compute_rejects_owned_elsewhere_via_custom_table() {
    // The mechanism S-25 will use: a table row owned by
    // another route refuses this surface's patch, naming
    // the owning route. (No such row exists in the real
    // table today — this proves the refusal with a
    // test-only table.)
    let mut table: Vec<SettingField> = SETTINGS_FIELDS.to_vec();
    table.push(SettingField {
        path: "assignments",
        apply_class: ApplyClass::Immediate,
        owned_by: Owner::Other("PUT /api/v1/assignments"),
    });
    let error = compute_changeset_with_table(
        &StrixdConfig::default(),
        &json!({ "assignments": { "model": "x" } }),
        &table,
    )
    .expect_err("owned elsewhere");
    match error {
        CoreError::SettingsInvalid { path, hint, .. } => {
            assert_eq!(path, "assignments.model");
            assert_eq!(hint.as_deref(), Some("PUT /api/v1/assignments"));
        }
        other => panic!("unexpected error: {other}"),
    }
}

#[test]
fn compute_rejects_invalid_merged_values() {
    // Container mode without an image: validate() refuses.
    let error = compute_changeset(
        &StrixdConfig::default(),
        &json!({ "execution_mode": "container" }),
    )
    .expect_err("container without image");
    match error {
        CoreError::SettingsInvalid { path, .. } => assert_eq!(path, "execution_mode"),
        other => panic!("unexpected error: {other}"),
    }
    // Bad bind address.
    let error = compute_changeset(
        &StrixdConfig::default(),
        &json!({ "bind_addr": "not-an-addr" }),
    )
    .expect_err("bad bind");
    assert!(matches!(error, CoreError::SettingsInvalid { .. }));
    // Bad enum value.
    let error = compute_changeset(
        &StrixdConfig::default(),
        &json!({ "default_channel": "bogus" }),
    )
    .expect_err("bad enum");
    assert!(matches!(error, CoreError::SettingsInvalid { .. }));
    // Non-object patch.
    let error = compute_changeset(&StrixdConfig::default(), &json!(42)).expect_err("non-object");
    assert!(matches!(error, CoreError::SettingsInvalid { .. }));
}

#[test]
fn deep_merge_replaces_arrays_wholesale() {
    let mut base = json!({ "items": [1, 2, 3], "nested": { "a": 1, "b": 2 } });
    deep_merge_json(&mut base, &json!({ "items": [9], "nested": { "b": 20 } }));
    assert_eq!(base, json!({ "items": [9], "nested": { "a": 1, "b": 20 } }));
}

#[test]
fn container_images_map_patch_adds_removes_and_writes() {
    let dir = unique_temp_dir("container-images");
    let path = dir.join("config.toml");
    fs::write(&path, "bind_addr = \"127.0.0.1:8080\"\n").expect("seed");
    let store = ConfigStore::new(&path);
    let current = store.load().expect("load seed");
    let changeset = compute_changeset(
        &current,
        &json!({
            "container_images": {
                "gufo/rocm-gfx1151-npu": "ghcr.io/example/gufo-npu:1",
                "llama-cpp": "ghcr.io/example/llama:1"
            }
        }),
    )
    .expect("map changeset");
    assert_eq!(changeset.changes.len(), 2);
    let written = store
        .write_if_unchanged(&current, changeset.merged())
        .expect("write map");
    assert_eq!(
        written.resolve_container_image(crate::Engine::Gufo, Some("rocm-gfx1151-npu")),
        Some("ghcr.io/example/gufo-npu:1")
    );
    let reloaded = store.load().expect("reload");
    assert_eq!(reloaded, *changeset.merged());
    let removal = compute_changeset(
        &reloaded,
        &json!({ "container_images": { "llama-cpp": null } }),
    )
    .expect("removal changeset");
    assert_eq!(removal.changes.len(), 1);
    assert_eq!(removal.changes[0].kind, ChangeKind::Removed);
    store
        .write_if_unchanged(&reloaded, removal.merged())
        .expect("write removal");
    let final_cfg = store.load().expect("final load");
    assert_eq!(
        final_cfg.resolve_container_image(crate::Engine::LlamaCpp, None),
        None
    );
    assert_eq!(
        final_cfg.resolve_container_image(crate::Engine::Gufo, Some("rocm-gfx1151-npu")),
        Some("ghcr.io/example/gufo-npu:1")
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn writer_round_trips_and_preserves_comments() {
    let dir = unique_temp_dir("roundtrip");
    let path = dir.join("config.toml");
    // The comment sits on the SAME line-table entry being
    // changed (max_bytes) — the hardest decor case: the
    // writer must mutate the value item in place so the
    // leading comment decor on that key survives.
    let original = "# operator comment\nbind_addr = \"127.0.0.1:8080\"\n\n[memory_budget]\n# sized for this host\nmax_bytes = 1000\nreserve_bytes = 100\n";
    fs::write(&path, original).expect("seed config");
    let store = ConfigStore::new(&path);
    let current = store.load().expect("load seed");
    let changeset = compute_changeset(&current, &json!({ "memory_budget": { "max_bytes": 2000 } }))
        .expect("changeset");
    let written = store
        .write_if_unchanged(&current, changeset.merged())
        .expect("write");
    assert_eq!(written.memory_budget.max_bytes, 2000);
    let text = fs::read_to_string(&path).expect("read back");
    assert!(text.contains("# operator comment"), "comment lost: {text}");
    assert!(
        text.contains("# sized for this host"),
        "changed-leaf comment lost: {text}"
    );
    assert!(
        text.contains("max_bytes = 2000"),
        "new value missing: {text}"
    );
    assert_eq!(store.load().expect("reload").memory_budget.max_bytes, 2000);
    // No temp or lock leftovers.
    let leftovers: Vec<_> = fs::read_dir(&dir)
        .expect("dir")
        .filter_map(Result::ok)
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| {
            name.contains(".tmp.")
                || name
                    .rsplit('.')
                    .next()
                    .is_some_and(|extension| extension.eq_ignore_ascii_case("lock"))
        })
        .collect();
    assert!(leftovers.is_empty(), "leftovers: {leftovers:?}");
    let _ = fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[test]
fn writer_sets_clamps_and_preserves_private_modes() {
    use std::os::unix::fs::PermissionsExt;
    // The umask-000 proof lives in tests/config_permissions.rs;
    // this in-module test covers the sidecar lock mode and the
    // clamp/preserve behavior on rewrite.
    let mode_of =
        |path: &PathBuf| fs::metadata(path).expect("stat path").permissions().mode() & 0o7777;
    let dir = unique_temp_dir("modes");
    let parent = dir.join("strixd");
    let path = parent.join("config.toml");
    let store = ConfigStore::new(&path);
    let default = StrixdConfig::default();
    let after = StrixdConfig {
        bind_addr: "127.0.0.1:9090".to_string(),
        ..default.clone()
    };
    store
        .write_if_unchanged(&default, &after)
        .expect("first write");
    assert_eq!(mode_of(&parent), 0o750, "config dir must be 0750");
    assert_eq!(mode_of(&path), 0o640, "config file must be 0640");

    // An existing overly permissive file is clamped to the managed
    // contract on the next atomic replace.
    fs::set_permissions(&path, fs::Permissions::from_mode(0o666)).expect("chmod 0666");
    let current = store.load().expect("load");
    let mut next = current.clone();
    next.bind_addr = "127.0.0.1:9091".to_string();
    store
        .write_if_unchanged(&current, &next)
        .expect("second write");
    assert_eq!(mode_of(&path), 0o640, "existing 0666 must be clamped");

    // A stricter existing mode is preserved, never widened.
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).expect("chmod 0600");
    let current = store.load().expect("load");
    let mut next = current.clone();
    next.bind_addr = "127.0.0.1:9092".to_string();
    store
        .write_if_unchanged(&current, &next)
        .expect("third write");
    assert_eq!(mode_of(&path), 0o600, "stricter existing mode must stay");

    // The cross-process sidecar lock is created 0600 as well.
    let lock_target = dir.join("lock-probe.toml");
    let guard =
        acquire_file_lock(&lock_target, Duration::from_secs(1)).expect("acquire sidecar lock");
    assert_eq!(mode_of(&lock_sidecar_path(&lock_target)), 0o600);
    drop(guard);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn writer_creates_missing_file_and_parent_dirs() {
    let dir = unique_temp_dir("create");
    let path = dir.join("sub").join("config.toml");
    let store = ConfigStore::new(&path);
    let after = StrixdConfig {
        memory_budget: MemoryBudget {
            max_bytes: 4242,
            reserve_bytes: 42,
        },
        ..StrixdConfig::default()
    };
    store
        .write_if_unchanged(&StrixdConfig::default(), &after)
        .expect("write");
    assert_eq!(store.load().expect("load").memory_budget.max_bytes, 4242);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn writer_conflicts_on_external_edit_between_preview_and_write() {
    let dir = unique_temp_dir("conflict");
    let path = dir.join("config.toml");
    fs::write(&path, "bind_addr = \"127.0.0.1:8080\"\n").expect("seed");
    let store = ConfigStore::new(&path);
    let previewed = store.load().expect("load");
    let changeset = compute_changeset(&previewed, &json!({ "bind_addr": "127.0.0.1:9090" }))
        .expect("changeset");
    // External edit lands after the preview.
    fs::write(&path, "bind_addr = \"127.0.0.1:7070\"\n").expect("external edit");
    let error = store
        .write_if_unchanged(&previewed, changeset.merged())
        .expect_err("must conflict");
    match error {
        ConfigWriteError::Conflict { paths } => assert_eq!(paths, vec!["bind_addr"]),
        other => panic!("unexpected error: {other}"),
    }
    // The external version is intact (no lost update).
    assert_eq!(store.load().expect("load").bind_addr, "127.0.0.1:7070");
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn writer_concurrent_threads_one_wins_one_conflicts() {
    let dir = unique_temp_dir("concurrent");
    let path = dir.join("config.toml");
    fs::write(&path, "bind_addr = \"127.0.0.1:8080\"\n").expect("seed");
    let expected = ConfigStore::new(&path).load().expect("load");
    let mut after_a = expected.clone();
    after_a.bind_addr = "127.0.0.1:9001".to_string();
    let mut after_b = expected.clone();
    after_b.bind_addr = "127.0.0.1:9002".to_string();
    let results = std::thread::scope(|scope| {
        let mut handles = Vec::new();
        for after in [after_a, after_b] {
            let store = ConfigStore::new(&path);
            let expected_ref = &expected;
            handles.push(scope.spawn(move || store.write_if_unchanged(expected_ref, &after)));
        }
        handles
            .into_iter()
            .map(|handle| handle.join().expect("thread"))
            .collect::<Vec<_>>()
    });
    let oks = results.iter().filter(|r| r.is_ok()).count();
    let conflicts = results
        .iter()
        .filter(|r| matches!(r, Err(ConfigWriteError::Conflict { .. })))
        .count();
    assert_eq!((oks, conflicts), (1, 1), "{results:?}");
    let on_disk = ConfigStore::new(&path).load().expect("load");
    assert!(["127.0.0.1:9001", "127.0.0.1:9002"].contains(&on_disk.bind_addr.as_str()));
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn writer_lock_busy_on_fresh_sidecar_and_steals_stale_sidecar() {
    let dir = unique_temp_dir("locking");
    let path = dir.join("config.toml");
    let store = ConfigStore::new(&path);
    let after = StrixdConfig {
        bind_addr: "127.0.0.1:9090".to_string(),
        ..StrixdConfig::default()
    };

    // Fresh sidecar held by "another process": busy, no write.
    let sidecar = lock_sidecar_path(&path);
    fs::write(&sidecar, "999999 0\n").expect("plant fresh lock");
    let error = store
        .write_if_unchanged_with_timeout(
            &StrixdConfig::default(),
            &after,
            Duration::from_millis(50),
        )
        .expect_err("fresh lock is busy");
    assert!(
        matches!(error, ConfigWriteError::LockBusy { .. }),
        "{error}"
    );
    assert!(!path.exists(), "busy write must not create the file");

    // Stale sidecar (holder killed): stolen, write lands.
    let stale = SystemTime::now() - Duration::from_secs(120);
    fs::File::open(&sidecar)
        .expect("open sidecar")
        .set_times(std::fs::FileTimes::new().set_modified(stale))
        .expect("age the lockfile");
    store
        .write_if_unchanged_with_timeout(&StrixdConfig::default(), &after, Duration::from_secs(2))
        .expect("stale lock stolen");
    assert_eq!(store.load().expect("load").bind_addr, "127.0.0.1:9090");
    assert!(!sidecar.exists(), "lock released on drop");
    let _ = fs::remove_dir_all(&dir);
}

/// Deterministic root-safe replacement for the old root-only
/// readonly-directory test: every pre-rename stage failure must
/// return an error, remove the temp, and leave the original
/// byte-identical (issue #276).
fn assert_atomic_fault_preserves_original(fault: AtomicReplaceFault, label: &str) {
    let dir = unique_temp_dir(label);
    let path = dir.join("config.toml");
    let original = "# seeded\nbind_addr = \"127.0.0.1:8080\"\n";
    fs::write(&path, original).expect("seed");
    let store = ConfigStore::new(&path);
    let current = store.load().expect("load");
    let mut after = current.clone();
    after.bind_addr = "127.0.0.1:9090".to_string();
    arm_atomic_replace_fault(&path, fault);
    let error = store
        .write_if_unchanged(&current, &after)
        .expect_err("injected atomic-replace failure must surface");
    assert!(
        matches!(error, ConfigWriteError::Io { .. }),
        "expected Io error at {fault:?}, got {error:?}"
    );
    assert_eq!(
        fs::read_to_string(&path).expect("read original"),
        original,
        "original must stay byte-identical after {fault:?} failure"
    );
    let leftovers: Vec<String> = fs::read_dir(&dir)
        .expect("dir")
        .filter_map(Result::ok)
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| {
            name.contains(".tmp.")
                || name
                    .rsplit('.')
                    .next()
                    .is_some_and(|extension| extension.eq_ignore_ascii_case("lock"))
        })
        .collect();
    assert!(
        leftovers.is_empty(),
        "temp/lock leftovers after {fault:?}: {leftovers:?}"
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn writer_temp_create_failure_leaves_original_byte_identical() {
    assert_atomic_fault_preserves_original(AtomicReplaceFault::CreateTemp, "fault-create");
}

#[test]
fn writer_temp_write_failure_leaves_original_byte_identical() {
    assert_atomic_fault_preserves_original(AtomicReplaceFault::WriteTemp, "fault-write");
}

#[test]
fn writer_rename_failure_leaves_original_byte_identical() {
    assert_atomic_fault_preserves_original(AtomicReplaceFault::Rename, "fault-rename");
}

#[cfg(unix)]
#[test]
fn writer_replaces_target_atomically_with_new_inode() {
    use std::os::unix::fs::MetadataExt;
    let dir = unique_temp_dir("atomic-inode");
    let path = dir.join("config.toml");
    fs::write(&path, "bind_addr = \"127.0.0.1:8080\"\n").expect("seed");
    let before = fs::metadata(&path).expect("stat before").ino();
    let store = ConfigStore::new(&path);
    let current = store.load().expect("load");
    let mut after = current.clone();
    after.bind_addr = "127.0.0.1:9090".to_string();
    store
        .write_if_unchanged(&current, &after)
        .expect("atomic write");
    let after_inode = fs::metadata(&path).expect("stat after").ino();
    assert_ne!(
        before, after_inode,
        "atomic replace must rename a new inode over the target (direct write keeps the inode)"
    );
    assert_eq!(store.load().expect("reload").bind_addr, "127.0.0.1:9090");
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn writer_round_trips_startup_models_array_of_tables() {
    let dir = unique_temp_dir("startup-models");
    let path = dir.join("config.toml");
    fs::write(&path, "bind_addr = \"127.0.0.1:8080\"\n").expect("seed");
    let current = StrixdConfig::load_or_default(&path).expect("load");
    let after = StrixdConfig {
        startup_models: vec![
            crate::StartupModel {
                model: "primary-model".to_string(),
                primary: true,
            },
            crate::StartupModel {
                model: "extra-model".to_string(),
                primary: false,
            },
        ],
        ..current.clone()
    };
    let store = ConfigStore::new(&path);
    store.write_if_unchanged(&current, &after).expect("write");
    let loaded = StrixdConfig::load_or_default(&path).expect("reload");
    assert_eq!(loaded.startup_models, after.startup_models);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn leftover_temp_file_does_not_affect_load() {
    // Structural kill-9 proof: a writer killed after creating
    // its temp but before rename leaves old-or-new complete
    // files; the loader reads only the target. Simulate the
    // leftover and assert load is unaffected.
    let dir = unique_temp_dir("leftover");
    let path = dir.join("config.toml");
    fs::write(&path, "bind_addr = \"127.0.0.1:8080\"\n").expect("seed");
    let orphan = dir.join(".config.toml.tmp.999999.1-2-3");
    fs::write(&orphan, "bind_addr = \"127.0.0.1:").expect("partial temp");
    let loaded = ConfigStore::new(&path).load().expect("load ignores temp");
    assert_eq!(loaded.bind_addr, "127.0.0.1:8080");
    assert_eq!(loaded.default_channel, Channel::Nightly);
    assert_eq!(loaded.execution_mode, ExecutionMode::Native);
    let _ = fs::remove_dir_all(&dir);
}
