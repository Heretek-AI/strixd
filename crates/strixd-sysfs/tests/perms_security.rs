//! Regression tests for S-68 `doctor --fix` path containment (issue #260):
//! fd-based no-follow mutation must never chown/chmod through symlinks or
//! race-swapped paths inside the service-owned state directory.

use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use strixd_sysfs::{PermIdentity, audit_permissions, fix_permissions};

static COUNTER: AtomicU64 = AtomicU64::new(0);

struct TempRoot {
    path: PathBuf,
}

impl TempRoot {
    fn new(tag: &str) -> Self {
        let nonce = COUNTER.fetch_add(1, Ordering::SeqCst);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |duration| duration.as_nanos());
        let path = std::env::temp_dir().join(format!(
            "strixd-sysfs-perms-security-{tag}-{}-{nonce}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&path).expect("create temp root");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempRoot {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

struct StopOnDrop(Arc<AtomicBool>);

impl Drop for StopOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

fn current_ids(root: &Path) -> (u32, u32) {
    let metadata = fs::metadata(root).expect("stat root");
    (metadata.uid(), metadata.gid())
}

fn service_identity(root: &Path) -> PermIdentity {
    let (uid, gid) = current_ids(root);
    PermIdentity {
        root_uid: uid,
        root_gid: gid,
        service_uid: Some(uid),
        service_gid: Some(gid),
    }
}

fn seed_managed_tree(root: &Path) {
    let dirs = ["etc/strixd", "var/lib/strixd", "var/lib/strixd/models"];
    for dir in dirs {
        let path = root.join(dir);
        fs::create_dir_all(&path).expect("create managed dir");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o750)).expect("chmod dir");
    }
    let files = [
        ("etc/strixd/config.toml", 0o640),
        ("var/lib/strixd/strixd.db", 0o600),
        ("usr/bin/strixd", 0o755),
        ("usr/lib/systemd/system/strixd.service", 0o644),
    ];
    for (file, mode) in files {
        let path = root.join(file);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("create parent");
        }
        fs::write(&path, b"fixture").expect("write file");
        fs::set_permissions(&path, fs::Permissions::from_mode(mode)).expect("chmod file");
    }
}

#[test]
fn fix_rejects_systemd_state_dir_symlink_chain_without_mutating_victim() {
    let root = TempRoot::new("state-chain");
    seed_managed_tree(root.path());
    let victim_dir = root.path().join("victim-dir");
    fs::create_dir_all(&victim_dir).expect("create victim dir");
    fs::set_permissions(&victim_dir, fs::Permissions::from_mode(0o777)).expect("chmod victim");
    let (uid, gid) = current_ids(root.path());

    // The systemd DynamicUser layout allows var/lib/strixd -> private/strixd.
    // Here private/strixd is itself a symlink to the victim directory.
    fs::remove_dir_all(root.path().join("var/lib/strixd")).expect("remove state dir");
    fs::create_dir_all(root.path().join("var/lib/private")).expect("create private parent");
    symlink("private/strixd", root.path().join("var/lib/strixd")).expect("state dir symlink");
    symlink(&victim_dir, root.path().join("var/lib/private/strixd")).expect("chain symlink");

    let identity = service_identity(root.path());
    let audit = audit_permissions(root.path(), &identity);
    let state_dir = audit
        .entries
        .iter()
        .find(|entry| entry.entry.id == "state_dir")
        .expect("state_dir row");
    assert!(
        state_dir
            .problem
            .as_deref()
            .is_some_and(|problem| problem.contains("0777")),
        "audit should follow the well-known systemd link and see drift: {state_dir:?}"
    );
    assert!(
        state_dir.fixable,
        "state_dir drift should look fixable: {state_dir:?}"
    );

    let outcome = fix_permissions(root.path(), &identity);
    let victim = fs::symlink_metadata(&victim_dir).expect("stat victim dir");
    assert_eq!(
        victim.mode() & 0o7777,
        0o777,
        "victim directory mode mutated: {outcome:?}"
    );
    assert_eq!(
        victim.uid(),
        uid,
        "victim directory uid mutated: {outcome:?}"
    );
    assert_eq!(
        victim.gid(),
        gid,
        "victim directory gid mutated: {outcome:?}"
    );
    assert!(
        outcome.fixed.is_empty(),
        "symlink chain must not report a fix: {outcome:?}"
    );
    assert!(
        outcome
            .failed
            .iter()
            .any(|line| line.contains("var/lib/strixd")
                && line.to_ascii_lowercase().contains("symlink")),
        "expected a clear symlink failure: {outcome:?}"
    );
}

#[test]
fn fix_rejects_symlink_chain_owner_drift_without_chowning_victim() {
    let root = TempRoot::new("state-chain-owner");
    let victim_dir = root.path().join("victim-dir");
    fs::create_dir_all(&victim_dir).expect("create victim dir");
    fs::set_permissions(&victim_dir, fs::Permissions::from_mode(0o777)).expect("chmod victim");
    let (uid, gid) = current_ids(root.path());
    fs::create_dir_all(root.path().join("var/lib/private")).expect("create private parent");
    symlink("private/strixd", root.path().join("var/lib/strixd")).expect("state dir symlink");
    symlink(&victim_dir, root.path().join("var/lib/private/strixd")).expect("chain symlink");

    // A service identity that differs from the test user forces owner drift;
    // as root the old path-based code would chown the victim, as non-root it
    // would fail chown but still chmod the victim through the symlink.
    let identity = PermIdentity {
        root_uid: uid,
        root_gid: gid,
        service_uid: Some(uid.wrapping_add(1)),
        service_gid: Some(gid.wrapping_add(1)),
    };
    let audit = audit_permissions(root.path(), &identity);
    let state_dir = audit
        .entries
        .iter()
        .find(|entry| entry.entry.id == "state_dir")
        .expect("state_dir row");
    assert!(
        state_dir
            .problem
            .as_deref()
            .is_some_and(|problem| problem.contains("owner uid")),
        "audit should see owner drift through the systemd link: {state_dir:?}"
    );
    assert!(
        state_dir.fixable,
        "state_dir drift should look fixable: {state_dir:?}"
    );

    let outcome = fix_permissions(root.path(), &identity);
    let victim = fs::symlink_metadata(&victim_dir).expect("stat victim dir");
    assert_eq!(
        victim.mode() & 0o7777,
        0o777,
        "victim directory mode mutated: {outcome:?}"
    );
    assert_eq!(
        victim.uid(),
        uid,
        "victim directory uid mutated: {outcome:?}"
    );
    assert_eq!(
        victim.gid(),
        gid,
        "victim directory gid mutated: {outcome:?}"
    );
    assert!(
        outcome.fixed.is_empty(),
        "symlink chain must not report a fix: {outcome:?}"
    );
    assert!(
        outcome
            .failed
            .iter()
            .any(|line| line.contains("var/lib/strixd")
                && line.to_ascii_lowercase().contains("symlink")),
        "expected a clear symlink failure: {outcome:?}"
    );
}

#[test]
fn fix_rejects_parent_directory_symlink_for_managed_child() {
    let root = TempRoot::new("parent-link");
    seed_managed_tree(root.path());
    let victim_dir = root.path().join("victim-dir");
    let victim_models = victim_dir.join("models");
    fs::create_dir_all(&victim_models).expect("create victim models");
    fs::set_permissions(&victim_models, fs::Permissions::from_mode(0o777)).expect("chmod victim");
    let (uid, gid) = current_ids(root.path());

    fs::remove_dir_all(root.path().join("var/lib/strixd")).expect("remove state dir");
    symlink(&victim_dir, root.path().join("var/lib/strixd")).expect("parent symlink");

    let identity = service_identity(root.path());
    let audit = audit_permissions(root.path(), &identity);
    let models = audit
        .entries
        .iter()
        .find(|entry| entry.entry.id == "models_dir")
        .expect("models_dir row");
    assert!(
        models.fixable,
        "models drift should look fixable: {models:?}"
    );

    let outcome = fix_permissions(root.path(), &identity);
    let victim = fs::symlink_metadata(&victim_models).expect("stat victim models");
    assert_eq!(
        victim.mode() & 0o7777,
        0o777,
        "victim child mode mutated: {outcome:?}"
    );
    assert_eq!(victim.uid(), uid, "victim child uid mutated: {outcome:?}");
    assert_eq!(victim.gid(), gid, "victim child gid mutated: {outcome:?}");
    assert!(
        outcome
            .failed
            .iter()
            .any(|line| line.contains("models") && line.to_ascii_lowercase().contains("symlink")),
        "expected a clear symlink failure for models: {outcome:?}"
    );
    assert!(
        outcome.fixed.iter().all(|line| !line.contains("models")),
        "models must not be reported fixed: {outcome:?}"
    );
}

#[test]
fn fix_rejects_leaf_symlink_to_victim_file() {
    let root = TempRoot::new("leaf-link");
    seed_managed_tree(root.path());
    let victim = root.path().join("victim-file");
    fs::write(&victim, b"victim").expect("write victim");
    fs::set_permissions(&victim, fs::Permissions::from_mode(0o600)).expect("chmod victim");
    let (uid, gid) = current_ids(root.path());

    let db = root.path().join("var/lib/strixd/strixd.db");
    fs::remove_file(&db).expect("remove db");
    symlink(&victim, &db).expect("leaf symlink");

    let identity = service_identity(root.path());
    let outcome = fix_permissions(root.path(), &identity);
    let victim_meta = fs::symlink_metadata(&victim).expect("stat victim");
    assert_eq!(victim_meta.mode() & 0o7777, 0o600, "outcome: {outcome:?}");
    assert_eq!(victim_meta.uid(), uid, "outcome: {outcome:?}");
    assert_eq!(victim_meta.gid(), gid, "outcome: {outcome:?}");
    assert!(
        outcome.failed.iter().any(|line| line.contains("strixd.db")),
        "leaf symlink must fail: {outcome:?}"
    );
    assert!(
        outcome.fixed.iter().all(|line| !line.contains("strixd.db")),
        "leaf symlink must not be reported fixed: {outcome:?}"
    );
}

#[test]
fn fix_permissions_race_swap_never_mutates_victim() {
    let root = TempRoot::new("race-swap");
    seed_managed_tree(root.path());
    let target = root.path().join("var/lib/strixd/strixd.db");
    let victim = root.path().join("victim-file");
    fs::write(&victim, b"victim").expect("write victim");
    fs::set_permissions(&victim, fs::Permissions::from_mode(0o600)).expect("chmod victim");
    let (uid, gid) = current_ids(root.path());
    let identity = service_identity(root.path());

    let stop = Arc::new(AtomicBool::new(false));
    let _stop_guard = StopOnDrop(Arc::clone(&stop));
    let stop_swapper = Arc::clone(&stop);
    let swap_target = target.clone();
    let swap_victim = victim.clone();
    let (swapping, first_swap) = std::sync::mpsc::channel();
    let swapper = std::thread::spawn(move || {
        let mut swaps = 0_u64;
        while !stop_swapper.load(Ordering::Relaxed) {
            let _ = fs::remove_file(&swap_target);
            if let Ok(file) = fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .open(&swap_target)
            {
                drop(file);
            }
            let _ = fs::set_permissions(&swap_target, fs::Permissions::from_mode(0o666));
            std::thread::yield_now();
            let _ = fs::remove_file(&swap_target);
            let _ = symlink(&swap_victim, &swap_target);
            swaps += 1;
            let _ = swapping.send(());
            std::thread::yield_now();
        }
        swaps
    });
    // On a busy machine the loop below could finish before the new thread ever ran.
    first_swap
        .recv_timeout(std::time::Duration::from_secs(30))
        .expect("swapper did not start");

    let mut violation: Option<String> = None;
    let mut saw_failure = false;
    let mut saw_fixed = false;
    for _ in 0..200 {
        let outcome = fix_permissions(root.path(), &identity);
        let victim_meta = fs::symlink_metadata(&victim).expect("stat victim");
        if victim_meta.mode() & 0o7777 != 0o600
            || victim_meta.uid() != uid
            || victim_meta.gid() != gid
        {
            violation = Some(format!(
                "victim mutated: mode {:04o} uid {} gid {}; outcome {outcome:?}",
                victim_meta.mode() & 0o7777,
                victim_meta.uid(),
                victim_meta.gid()
            ));
            break;
        }
        if outcome.failed.iter().any(|line| line.contains("strixd.db")) {
            saw_failure = true;
        }
        if outcome.fixed.iter().any(|line| line.contains("strixd.db")) {
            saw_fixed = true;
        }
        if saw_failure && saw_fixed {
            break;
        }
    }
    stop.store(true, Ordering::Relaxed);
    let swaps = swapper.join().expect("join swapper");
    assert!(violation.is_none(), "{}", violation.unwrap_or_default());
    assert!(swaps > 0, "swapper did not run");

    // With a symlink left in place, the outcome must report failure/no fix.
    let _ = fs::remove_file(&target);
    symlink(&victim, &target).expect("plant leaf symlink");
    let final_outcome = fix_permissions(root.path(), &identity);
    assert!(
        final_outcome
            .fixed
            .iter()
            .all(|line| !line.contains("strixd.db")),
        "outcome: {final_outcome:?}"
    );
    assert!(
        final_outcome
            .failed
            .iter()
            .any(|line| line.contains("strixd.db")),
        "outcome: {final_outcome:?}"
    );
    let victim_meta = fs::symlink_metadata(&victim).expect("stat victim");
    assert_eq!(
        victim_meta.mode() & 0o7777,
        0o600,
        "outcome: {final_outcome:?}"
    );
    assert_eq!(victim_meta.uid(), uid, "outcome: {final_outcome:?}");
    assert_eq!(victim_meta.gid(), gid, "outcome: {final_outcome:?}");
}

#[test]
fn fix_regular_drifted_file_via_fd_converges_mode() {
    let root = TempRoot::new("regular-drift");
    seed_managed_tree(root.path());
    let db = root.path().join("var/lib/strixd/strixd.db");
    fs::set_permissions(&db, fs::Permissions::from_mode(0o666)).expect("chmod drift");
    let before = fs::symlink_metadata(&db).expect("stat before");

    let identity = service_identity(root.path());
    let audit = audit_permissions(root.path(), &identity);
    assert_eq!(audit.drifted_count(), 1, "{:?}", audit.entries);

    let outcome = fix_permissions(root.path(), &identity);
    assert_eq!(outcome.fixed.len(), 1, "outcome: {outcome:?}");
    assert!(outcome.failed.is_empty(), "outcome: {outcome:?}");
    let after = fs::symlink_metadata(&db).expect("stat after");
    assert_eq!(after.mode() & 0o7777, 0o600);
    assert_eq!(after.dev(), before.dev());
    assert_eq!(after.ino(), before.ino());
    assert_eq!(after.uid(), before.uid());
    assert_eq!(after.gid(), before.gid());
    assert_eq!(audit_permissions(root.path(), &identity).drifted_count(), 0);
}

#[test]
fn fix_converges_systemd_state_dir_symlink_target_via_nofollow_walk() {
    let root = TempRoot::new("systemd-fix");
    let private_dir = root.path().join("var/lib/private/strixd");
    let models = private_dir.join("models");
    fs::create_dir_all(&models).expect("create private state tree");
    fs::set_permissions(&private_dir, fs::Permissions::from_mode(0o777)).expect("chmod state");
    fs::set_permissions(&models, fs::Permissions::from_mode(0o777)).expect("chmod models");
    let db = private_dir.join("strixd.db");
    fs::write(&db, b"fixture").expect("write db");
    fs::set_permissions(&db, fs::Permissions::from_mode(0o666)).expect("chmod db");
    let link = root.path().join("var/lib/strixd");
    symlink("private/strixd", &link).expect("systemd state_dir symlink");

    let identity = service_identity(root.path());
    let audit = audit_permissions(root.path(), &identity);
    assert_eq!(audit.drifted_count(), 3, "{:?}", audit.entries);

    let outcome = fix_permissions(root.path(), &identity);
    assert_eq!(outcome.fixed.len(), 3, "outcome: {outcome:?}");
    assert!(outcome.failed.is_empty(), "outcome: {outcome:?}");
    assert!(
        fs::symlink_metadata(&link)
            .expect("stat link")
            .file_type()
            .is_symlink(),
        "systemd symlink must stay a symlink"
    );
    assert_eq!(
        fs::metadata(&private_dir).expect("stat state").mode() & 0o7777,
        0o750
    );
    assert_eq!(
        fs::metadata(&models).expect("stat models").mode() & 0o7777,
        0o750
    );
    assert_eq!(fs::metadata(&db).expect("stat db").mode() & 0o7777, 0o600);
    assert_eq!(audit_permissions(root.path(), &identity).drifted_count(), 0);
}
