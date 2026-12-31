//! Root cross-layer characterization for the command-owned sync use case.

mod common;

use ::test_support::add;
use common::RecordingProgress;
use gat_command::{SyncChanges, SyncError, SyncRequest};
use gat_core::config::{Config, ConfigScope, MaterializationMode};
use gat_core::lock::{Lock, LockShardLevels};
use gat_core::progress::{
    ActivityBackend, NoopProgress, ProgressActivity, ProgressOperation, ProgressReporter,
    ProgressSpec, ProgressTask,
};
use gat_core::selection::Selection;
use gat_engine::Repository as Repo;
use gat_io::CacheRoot;
use std::path::{Path, PathBuf};
use test_support::{git_repo_with_initial_commit as test_repo, remote_add_with_default};
use test_support_git::{commit_all, run_git};

fn layout(root: &Path) -> gat_io::RepositoryLayout {
    gat_io::RepositoryLayout::at(root.to_path_buf())
}

fn cache_root(repo: &Repo) -> CacheRoot {
    gat_engine::test_support::cache_root(repo)
}

fn request() -> SyncRequest {
    SyncRequest {
        selection: Selection::root().into(),
        force: false,
        dry_run: false,
        trust_state: false,
        fetch: false,
        repair: false,
        remote: None,
        rematerialize: false,
    }
}

fn push(repo: &Repo, progress: &dyn ProgressReporter) {
    gat_command::push(
        repo,
        gat_command::TransferRequest {
            selection: Selection::root().into(),
            ..gat_command::TransferRequest::default()
        },
        progress,
    )
    .unwrap();
}

/// Observe the phases of the one file counter without changing scheduling.
struct OnSync<F>(std::sync::Arc<SyncObserver<F>>);

struct SyncObserver<F>(std::sync::Mutex<F>);

impl<F: FnMut(&ProgressActivity) + Send + 'static> OnSync<F> {
    fn new(observe: F) -> Self {
        Self(std::sync::Arc::new(SyncObserver(std::sync::Mutex::new(
            observe,
        ))))
    }
}

impl<F: FnMut(&ProgressActivity) + Send + 'static> ProgressReporter for OnSync<F> {
    fn begin(&self, spec: ProgressSpec) -> ProgressTask {
        if spec.operation() == ProgressOperation::Synchronizing {
            ProgressTask::from_backend(self.0.clone())
        } else {
            NoopProgress.begin(spec)
        }
    }
}

impl<F: FnMut(&ProgressActivity) + Send> ActivityBackend for SyncObserver<F> {
    fn inc(&self, _: u64) {}
    fn set_activity(&self, activity: &ProgressActivity) {
        self.0.lock().unwrap()(activity);
    }
    fn finish(&self) {}
}

fn cancel_after(repo: &Repo, request: SyncRequest, step: ProgressActivity) -> SyncChanges {
    cancel_after_nth(repo, request, step, 1)
}

/// Interrupt precisely between steps, after the nth occurrence published its work.
fn cancel_after_nth(
    repo: &Repo,
    request: SyncRequest,
    step: ProgressActivity,
    mut nth: usize,
) -> SyncChanges {
    let mut operation = gat_engine::DesiredOperation::acquire(repo, &NoopProgress)
        .unwrap()
        .finish_selection();
    let cancellation = operation.transfer_cancellation();
    let mut active = false;
    let progress = OnSync::new(move |activity| {
        if *activity == step {
            active = true;
        } else if active && *activity == ProgressActivity::Working {
            active = false;
            nth -= 1;
            if nth == 0 {
                cancellation.cancel();
            }
        }
    });
    let error = gat_command::test_support::sync_with_operation(
        &mut operation,
        request,
        0,
        false,
        &progress,
    )
    .unwrap_err();
    let SyncError::Partial { source, effects } = error else {
        panic!("expected completed work before interruption, got {error:?}");
    };
    assert!(matches!(*source, SyncError::Repository(inner)
        if matches!(*inner, gat_engine::RepositoryError::Cancelled)));
    effects
}

#[cfg(unix)]
#[test]
fn sync_finishes_progress_when_reconciliation_fails_mid_run() {
    use std::os::unix::fs::symlink;

    let tmp = test_repo();
    let repo = ::test_support::repository(tmp.path());
    let outside = tempfile::tempdir().unwrap();
    symlink(outside.path(), tmp.path().join("link")).unwrap();
    let ingested = cache_root(&repo)
        .writer()
        .ingest(&b"payload"[..])
        .unwrap()
        .0;
    let mut lock = Lock::default();
    lock.upsert(
        gat_core::lexical_path::GatPath::parse_canonical("link/out.bin").unwrap(),
        ingested.oid,
    );
    repo.publish_lock_fixture(&lock).unwrap();

    let progress = RecordingProgress::new();
    let error = gat_command::sync(
        &repo,
        SyncRequest {
            trust_state: true,
            ..request()
        },
        &progress,
    )
    .unwrap_err();

    assert!(matches!(
        error,
        SyncError::Reconciliation(ref source)
            if matches!(
                source.kind(),
                gat_engine::SyncErrorKind::WorktreePath {
                    kind: gat_engine::SyncWorktreePathFailureKind::OutsideRepository,
                    ..
                }
            )
    ));
    assert!(progress.tasks().iter().all(|task| task.finished));
}

#[test]
fn repair_then_rematerialize_reuses_one_snapshot_and_rematerializes_once() {
    common::enter_remote_runtime!();
    let tmp = test_repo();
    let repo = ::test_support::repository(tmp.path());
    repo.write_config_fixture(&Config {
        cache: gat_core::config::CacheConfig {
            materialization_strategy: Some(MaterializationMode::Copy.into()),
            ..Default::default()
        },
        ..Default::default()
    })
    .unwrap();
    let paths = ["a.bin", "b.bin", "c.bin", "d.bin"];
    for (index, path) in paths.iter().enumerate() {
        std::fs::write(tmp.path().join(path), format!("content-{index}")).unwrap();
    }
    add(
        &repo,
        &paths.iter().map(PathBuf::from).collect::<Vec<_>>(),
        &NoopProgress,
    )
    .unwrap();
    commit_all(tmp.path(), "add files");
    let remote_dir = tempfile::tempdir().unwrap();
    remote_add_with_default(
        &repo,
        "origin",
        test_support_git::file_remote_url(remote_dir.path()),
    )
    .unwrap();
    push(&repo, &NoopProgress);

    let oid = gat_io::LockStore::load_repository(&layout(tmp.path()))
        .unwrap()
        .entries
        .iter()
        .find(|entry| entry.path == "a.bin")
        .unwrap()
        .oid;
    let root = cache_root(&repo);
    let object = root.object_path_for_test(&oid);
    root.make_object_writable_for_test(&oid).unwrap();
    std::fs::write(&object, b"corrupted").unwrap();
    let mut config = repo.load_config_scoped(ConfigScope::Project).unwrap();
    config.cache.materialization_strategy = Some(MaterializationMode::Symlink.into());
    repo.write_scoped_config_fixture(&config, ConfigScope::Project)
        .unwrap();

    let config_loads_before = gat_engine::test_support::config_loads();
    let remote_opens_before = gat_engine::test_support::remote_opens();
    let rematerialize_before = gat_engine::test_support::do_rematerialize_calls();
    let progress = RecordingProgress::new();
    let outcome = gat_command::sync(
        &repo,
        SyncRequest {
            rematerialize: true,
            repair: true,
            ..request()
        },
        &progress,
    )
    .unwrap();
    assert_activity_progress(
        &progress,
        ProgressActivity::RepairingObjects,
        [2, 3],
        paths.len() as u64,
    );
    let rematerialize_after = gat_engine::test_support::do_rematerialize_calls();

    assert_eq!(outcome.outcome.rematerialized, paths.len());
    assert_eq!(rematerialize_after - rematerialize_before, paths.len());
    assert_eq!(
        gat_engine::test_support::config_loads() - config_loads_before,
        1
    );
    assert_eq!(
        gat_engine::test_support::remote_opens() - remote_opens_before,
        1
    );
}

#[test]
fn many_paths_resolve_snapshot_policy_once() {
    let tmp = test_repo();
    let repo = ::test_support::repository(tmp.path());
    let paths: Vec<PathBuf> = (0..50)
        .map(|index| {
            let path = PathBuf::from(format!("file{index}.bin"));
            std::fs::write(tmp.path().join(&path), format!("content {index}")).unwrap();
            path
        })
        .collect();
    add(&repo, &paths, &NoopProgress).unwrap();
    commit_all(tmp.path(), "add files");
    for (index, path) in paths.iter().enumerate() {
        std::fs::write(tmp.path().join(path), format!("edited {index}")).unwrap();
    }

    let config_loads_before = gat_engine::test_support::config_loads();
    let policy_compilations_before = gat_engine::test_support::policy_compilations();
    let cache_location_resolutions_before = gat_engine::test_support::cache_location_resolutions();
    gat_command::sync(
        &repo,
        SyncRequest {
            force: true,
            ..request()
        },
        &NoopProgress,
    )
    .unwrap();
    assert_eq!(
        gat_engine::test_support::config_loads() - config_loads_before,
        1
    );
    assert_eq!(
        gat_engine::test_support::policy_compilations() - policy_compilations_before,
        1
    );
    assert_eq!(
        gat_engine::test_support::cache_location_resolutions() - cache_location_resolutions_before,
        1
    );
}

#[test]
fn hook_fetch_sync_and_repair_share_one_operation() {
    common::enter_remote_runtime!();
    let tmp = test_repo();
    let repo = ::test_support::repository(tmp.path());
    repo.write_config_fixture(&Config {
        cache: gat_core::config::CacheConfig {
            materialization_strategy: Some(MaterializationMode::Copy.into()),
            ..Default::default()
        },
        sync: gat_core::config::SyncConfig {
            auto_fetch: Some(true),
            auto_repair: Some(true),
            ..Default::default()
        },
        ..Default::default()
    })
    .unwrap();
    for path in ["a.bin", "b.bin"] {
        std::fs::write(tmp.path().join(path), b"hello").unwrap();
    }
    add(
        &repo,
        &[PathBuf::from("a.bin"), PathBuf::from("b.bin")],
        &NoopProgress,
    )
    .unwrap();
    commit_all(tmp.path(), "add files");
    let remote_dir = tempfile::tempdir().unwrap();
    remote_add_with_default(
        &repo,
        "origin",
        test_support_git::file_remote_url(remote_dir.path()),
    )
    .unwrap();
    push(&repo, &NoopProgress);

    let oid = gat_io::LockStore::load_repository(&layout(tmp.path()))
        .unwrap()
        .entries[0]
        .oid;
    let root = cache_root(&repo);
    let object = root.object_path_for_test(&oid);
    root.make_object_writable_for_test(&oid).unwrap();
    std::fs::write(&object, b"corrupted").unwrap();
    std::fs::write(tmp.path().join("a.bin"), b"edited a").unwrap();
    std::fs::write(tmp.path().join("b.bin"), b"edited b").unwrap();

    let config_loads_before = gat_engine::test_support::config_loads();
    let remote_opens_before = gat_engine::test_support::remote_opens();
    gat_command::hook(&repo, &NoopProgress).unwrap();

    assert_eq!(
        gat_engine::test_support::config_loads() - config_loads_before,
        1
    );
    assert_eq!(
        gat_engine::test_support::remote_opens() - remote_opens_before,
        1
    );
    assert_eq!(std::fs::read(object).unwrap(), b"hello");
}

#[test]
fn hook_never_rematerializes_after_strategy_change() {
    let tmp = test_repo();
    let repo = ::test_support::repository(tmp.path());
    repo.write_config_fixture(&Config {
        cache: gat_core::config::CacheConfig {
            materialization_strategy: Some(MaterializationMode::Copy.into()),
            ..Default::default()
        },
        ..Default::default()
    })
    .unwrap();
    std::fs::write(tmp.path().join("a.bin"), b"hello").unwrap();
    add(&repo, &[PathBuf::from("a.bin")], &NoopProgress).unwrap();
    commit_all(tmp.path(), "add file");
    gat_command::hook(&repo, &NoopProgress).unwrap();

    let mut config = repo.load_config_scoped(ConfigScope::Project).unwrap();
    config.cache.materialization_strategy = Some(MaterializationMode::Symlink.into());
    repo.write_scoped_config_fixture(&config, ConfigScope::Project)
        .unwrap();
    let outcome = gat_command::hook(&repo, &NoopProgress).unwrap();

    assert_eq!(outcome.outcome.rematerialized, 0);
    assert!(
        !std::fs::symlink_metadata(tmp.path().join("a.bin"))
            .unwrap()
            .file_type()
            .is_symlink()
    );
}

#[test]
fn cold_sync_preview_reads_the_lock_once_without_creating_state() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let tmp = test_repo();
    let repo = ::test_support::repository(tmp.path());
    let path = tmp.path().join("gat.lock");
    gat_io::LockStore::publish_file_atomic(&Lock::default(), &path).unwrap();
    let reads = Arc::new(AtomicUsize::new(0));
    let observed = reads.clone();
    let _hook = gat_io::lock_race_test_hooks::install(path, move |_| {
        observed.fetch_add(1, Ordering::Relaxed);
    });
    let preview = gat_command::sync(
        &repo,
        SyncRequest {
            dry_run: true,
            ..request()
        },
        &NoopProgress,
    )
    .unwrap();

    assert!(preview.outcome.dry_run);
    assert_eq!(reads.load(Ordering::Relaxed), 1);
    assert!(
        gat_io::StateStore::open_if_exists(&layout(tmp.path()))
            .unwrap()
            .is_none()
    );
}

#[test]
fn sync_preview_never_plans_against_a_rewritten_ledger() {
    struct PublishAtPlanning {
        root: PathBuf,
        lock: Lock,
    }
    impl ProgressReporter for PublishAtPlanning {
        fn begin(&self, spec: ProgressSpec) -> ProgressTask {
            if spec.operation() == ProgressOperation::Synchronizing {
                let lease = std::fs::File::options()
                    .write(true)
                    .open(self.root.join(".gat/state/sync.lock"))
                    .unwrap();
                lease
                    .try_lock()
                    .expect("planning must not hold the repository lock");
                gat_io::StateStore::open(&layout(&self.root))
                    .unwrap()
                    .remove_exact(std::slice::from_ref(&self.lock.entries[0].path))
                    .unwrap();
                gat_io::LockStore::publish_file_atomic(&self.lock, &self.root.join("gat.lock"))
                    .unwrap();
            }
            NoopProgress.begin(spec)
        }
    }

    let tmp = test_repo();
    let repo = ::test_support::repository(tmp.path());
    let root = tmp.path().to_owned();
    std::fs::write(root.join("a.bin"), b"tracked").unwrap();
    add(&repo, &[PathBuf::from("a.bin")], &NoopProgress).unwrap();
    let lock = gat_io::LockStore::load_repository(&layout(&root)).unwrap();
    repo.publish_lock_fixture(&Lock::default()).unwrap();

    // The observed pair (empty lock, materialized file) plans a removal, and
    // the published one (tracked, but not materialized) needs no change. Rows
    // read from the rewritten ledger count for neither, so the preview starts
    // over and answers for the published pair.
    let preview = gat_command::sync(
        &repo,
        SyncRequest {
            dry_run: true,
            ..request()
        },
        &PublishAtPlanning { root, lock },
    )
    .unwrap();
    assert_eq!(preview.outcome.removed, 0);
    assert!(preview.outcome.is_clean());
    assert!(tmp.path().join("a.bin").exists());
    assert_eq!(
        gat_io::LockStore::load_repository(&layout(tmp.path()))
            .unwrap()
            .entries
            .len(),
        1
    );
}

/// The count follows every path sync finishes, including those that need no
/// change, except under trust-state, which visits only changed paths.
#[test]
fn sync_progress_counts_each_visited_file_once() {
    let tmp = test_repo();
    let repo = ::test_support::repository(tmp.path());
    let files = ["a.bin", "b.bin", "c.bin"].map(PathBuf::from);
    for file in &files {
        std::fs::write(tmp.path().join(file), file.to_str().unwrap()).unwrap();
    }
    add(&repo, &files, &NoopProgress).unwrap();
    gat_command::sync(&repo, request(), &NoopProgress).unwrap();
    std::fs::remove_file(tmp.path().join("b.bin")).unwrap();

    for (dry_run, trust_state, visited) in [
        (true, false, 3),
        (false, false, 3),
        (true, true, 0),
        (false, true, 0),
    ] {
        let progress = RecordingProgress::new();
        gat_command::sync(
            &repo,
            SyncRequest {
                dry_run,
                trust_state,
                ..request()
            },
            &progress,
        )
        .unwrap();
        let task = progress.only(ProgressOperation::Synchronizing);
        assert_eq!(task.unit, Some(gat_core::progress::ProgressUnit::Files));
        assert_eq!(task.total, None);
        assert_eq!(
            task.position, visited,
            "dry_run={dry_run} trust_state={trust_state}"
        );
    }
}

#[test]
fn a_previewed_reshape_shares_one_progress_task_with_reconciliation() {
    let tmp = test_repo();
    let repo = ::test_support::repository(tmp.path());
    std::fs::write(tmp.path().join("a.bin"), b"payload").unwrap();
    add(&repo, &[PathBuf::from("a.bin")], &NoopProgress).unwrap();
    let mut config = repo.load_config_scoped(ConfigScope::Project).unwrap();
    config.lock.shard_levels = Some(LockShardLevels::new(2).unwrap());
    repo.write_scoped_config_fixture(&config, ConfigScope::Project)
        .unwrap();

    let dry_run = SyncRequest {
        dry_run: true,
        ..request()
    };
    let preview = gat_command::sync(&repo, dry_run.clone(), &NoopProgress).unwrap();
    assert!(tmp.path().join("gat.lock").is_file());

    let progress = RecordingProgress::new();
    let outcome = gat_command::sync(&repo, request(), &progress).unwrap();
    let settled = gat_command::sync(&repo, dry_run, &NoopProgress).unwrap();

    assert_eq!(preview.changes(), outcome.changes());
    assert_eq!(settled.reshaped, None);
    assert_eq!(
        outcome.reshaped,
        Some(gat_core::lock::LockShardLevels::new(2).unwrap())
    );
    assert_eq!(
        progress.count_of(gat_core::progress::ProgressOperation::Synchronizing),
        1
    );
    let task = progress.only(gat_core::progress::ProgressOperation::Synchronizing);
    assert!(
        task.activities
            .contains(&gat_core::progress::ProgressActivity::ReconcilingWorkingTree)
    );
    assert!(
        !task
            .activities
            .contains(&gat_core::progress::ProgressActivity::ValidatingWorkingTree)
    );
    assert_eq!(progress.max_active_tasks(), 1);
}

#[test]
fn a_local_sync_takes_the_stat_of_every_lock_file_once() {
    let tmp = test_repo();
    let repo = ::test_support::repository(tmp.path());
    std::fs::write(tmp.path().join("a.bin"), b"payload").unwrap();
    add(&repo, &[PathBuf::from("a.bin")], &NoopProgress).unwrap();
    for hook in [false, true] {
        std::fs::remove_file(tmp.path().join("a.bin")).unwrap();
        let before = gat_io::lock_test_support::shard_stat_passes();
        let outcome = if hook {
            gat_command::hook(&repo, &NoopProgress)
        } else {
            gat_command::sync(&repo, request(), &NoopProgress)
        }
        .unwrap();
        assert_eq!(outcome.outcome.materialized, 1);
        assert_eq!(gat_io::lock_test_support::shard_stat_passes() - before, 1);
    }
}

#[test]
fn sync_and_hook_return_reports_with_the_same_unresolved_paths() {
    let tmp = test_repo();
    let repo = ::test_support::repository(tmp.path());
    repo.write_config_fixture(&Config {
        cache: gat_core::config::CacheConfig {
            materialization_strategy: Some(MaterializationMode::Copy.into()),
            ..Default::default()
        },
        ..Default::default()
    })
    .unwrap();
    std::fs::write(tmp.path().join("local.bin"), b"original").unwrap();
    add(&repo, &[PathBuf::from("local.bin")], &NoopProgress).unwrap();
    commit_all(tmp.path(), "track local.bin");
    std::fs::write(tmp.path().join("local.bin"), b"locally edited").unwrap();

    let synced = gat_command::sync(&repo, request(), &NoopProgress).unwrap();
    let hooked = gat_command::hook(&repo, &NoopProgress).unwrap();
    assert!(!synced.is_clean());
    assert!(!hooked.is_clean());
    assert_eq!(synced.outcome.conflicts, vec!["local.bin".to_string()]);
    assert_eq!(hooked.outcome.conflicts, synced.outcome.conflicts);
    assert_eq!(hooked.outcome.missing, synced.outcome.missing);
    assert_eq!(hooked.outcome.corrupted, synced.outcome.corrupted);
    assert_eq!(
        std::fs::read(tmp.path().join("local.bin")).unwrap(),
        b"locally edited"
    );
}

/// `sync.trust_state` also governs Git hooks: they reconcile only paths whose
/// desired content changed, so local edits of unchanged paths go unnoticed.
/// A local file at a changed or newly desired path stays a conflict. A rebuilt ledger still forces a validating hook.
#[test]
fn hook_honors_configured_trust_state_until_validation_is_required() {
    let tmp = test_repo();
    let dir = tmp.path();
    let repo = ::test_support::repository(dir);
    repo.write_config_fixture(&Config {
        cache: gat_core::config::CacheConfig {
            materialization_strategy: Some(MaterializationMode::Copy.into()),
            ..Default::default()
        },
        sync: gat_core::config::SyncConfig {
            trust_state: Some(true),
            ..Default::default()
        },
        ..Default::default()
    })
    .unwrap();
    std::fs::write(dir.join("a.bin"), b"original a").unwrap();
    std::fs::write(dir.join("b.bin"), b"original b").unwrap();
    add(
        &repo,
        &[PathBuf::from("a.bin"), PathBuf::from("b.bin")],
        &NoopProgress,
    )
    .unwrap();
    commit_all(dir, "track a.bin and b.bin");
    let hook = || gat_command::hook(&repo, &NoopProgress).unwrap();
    assert!(hook().is_clean());

    // Unchanged desired content: the edit is not inspected, reported, or restored.
    std::fs::write(dir.join("a.bin"), b"local edit").unwrap();
    std::fs::remove_file(dir.join("b.bin")).unwrap();
    let untouched = hook();
    assert!(untouched.is_clean());
    assert_eq!(std::fs::read(dir.join("a.bin")).unwrap(), b"local edit");
    assert!(!dir.join("b.bin").exists());

    // Local files at changed or newly desired paths are never overwritten.
    let next = cache_root(&repo).writer().ingest(&b"next"[..]).unwrap().0;
    let mut lock = gat_io::LockStore::load_repository(&layout(dir)).unwrap();
    for path in ["a.bin", "c.bin"] {
        lock.upsert(
            gat_core::lexical_path::GatPath::parse_canonical(path).unwrap(),
            next.oid,
        );
    }
    repo.publish_lock_fixture(&lock).unwrap();
    std::fs::write(dir.join("c.bin"), b"unmanaged").unwrap();
    let changed = hook();
    assert_eq!(changed.outcome.conflicts, ["a.bin", "c.bin"]);
    assert_eq!(std::fs::read(dir.join("a.bin")).unwrap(), b"local edit");
    assert_eq!(std::fs::read(dir.join("c.bin")).unwrap(), b"unmanaged");
    assert!(!dir.join("b.bin").exists());

    // A ledger that requires validation makes the hook validate every path.
    std::fs::write(dir.join("a.bin"), b"second edit").unwrap();
    std::fs::remove_file(dir.join("c.bin")).unwrap();
    gat_io::StateStore::open(&layout(dir))
        .unwrap()
        .set_validation_required(true)
        .unwrap();
    let validated = hook();
    assert_eq!(validated.outcome.conflicts, vec!["a.bin".to_string()]);
    assert_eq!(validated.outcome.materialized, 2);
    assert_eq!(std::fs::read(dir.join("a.bin")).unwrap(), b"second edit");
    assert_eq!(std::fs::read(dir.join("b.bin")).unwrap(), b"original b");
}

/// A hook-shaped state change: `tracked.bin` and `clean.bin` are pushed and
/// materialized, then `gat.lock` points `tracked.bin` at an older pushed
/// object that is no longer cached, as a checkout of another branch would.
/// `clean.bin`'s object is dropped from the cache too, although no action
/// needs it. Returns the remote directory guard and the two objects.
fn checkout_needing_one_uncached_object(
    dir: &Path,
    repo: &Repo,
) -> (tempfile::TempDir, gat_core::oid::Oid, gat_core::oid::Oid) {
    repo.write_config_fixture(&Config {
        cache: gat_core::config::CacheConfig {
            materialization_strategy: Some(MaterializationMode::Copy.into()),
            ..Default::default()
        },
        sync: gat_core::config::SyncConfig {
            auto_fetch: Some(true),
            ..Default::default()
        },
        ..Default::default()
    })
    .unwrap();
    let remote_dir = tempfile::tempdir().unwrap();
    remote_add_with_default(
        repo,
        "origin",
        test_support_git::file_remote_url(remote_dir.path()),
    )
    .unwrap();
    std::fs::write(dir.join("tracked.bin"), b"old").unwrap();
    std::fs::write(dir.join("clean.bin"), b"clean").unwrap();
    add(
        repo,
        &[PathBuf::from("tracked.bin"), PathBuf::from("clean.bin")],
        &NoopProgress,
    )
    .unwrap();
    push(repo, &NoopProgress);
    let old_lock = gat_io::LockStore::load_repository(&layout(dir)).unwrap();
    std::fs::write(dir.join("tracked.bin"), b"new").unwrap();
    add(repo, &[PathBuf::from("tracked.bin")], &NoopProgress).unwrap();
    commit_all(dir, "track files");
    assert!(
        gat_command::sync(repo, request(), &NoopProgress)
            .unwrap()
            .is_clean()
    );

    let oid_of = |lock: &Lock, path: &str| {
        lock.entries
            .iter()
            .find(|entry| entry.path.as_str() == path)
            .unwrap()
            .oid
    };
    let old = oid_of(&old_lock, "tracked.bin");
    let clean = oid_of(&old_lock, "clean.bin");
    let root = cache_root(repo);
    for oid in [old, clean] {
        root.make_object_writable_for_test(&oid).unwrap();
        std::fs::remove_file(root.object_path_for_test(&oid)).unwrap();
    }
    repo.publish_lock_fixture(&old_lock).unwrap();
    (remote_dir, old, clean)
}

#[test]
fn fetch_retries_the_uncached_path_after_a_partial_rebuild() {
    common::enter_remote_runtime!();
    let tmp = test_repo();
    let repo = ::test_support::repository(tmp.path());
    let remote = tempfile::tempdir().unwrap();
    remote_add_with_default(
        &repo,
        "origin",
        test_support_git::file_remote_url(remote.path()),
    )
    .unwrap();
    let file = tmp.path().join("b");
    std::fs::write(tmp.path().join("a"), b"one").unwrap();
    std::fs::write(&file, b"two").unwrap();
    add(
        &repo,
        &[PathBuf::from("a"), PathBuf::from("b")],
        &NoopProgress,
    )
    .unwrap();
    push(&repo, &NoopProgress);
    let cache = cache_root(&repo);
    std::fs::remove_dir_all(cache.display_path().join("blake3")).unwrap();
    // Both passes see the original stat, then lose access just before
    // reading the source. Restore the exact file between invocations.
    let _guard = gat_io::cache_race_test_hooks::install(file.clone(), |path| {
        std::fs::rename(path, path.with_extension("aside")).unwrap();
    });
    let first = gat_command::sync(&repo, request(), &NoopProgress).unwrap();
    assert_eq!(first.outcome.recovered, 1);
    assert_eq!(first.outcome.missing.len(), 1);
    let (path, oid) = &first.outcome.missing[0];
    assert_eq!(path, "b");
    assert!(!cache.presence().contains(oid));
    std::fs::rename(file.with_extension("aside"), &file).unwrap();

    let progress = RecordingProgress::new();
    let retry = gat_command::sync(
        &repo,
        SyncRequest {
            fetch: true,
            ..request()
        },
        &progress,
    )
    .unwrap();
    assert!(retry.is_clean());
    assert_eq!(retry.fetched, 1);
    assert!(cache.presence().contains(oid));
    assert_eq!(std::fs::read(file).unwrap(), b"two");
    assert_eq!(progress.only(ProgressOperation::Synchronizing).position, 2);
}

#[test]
fn local_edits_during_recovery_survive_unless_force_was_requested() {
    for (prior, force, fetch) in [
        (false, false, true),
        (true, false, true),
        (false, true, true),
        (true, true, true),
        (false, false, false),
        (true, true, false),
    ] {
        let tmp = test_repo();
        let dir = tmp.path();
        let repo = ::test_support::repository(dir);
        let destination = dir.join("a.bin");
        let source = dir.join("z.bin");
        if prior {
            std::fs::write(&destination, b"prior").unwrap();
        }
        std::fs::write(&source, b"desired").unwrap();
        add(&repo, &[PathBuf::from("*.bin")], &NoopProgress).unwrap();
        let mut lock = gat_io::LockStore::load_repository(&layout(dir)).unwrap();
        let oid = lock.entries.last().unwrap().oid;
        let path = gat_core::lexical_path::GatPath::parse_canonical("a.bin").unwrap();
        lock.upsert(path.clone(), oid);
        repo.publish_lock_fixture(&lock).unwrap();
        let cache = cache_root(&repo);
        cache.make_object_writable_for_test(&oid).unwrap();
        std::fs::remove_file(cache.object_path_for_test(&oid)).unwrap();

        // The warm source is read only after validation has established
        // what was at the destination and discovered the cache miss.
        let edit = destination.clone();
        let _hook = gat_io::cache_race_test_hooks::install(source, move |_| {
            std::fs::write(&edit, b"concurrent edit").unwrap();
        });
        let progress = RecordingProgress::new();
        let result = gat_command::sync(
            &repo,
            SyncRequest {
                fetch,
                force,
                ..request()
            },
            &progress,
        )
        .unwrap();
        assert_eq!(result.outcome.recovered, 1);
        assert_eq!(result.fetched, 0);
        assert_eq!(progress.only(ProgressOperation::Synchronizing).position, 2);
        if force {
            assert!(result.is_clean());
            assert_eq!(std::fs::read(destination).unwrap(), b"desired");
        } else {
            assert_eq!(result.outcome.conflicts, [path]);
            assert_eq!(std::fs::read(destination).unwrap(), b"concurrent edit");
            assert_eq!(result.outcome.materialized + result.outcome.replaced, 0);
        }
    }
}

#[test]
fn hook_recovers_shared_content_before_considering_auto_fetch() {
    let tmp = test_repo();
    let repo = ::test_support::repository(tmp.path());
    repo.write_config_fixture(&Config {
        sync: gat_core::config::SyncConfig {
            auto_fetch: Some(true),
            ..Default::default()
        },
        ..Default::default()
    })
    .unwrap();
    let paths = [PathBuf::from("a.bin"), PathBuf::from("b.bin")];
    for path in &paths {
        std::fs::write(tmp.path().join(path), b"shared").unwrap();
    }
    add(&repo, &paths, &NoopProgress).unwrap();
    let lock = gat_io::LockStore::load_repository(&layout(tmp.path())).unwrap();
    let oid = lock.entries[0].oid;
    let cache = cache_root(&repo);
    for entire_cache in [true, false] {
        cache.make_object_writable_for_test(&oid).unwrap();
        if entire_cache {
            std::fs::remove_dir_all(cache.display_path()).unwrap();
        } else {
            std::fs::remove_file(cache.object_path_for_test(&oid)).unwrap();
        }
        std::fs::remove_file(tmp.path().join(&paths[0])).unwrap();

        let opens = gat_engine::test_support::remote_opens();
        let progress = RecordingProgress::default();
        let hook = gat_command::hook(&repo, &progress).unwrap();

        assert!(hook.is_clean());
        assert_eq!(hook.fetched, 0);
        assert_eq!(hook.outcome.recovered, 1);
        assert_eq!(hook.outcome.materialized, 1);
        assert_eq!(gat_engine::test_support::remote_opens(), opens);
        assert_eq!(
            std::fs::read(cache.object_path_for_test(&oid)).unwrap(),
            b"shared"
        );
        for path in &paths {
            assert_eq!(std::fs::read(tmp.path().join(path)).unwrap(), b"shared");
        }
        let task = progress.only(ProgressOperation::Synchronizing);
        assert_eq!(task.position, 2);
        assert!(!task.activities.contains(&ProgressActivity::FetchingObjects));
    }
}

/// Hook auto-fetch is demand-driven: only objects behind planned actions are
/// fetched, and they are materialized in the same hook run.
#[test]
fn hook_auto_fetch_fetches_only_objects_the_checkout_needs() {
    common::enter_remote_runtime!();
    for trust_state in [false, true] {
        let tmp = test_repo();
        let repo = ::test_support::repository(tmp.path());
        let (_remote, old, clean) = checkout_needing_one_uncached_object(tmp.path(), &repo);
        let mut config = repo.load_config_scoped(ConfigScope::Project).unwrap();
        config.sync.trust_state = Some(trust_state);
        repo.write_scoped_config_fixture(&config, ConfigScope::Project)
            .unwrap();

        let hooked = gat_command::hook(&repo, &NoopProgress).unwrap();

        assert!(hooked.is_clean(), "trust_state={trust_state}");
        assert_eq!(hooked.fetched, 1, "trust_state={trust_state}");
        assert_eq!(hooked.outcome.replaced, 1, "trust_state={trust_state}");
        assert_eq!(
            std::fs::read(tmp.path().join("tracked.bin")).unwrap(),
            b"old"
        );
        let root = cache_root(&repo);
        assert!(root.object_path_for_test(&old).exists());
        assert!(
            !root.object_path_for_test(&clean).exists(),
            "an object no action needs must not be fetched (trust_state={trust_state})"
        );
    }
}

/// A failed hook fetch still exits successfully and reports what is missing.
#[test]
fn hook_auto_fetch_reports_missing_objects_when_the_remote_is_unavailable() {
    common::enter_remote_runtime!();
    let tmp = test_repo();
    let repo = ::test_support::repository(tmp.path());
    let (remote, old, _) = checkout_needing_one_uncached_object(tmp.path(), &repo);
    drop(remote);

    let hooked = gat_command::hook(&repo, &NoopProgress).unwrap();

    assert_eq!(hooked.fetched, 0);
    assert_eq!(
        hooked.outcome.missing,
        vec![(
            gat_core::lexical_path::GatPath::parse_canonical("tracked.bin").unwrap(),
            old
        )]
    );
    assert_eq!(
        std::fs::read(tmp.path().join("tracked.bin")).unwrap(),
        b"new"
    );
}

/// `gat sync --fetch` fetches the same demand-driven object set as a hook,
/// but a failed fetch fails the invocation.
#[test]
fn sync_fetch_fetches_only_needed_objects_and_fails_when_fetching_fails() {
    common::enter_remote_runtime!();
    let tmp = test_repo();
    let repo = ::test_support::repository(tmp.path());
    let fetching = SyncRequest {
        fetch: true,
        ..request()
    };
    let (remote, old, clean) = checkout_needing_one_uncached_object(tmp.path(), &repo);
    let synced = gat_command::sync(&repo, fetching.clone(), &NoopProgress).unwrap();
    assert!(synced.is_clean());
    assert_eq!(synced.fetched, 1);
    assert_eq!(synced.outcome.replaced, 1);
    assert!(cache_root(&repo).object_path_for_test(&old).exists());
    assert!(!cache_root(&repo).object_path_for_test(&clean).exists());

    let mut lock = gat_io::LockStore::load_repository(&layout(tmp.path())).unwrap();
    lock.upsert(
        gat_core::lexical_path::GatPath::parse_canonical("clean-copy.bin").unwrap(),
        clean,
    );
    // Both the warm copy above and the cached object below can supply
    // bytes before the fetch of the third object fails.
    lock.upsert(
        gat_core::lexical_path::GatPath::parse_canonical("old-copy.bin").unwrap(),
        old,
    );
    let remote_only = gat_core::lexical_path::GatPath::parse_canonical("remote-only.bin").unwrap();
    let unavailable = gat_core::oid::Oid::from_bytes([42; 32]);
    lock.upsert(remote_only.clone(), unavailable);
    repo.publish_lock_fixture(&lock).unwrap();
    drop(remote);
    let result = gat_command::sync(&repo, fetching, &NoopProgress);
    let Err(SyncError::FetchDuringSync { outcome, .. }) = &result else {
        panic!("expected a partial sync, got {result:?}");
    };
    assert_eq!(outcome.outcome.missing, [(remote_only, unavailable)]);
    assert_eq!(outcome.changes().recovered, 1);
    assert_eq!(outcome.outcome.materialized, 2);
    assert_eq!(
        std::fs::read(tmp.path().join("old-copy.bin")).unwrap(),
        b"old"
    );
    assert_eq!(
        std::fs::read(tmp.path().join("clean-copy.bin")).unwrap(),
        b"clean"
    );
    assert!(!tmp.path().join("remote-only.bin").exists());
}

fn assert_activity_progress(
    progress: &RecordingProgress,
    activity: ProgressActivity,
    [before, after]: [u64; 2],
    total: u64,
) {
    let task = progress.only(ProgressOperation::Synchronizing);
    let start = task
        .activities
        .iter()
        .position(|event| *event == activity)
        .unwrap();
    assert_eq!(
        task.activity_positions[start], before,
        "entering {activity:?}"
    );
    assert_eq!(
        task.activity_positions[start + 1],
        after,
        "leaving {activity:?}"
    );
    assert_eq!(task.position, total, "each path counts exactly once");
}

#[test]
fn sync_requires_a_durable_refutation_before_restoring_a_shared_object() {
    common::enter_remote_runtime!();
    for (rematerialize, fetch) in [(true, false), (true, true), (false, false)] {
        let tmp = test_repo();
        let repo = ::test_support::repository(tmp.path());
        repo.write_config_fixture(&Config {
            cache: gat_core::config::CacheConfig {
                materialization_strategy: Some(MaterializationMode::Copy.into()),
                ..Default::default()
            },
            ..Default::default()
        })
        .unwrap();
        for name in ["a", "b", "c"] {
            std::fs::write(tmp.path().join(name), b"old").unwrap();
        }
        add(&repo, &["a".into(), "b".into(), "c".into()], &NoopProgress).unwrap();
        let edited = tmp.path().join("a");
        common::edit_preserving_stat(&edited, b"new");
        let cache = cache_root(&repo);
        let oid = gat_core::oid::Oid::from_bytes(*blake3::hash(b"old").as_bytes());
        cache.make_object_writable_for_test(&oid).unwrap();
        let object = cache.object_path_for_test(&oid);
        std::fs::remove_file(&object).unwrap();
        if !rematerialize {
            // A warm checkout discovers the edit only when looking for
            // another local source for the missing destination.
            std::fs::remove_file(tmp.path().join("b")).unwrap();
        }
        let db = rusqlite::Connection::open(tmp.path().join(".gat/state/state.sqlite3")).unwrap();
        db.execute_batch(
            "CREATE TRIGGER reject_update BEFORE UPDATE OF materialized_proof ON state
             WHEN OLD.path = 'a' BEGIN SELECT RAISE(FAIL, 'test write failure'); END;",
        )
        .unwrap();
        let first = gat_command::sync(
            &repo,
            SyncRequest {
                rematerialize,
                fetch,
                ..request()
            },
            &NoopProgress,
        );
        assert!(first.is_err());
        assert!(
            !object.exists(),
            "publication escaped before the ledger commit"
        );
        db.execute_batch("DROP TRIGGER reject_update").unwrap();

        let retry = gat_command::sync(
            &repo,
            SyncRequest {
                rematerialize: true,
                ..request()
            },
            &NoopProgress,
        )
        .unwrap();
        assert_eq!(retry.outcome.conflicts.len(), 1);
        assert_eq!(std::fs::read(edited).unwrap(), b"new");
        assert_eq!(std::fs::read(object).unwrap(), b"old");
    }
}

#[test]
fn a_late_conflict_does_not_count_twice_when_forced_to_fetch() {
    common::enter_remote_runtime!();
    for available in [true, false] {
        let tmp = test_repo();
        let repo = ::test_support::repository(tmp.path());
        repo.write_config_fixture(&Config {
            cache: gat_core::config::CacheConfig {
                materialization_strategy: Some(MaterializationMode::Copy.into()),
                ..Default::default()
            },
            ..Default::default()
        })
        .unwrap();
        let remote = tempfile::tempdir().unwrap();
        remote_add_with_default(
            &repo,
            "origin",
            test_support_git::file_remote_url(remote.path()),
        )
        .unwrap();
        let edited = tmp.path().join("a");
        let missing = tmp.path().join("b");
        std::fs::write(&edited, b"old").unwrap();
        std::fs::write(&missing, b"old").unwrap();
        add(&repo, &["a".into(), "b".into()], &NoopProgress).unwrap();
        if available {
            push(&repo, &NoopProgress);
        }
        let lock = gat_io::LockStore::load_repository(&layout(tmp.path())).unwrap();
        let oid = lock.entries[0].oid;
        let cache = cache_root(&repo);
        cache.make_object_writable_for_test(&oid).unwrap();
        std::fs::remove_file(cache.object_path_for_test(&oid)).unwrap();
        std::fs::remove_file(&missing).unwrap();
        common::edit_preserving_stat(&edited, b"new");

        let progress = RecordingProgress::new();
        let result = gat_command::sync(
            &repo,
            SyncRequest {
                fetch: true,
                force: true,
                ..request()
            },
            &progress,
        );
        if available {
            assert!(result.unwrap().is_clean());
            assert_eq!(std::fs::read(&edited).unwrap(), b"old");
            assert_eq!(std::fs::read(missing).unwrap(), b"old");
        } else {
            assert!(matches!(result, Err(SyncError::FetchDuringSync { .. })));
            assert_eq!(std::fs::read(&edited).unwrap(), b"new");
        }
        assert_activity_progress(
            &progress,
            ProgressActivity::FetchingObjects,
            [1, if available { 2 } else { 1 }],
            2,
        );
    }
}

#[test]
fn rematerializing_hard_links_leaves_only_the_tracked_files() {
    let tmp = test_repo();
    let repo = ::test_support::repository(tmp.path());
    repo.write_config_fixture(&Config {
        cache: gat_core::config::CacheConfig {
            materialization_strategy: Some(MaterializationMode::Hardlink.into()),
            ..Default::default()
        },
        ..Default::default()
    })
    .unwrap();
    std::fs::create_dir(tmp.path().join("data")).unwrap();
    for name in ["a.bin", "b.bin"] {
        std::fs::write(tmp.path().join("data").join(name), b"hello").unwrap();
    }
    add(&repo, &[PathBuf::from("data")], &NoopProgress).unwrap();
    for _ in 0..2 {
        let outcome = gat_command::sync(
            &repo,
            SyncRequest {
                rematerialize: true,
                ..request()
            },
            &NoopProgress,
        )
        .unwrap();
        assert_eq!(outcome.outcome.rematerialized, 2);
        let mut names: Vec<_> = std::fs::read_dir(tmp.path().join("data"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        names.sort_unstable();
        assert_eq!(names, ["a.bin", "b.bin"]);
    }
}

#[test]
#[cfg(unix)]
fn a_directory_sync_cannot_prune_does_not_fail_the_removal() {
    use std::os::unix::fs::PermissionsExt;

    if !test_support_git::permission_denial_is_enforced() {
        return;
    }
    let tmp = test_repo();
    let repo = ::test_support::repository(tmp.path());
    let protected = tmp.path().join("protected");
    std::fs::create_dir_all(protected.join("emptied")).unwrap();
    let file = protected.join("emptied/a.bin");
    std::fs::write(&file, b"hello").unwrap();
    add(&repo, &[PathBuf::from("protected")], &NoopProgress).unwrap();
    repo.publish_lock_fixture(&Lock::default()).unwrap();

    std::fs::set_permissions(&protected, std::fs::Permissions::from_mode(0o555)).unwrap();
    let outcome = gat_command::sync(&repo, request(), &NoopProgress);
    std::fs::set_permissions(&protected, std::fs::Permissions::from_mode(0o755)).unwrap();

    assert_eq!(outcome.unwrap().outcome.removed, 1);
    assert!(!file.exists());
    assert!(protected.join("emptied").is_dir());
}

#[test]
fn failed_fetch_credits_every_unattempted_file_on_revalidation() {
    common::enter_remote_runtime!();
    for rematerialize in [false, true] {
        let tmp = test_repo();
        let repo = ::test_support::repository(tmp.path());
        let mut lock = Lock::default();
        for i in 0..10 {
            let path = gat_core::lexical_path::GatPath::parse_canonical(&format!("f{i}")).unwrap();
            lock.upsert(path, gat_core::oid::Oid::from_bytes([i; 32]));
        }
        repo.publish_lock_fixture(&lock).unwrap();
        let progress = RecordingProgress::new();
        let result = gat_command::sync(
            &repo,
            SyncRequest {
                fetch: true,
                rematerialize,
                ..request()
            },
            &progress,
        );
        let Err(SyncError::FetchDuringSync { outcome, .. }) = result else {
            panic!("expected an unconfigured remote");
        };
        assert_eq!(outcome.outcome.missing.len(), 10);
        assert_activity_progress(&progress, ProgressActivity::FetchingObjects, [0, 0], 10);
        assert_eq!(progress.max_active_tasks(), 1);
    }
}

#[test]
fn partial_fetch_counts_only_delivered_files_before_revalidation() {
    common::enter_remote_runtime!();
    for rematerialize in [false, true] {
        let tmp = test_repo();
        let repo = ::test_support::repository(tmp.path());
        let (_remote, old, _) = checkout_needing_one_uncached_object(tmp.path(), &repo);
        let missing = track_unpushed(&repo, tmp.path(), "unpushed.bin");
        let mut lock = gat_io::LockStore::load_repository(&layout(tmp.path())).unwrap();
        for (name, oid) in [("a.bin", old), ("b.bin", missing), ("z.bin", old)] {
            lock.upsert(
                gat_core::lexical_path::GatPath::parse_canonical(name).unwrap(),
                oid,
            );
        }
        repo.publish_lock_fixture(&lock).unwrap();
        let progress = RecordingProgress::new();
        let result = gat_command::sync(
            &repo,
            SyncRequest {
                fetch: true,
                rematerialize,
                ..request()
            },
            &progress,
        );
        let Err(SyncError::FetchDuringSync { outcome, .. }) = result else {
            panic!("expected a partial sync");
        };
        assert_eq!(outcome.fetched, 1);
        assert_eq!(outcome.outcome.missing.len(), 2);
        assert_activity_progress(&progress, ProgressActivity::FetchingObjects, [1, 4], 6);
        assert_eq!(progress.max_active_tasks(), 1);
    }
}

#[test]
fn sync_fetch_counts_files_once_across_transfers_and_retries() {
    common::enter_remote_runtime!();
    let tmp = test_repo();
    let repo = ::test_support::repository(tmp.path());
    let (_remote, old, _) = checkout_needing_one_uncached_object(tmp.path(), &repo);
    let mut lock = gat_io::LockStore::load_repository(&layout(tmp.path())).unwrap();
    lock.upsert(
        gat_core::lexical_path::GatPath::parse_canonical("copy.bin").unwrap(),
        old,
    );
    repo.publish_lock_fixture(&lock).unwrap();
    let progress = RecordingProgress::new();
    let outcome = gat_command::sync(&repo, request(), &progress).unwrap();
    assert_eq!(outcome.fetched, 1);
    assert_eq!(outcome.outcome.materialized, 1);
    assert_eq!(outcome.outcome.replaced, 1);
    assert_activity_progress(&progress, ProgressActivity::FetchingObjects, [1, 3], 3);
    assert_eq!(
        progress
            .tasks()
            .iter()
            .filter(|task| task.unit.is_some())
            .count(),
        1
    );
    assert_eq!(progress.max_active_tasks(), 1);
}

/// Another clone can fill the shared cache between the two sync passes.
/// The updater can then use that object without downloading anything itself.
#[test]
fn sync_counts_only_downloads_performed_by_this_invocation() {
    common::enter_remote_runtime!();
    let tmp = test_repo();
    let repo = ::test_support::repository(tmp.path());
    let (remote, _, _) = checkout_needing_one_uncached_object(tmp.path(), &repo);
    drop(remote);
    let root = cache_root(&repo);
    let fill = OnSync::new(move |activity| {
        if *activity == ProgressActivity::FetchingObjects {
            root.writer().ingest(&b"old"[..]).unwrap();
        }
    });
    let outcome = gat_command::sync(&repo, request(), &fill).unwrap();
    assert!(outcome.is_clean());
    assert_eq!(outcome.fetched, 0);
    assert_eq!(outcome.outcome.replaced, 1);
    assert_eq!(
        std::fs::read(tmp.path().join("tracked.bin")).unwrap(),
        b"old"
    );
}

#[test]
fn cancellation_after_fetch_reports_the_download_without_pending_replacements() {
    common::enter_remote_runtime!();
    let tmp = test_repo();
    let repo = ::test_support::repository(tmp.path());
    let (_remote, old, _) = checkout_needing_one_uncached_object(tmp.path(), &repo);
    let object = cache_root(&repo).object_path_for_test(&old);

    let effects = cancel_after(&repo, request(), ProgressActivity::FetchingObjects);
    assert_eq!(
        effects,
        SyncChanges {
            fetched: 1,
            ..Default::default()
        }
    );
    assert_eq!(std::fs::read(object).unwrap(), b"old");
    assert_eq!(
        std::fs::read(tmp.path().join("tracked.bin")).unwrap(),
        b"new"
    );
}

/// The follow-up pass is the last step, so nothing after it would notice.
#[test]
fn cancellation_during_the_follow_up_pass_reports_the_files_it_replaced() {
    common::enter_remote_runtime!();
    let tmp = test_repo();
    let repo = ::test_support::repository(tmp.path());
    let (_remote, _, _) = checkout_needing_one_uncached_object(tmp.path(), &repo);

    let effects = cancel_after_nth(
        &repo,
        request(),
        ProgressActivity::ReconcilingWorkingTree,
        2,
    );
    assert_eq!(
        effects,
        SyncChanges {
            fetched: 1,
            replaced: 1,
            ..Default::default()
        }
    );
    assert_eq!(
        std::fs::read(tmp.path().join("tracked.bin")).unwrap(),
        b"old"
    );
}

/// Objects that arrive before a fetch fails are written by the follow-up pass,
/// and the fetch error is returned afterwards.
#[test]
fn sync_fetch_writes_objects_fetched_before_a_failure() {
    common::enter_remote_runtime!();
    let tmp = test_repo();
    let repo = ::test_support::repository(tmp.path());
    let (_remote, old, _) = checkout_needing_one_uncached_object(tmp.path(), &repo);
    track_unpushed(&repo, tmp.path(), "unpushed.bin");
    let root = cache_root(&repo);

    let result = gat_command::sync(
        &repo,
        SyncRequest {
            fetch: true,
            ..request()
        },
        &NoopProgress,
    );

    let Err(SyncError::FetchDuringSync { outcome, .. }) = &result else {
        panic!("expected a partial sync, got {result:?}");
    };
    assert_eq!(outcome.outcome.replaced, 1);
    assert_eq!(outcome.fetched, 1);
    let effects = outcome.changes();
    assert_eq!(effects.fetched, 1);
    assert_eq!(effects.replaced, 1);
    assert_eq!(outcome.outcome.missing.len(), 1);
    assert!(root.object_path_for_test(&old).exists());
    assert_eq!(
        std::fs::read(tmp.path().join("tracked.bin")).unwrap(),
        b"old"
    );
    assert!(!tmp.path().join("unpushed.bin").exists());
}

/// A hook ignores remote failures but not local ones: a cache that cannot
/// store a fetched object fails the hook.
#[cfg(unix)]
#[test]
fn hook_auto_fetch_propagates_local_cache_failures() {
    use std::os::unix::fs::PermissionsExt;

    if !test_support_git::permission_denial_is_enforced() {
        return;
    }
    common::enter_remote_runtime!();
    let tmp = test_repo();
    let repo = ::test_support::repository(tmp.path());
    let (_remote, old, _) = checkout_needing_one_uncached_object(tmp.path(), &repo);
    let objects = cache_root(&repo)
        .object_path_for_test(&old)
        .parent()
        .unwrap()
        .to_path_buf();
    let set_mode = |mode| {
        std::fs::set_permissions(&objects, std::fs::Permissions::from_mode(mode)).unwrap();
    };
    set_mode(0o555);
    let result = gat_command::hook(&repo, &NoopProgress);
    set_mode(0o755);

    let Err(SyncError::FetchDuringSync { source: error, .. }) = result else {
        panic!("expected a local fetch failure, got {result:?}");
    };
    assert!(!error.is_remote_failure(), "{error:?}");
    assert_eq!(
        std::fs::read(tmp.path().join("tracked.bin")).unwrap(),
        b"new"
    );
}

/// Adds a cached object at `path` to `gat.lock`, then evicts it from the
/// cache without ever pushing it, so fetching it fails at the remote.
fn track_unpushed(repo: &Repo, dir: &Path, path: &str) -> gat_core::oid::Oid {
    let root = cache_root(repo);
    let unpushed = root.writer().ingest(&b"unpushed"[..]).unwrap().0.oid;
    root.make_object_writable_for_test(&unpushed).unwrap();
    std::fs::remove_file(root.object_path_for_test(&unpushed)).unwrap();
    let mut lock = gat_io::LockStore::load_repository(&layout(dir)).unwrap();
    lock.upsert(
        gat_core::lexical_path::GatPath::parse_canonical(path).unwrap(),
        unpushed,
    );
    repo.publish_lock_fixture(&lock).unwrap();
    unpushed
}

/// A hook fetching two objects at once, one the remote lacks and one the
/// cache cannot store, fails with the local failure whichever object has
/// the lower index; a remote failure never hides it.
#[cfg(unix)]
#[test]
fn hook_auto_fetch_propagates_a_local_failure_beside_a_remote_failure() {
    use std::os::unix::fs::PermissionsExt;

    if !test_support_git::permission_denial_is_enforced() {
        return;
    }
    common::enter_remote_runtime!();
    // Missing objects are fetched in path order: `a-` sorts before and `z-`
    // after `tracked.bin`, whose object the cache cannot store.
    for unpushed_path in ["a-unpushed.bin", "z-unpushed.bin"] {
        let tmp = test_repo();
        let repo = ::test_support::repository(tmp.path());
        let (_remote, old, _) = checkout_needing_one_uncached_object(tmp.path(), &repo);
        track_unpushed(&repo, tmp.path(), unpushed_path);
        let shard = cache_root(&repo)
            .object_path_for_test(&old)
            .parent()
            .unwrap()
            .to_path_buf();
        let set_mode = |mode| {
            std::fs::set_permissions(&shard, std::fs::Permissions::from_mode(mode)).unwrap();
        };
        set_mode(0o555);
        let result = gat_command::hook(&repo, &NoopProgress);
        set_mode(0o755);

        let Err(SyncError::FetchDuringSync { source: error, .. }) = result else {
            panic!("{unpushed_path}: expected a local fetch failure, got {result:?}");
        };
        assert!(
            matches!(
                *error,
                gat_command::FetchError::Download(gat_engine::ReceiveError::Cache(_))
            ),
            "{unpushed_path}: {error:?}"
        );
    }
}

/// The remote-only counterpart: an object the remote lacks does not fail
/// the hook, which still writes the object fetched beside it and reports
/// the one still missing.
#[test]
fn hook_auto_fetch_ignores_a_remote_failure_beside_a_successful_download() {
    common::enter_remote_runtime!();
    for unpushed_path in ["a-unpushed.bin", "z-unpushed.bin"] {
        let tmp = test_repo();
        let repo = ::test_support::repository(tmp.path());
        let (_remote, _, _) = checkout_needing_one_uncached_object(tmp.path(), &repo);
        let unpushed = track_unpushed(&repo, tmp.path(), unpushed_path);

        let hooked = gat_command::hook(&repo, &NoopProgress).unwrap();

        assert_eq!(hooked.fetched, 1, "{unpushed_path}");
        assert_eq!(
            hooked.outcome.missing,
            vec![(
                gat_core::lexical_path::GatPath::parse_canonical(unpushed_path).unwrap(),
                unpushed
            )]
        );
        assert_eq!(
            std::fs::read(tmp.path().join("tracked.bin")).unwrap(),
            b"old",
            "{unpushed_path}"
        );
    }
}

/// An object the remote lacks does not keep a hook from fetching the objects
/// after it. A required fetch stops. Downloads run one at a time in path order.
#[test]
fn hook_auto_fetch_continues_past_an_object_the_remote_lacks() {
    common::enter_remote_runtime!();
    for hook in [true, false] {
        let tmp = test_repo();
        let repo = ::test_support::repository(tmp.path());
        let (_remote, _, _) = checkout_needing_one_uncached_object(tmp.path(), &repo);
        let unpushed = track_unpushed(&repo, tmp.path(), "a-unpushed.bin");
        let mut config = repo.load_config().unwrap();
        config.network.request_concurrency = Some(1.try_into().unwrap());
        repo.write_config_fixture(&config).unwrap();

        let result = if hook {
            gat_command::hook(&repo, &NoopProgress)
        } else {
            let fetching = SyncRequest {
                fetch: true,
                ..request()
            };
            gat_command::sync(&repo, fetching, &NoopProgress)
        };

        let expected: &[u8] = if hook { b"old" } else { b"new" };
        assert_eq!(
            std::fs::read(tmp.path().join("tracked.bin")).unwrap(),
            expected
        );
        if hook {
            let hooked = result.unwrap();
            assert_eq!(hooked.fetched, 1);
            let path = gat_core::lexical_path::GatPath::parse_canonical("a-unpushed.bin").unwrap();
            assert_eq!(hooked.outcome.missing, [(path, unpushed)]);
        } else {
            assert!(matches!(result, Err(SyncError::FetchDuringSync { .. })));
        }
    }
}

const UNCHANGED_FILES: usize = 60;

/// [`checkout_needing_one_uncached_object`] among many unchanged files, one
/// of them locally edited (a conflict), plus a desired path that a directory
/// of unmanaged data occupies (an obstruction). Returns the remote, the
/// object `tracked.bin` needs, and how many paths are tracked.
fn large_checkout_needing_one_uncached_object(
    dir: &Path,
    repo: &Repo,
) -> (tempfile::TempDir, gat_core::oid::Oid, usize) {
    std::fs::create_dir(dir.join("files")).unwrap();
    let files: Vec<_> = (0..UNCHANGED_FILES)
        .map(|index| {
            let file = PathBuf::from(format!("files/{index:03}.bin"));
            std::fs::write(dir.join(&file), format!("unchanged {index}")).unwrap();
            file
        })
        .collect();
    add(repo, &files, &NoopProgress).unwrap();
    let (remote, old, _) = checkout_needing_one_uncached_object(dir, repo);
    std::fs::write(dir.join("files/000.bin"), b"edited").unwrap();
    let blocked = cache_root(repo)
        .writer()
        .ingest(&b"blocked"[..])
        .unwrap()
        .0
        .oid;
    let mut lock = gat_io::LockStore::load_repository(&layout(dir)).unwrap();
    lock.upsert(
        gat_core::lexical_path::GatPath::parse_canonical("blocked.bin").unwrap(),
        blocked,
    );
    repo.publish_lock_fixture(&lock).unwrap();
    std::fs::create_dir(dir.join("blocked.bin")).unwrap();
    std::fs::write(dir.join("blocked.bin/unmanaged"), b"data").unwrap();
    (remote, old, lock.entries.len())
}

fn assert_first_pass_unresolved_paths_survive(outcome: &gat_engine::SyncOutcome) {
    assert_eq!(
        outcome.conflicts,
        vec![gat_core::lexical_path::GatPath::parse_canonical("files/000.bin").unwrap()]
    );
    assert_eq!(
        outcome.obstructed,
        vec![(
            gat_core::lexical_path::GatPath::parse_canonical("blocked.bin").unwrap(),
            gat_engine::SyncObstruction::Directory
        )]
    );
}

/// A hook that fetches one object validates every tracked path once, then
/// only the path that waited for the object, and reports the first pass's
/// conflict and obstruction once each.
#[test]
fn hook_follow_up_inspects_only_the_path_whose_object_was_fetched() {
    common::enter_remote_runtime!();
    let tmp = test_repo();
    let repo = ::test_support::repository(tmp.path());
    let (_remote, _, tracked) = large_checkout_needing_one_uncached_object(tmp.path(), &repo);

    let before = gat_io::worktree_test_support::status_probes();
    let hooked = gat_command::hook(&repo, &NoopProgress).unwrap();
    let probes = gat_io::worktree_test_support::status_probes() - before;

    assert_eq!(
        probes,
        tracked + 1,
        "one pass over the selection, then one path"
    );
    assert_eq!(hooked.fetched, 1);
    assert_eq!(hooked.outcome.replaced, 1);
    assert_eq!(hooked.outcome.materialized, 0);
    assert!(hooked.outcome.missing.is_empty() && hooked.outcome.corrupted.is_empty());
    assert_first_pass_unresolved_paths_survive(&hooked.outcome);
    assert_eq!(
        std::fs::read(tmp.path().join("tracked.bin")).unwrap(),
        b"old"
    );
}

/// When the hook's fetch fails at the remote, the follow-up finds the object
/// still missing and the report is the first pass's.
#[test]
fn hook_follow_up_after_a_failed_fetch_reports_the_first_pass() {
    common::enter_remote_runtime!();
    let tmp = test_repo();
    let repo = ::test_support::repository(tmp.path());
    let (remote, old, tracked) = large_checkout_needing_one_uncached_object(tmp.path(), &repo);
    drop(remote);

    let before = gat_io::worktree_test_support::status_probes();
    let hooked = gat_command::hook(&repo, &NoopProgress).unwrap();
    let probes = gat_io::worktree_test_support::status_probes() - before;

    assert_eq!(probes, tracked + 1);
    assert_eq!(hooked.fetched, 0);
    assert_eq!(
        (
            hooked.outcome.materialized,
            hooked.outcome.replaced,
            hooked.outcome.removed
        ),
        (0, 0, 0)
    );
    assert_eq!(
        hooked.outcome.missing,
        vec![(
            gat_core::lexical_path::GatPath::parse_canonical("tracked.bin").unwrap(),
            old
        )]
    );
    assert_first_pass_unresolved_paths_survive(&hooked.outcome);
    assert_eq!(
        std::fs::read(tmp.path().join("tracked.bin")).unwrap(),
        b"new"
    );
}

#[test]
fn warm_rematerialization_advances_one_counter_during_preparation_and_checkout() {
    common::enter_remote_runtime!();
    let tmp = test_repo();
    let repo = ::test_support::repository(tmp.path());
    for (name, contents) in [("a.bin", "one"), ("b.bin", "two"), ("c.bin", "one")] {
        std::fs::write(tmp.path().join(name), contents).unwrap();
    }
    add(&repo, &["*.bin".into()], &NoopProgress).unwrap();

    for repair in [false, true] {
        let progress = RecordingProgress::new();
        let result = gat_command::sync(
            &repo,
            SyncRequest {
                rematerialize: true,
                fetch: !repair,
                repair,
                ..request()
            },
            &progress,
        )
        .unwrap();
        assert!(result.is_clean());
        assert_eq!(result.outcome.recovered, 0);
        assert_eq!(result.outcome.rematerialized, 3);
        assert_activity_progress(
            &progress,
            ProgressActivity::ValidatingWorkingTree,
            [0, 2],
            3,
        );
        assert_eq!(progress.max_active_tasks(), 1);
    }
}

#[test]
fn rematerialization_recovers_once_and_credits_work_before_transfers() {
    common::enter_remote_runtime!();
    for repair in [false, true] {
        let tmp = test_repo();
        let repo = ::test_support::repository(tmp.path());
        let names = ["a.bin", "b.bin", "z.bin"];
        for (name, bytes) in names.into_iter().zip(["one", "two", "one"]) {
            std::fs::write(tmp.path().join(name), bytes).unwrap();
        }
        add(&repo, &[PathBuf::from("*.bin")], &NoopProgress).unwrap();
        std::fs::remove_dir_all(cache_root(&repo).display_path()).unwrap();
        // Without a ledger, every sibling needs a digest. The applying
        // pass must recheck the stat without repeating those reads.
        std::fs::remove_dir_all(tmp.path().join(".gat/state")).unwrap();
        let _guards = names.map(|name| {
            let mut read = false;
            gat_io::cache_race_test_hooks::install(tmp.path().join(name), move |path| {
                assert!(!std::mem::replace(&mut read, true), "read twice: {path:?}");
            })
        });
        let progress = RecordingProgress::new();
        let result = gat_command::sync(
            &repo,
            SyncRequest {
                fetch: !repair,
                repair,
                rematerialize: true,
                ..request()
            },
            &progress,
        )
        .unwrap();
        assert!(result.is_clean());
        assert_eq!(result.outcome.recovered, 2);
        assert_eq!(result.outcome.rematerialized, 3);
        assert_eq!(result.fetched, 0);
        let task = progress.only(ProgressOperation::Synchronizing);
        let validation = task
            .activities
            .iter()
            .position(|activity| *activity == ProgressActivity::ValidatingWorkingTree)
            .unwrap();
        // The third file reuses a sibling's publication.
        assert_eq!(task.activity_positions[validation + 1], 3);
        assert_eq!(task.position, 3);
        assert_eq!(progress.max_active_tasks(), 1);
    }
}

#[test]
fn rematerialization_progress_keeps_recovered_files_aligned_past_retirements() {
    common::enter_remote_runtime!();
    let tmp = test_repo();
    let repo = ::test_support::repository(tmp.path());
    for index in 0..132 {
        let name = format!("asset-{index:03}");
        std::fs::write(tmp.path().join(&name), &name).unwrap();
    }
    add(&repo, &[PathBuf::from("asset-*")], &NoopProgress).unwrap();
    let mut lock = gat_io::LockStore::load_repository(&layout(tmp.path())).unwrap();
    let cache = cache_root(&repo);
    for index in [1, 64, 65, 131] {
        let oid = lock.entries[index].oid;
        cache.make_object_writable_for_test(&oid).unwrap();
        std::fs::remove_file(cache.object_path_for_test(&oid)).unwrap();
    }
    for index in [130, 63, 0] {
        lock.entries.remove(index);
    }
    repo.publish_lock_fixture(&lock).unwrap();

    let progress = RecordingProgress::new();
    let result = gat_command::sync(
        &repo,
        SyncRequest {
            rematerialize: true,
            fetch: true,
            ..request()
        },
        &progress,
    )
    .unwrap();
    assert!(result.is_clean());
    assert_eq!(result.outcome.recovered, 4);
    assert_eq!(result.outcome.removed, 3);
    assert_eq!(result.outcome.rematerialized, 129);
    let task = progress.only(ProgressOperation::Synchronizing);
    let apply = task
        .activities
        .iter()
        .position(|activity| *activity == ProgressActivity::ReconcilingWorkingTree)
        .unwrap();
    // Four recoveries finish immediately. Split the 125 warm hits over
    // validation and checkout. Retirements count only when applied.
    assert_eq!(task.activity_positions[apply], 4 + 125_u64.div_ceil(2));
    assert_eq!(task.position, 132);
}

#[test]
fn cancelling_after_local_preparation_reports_cache_changes_without_rewriting_files() {
    common::enter_remote_runtime!();
    let tmp = test_repo();
    let repo = ::test_support::repository(tmp.path());
    let path = tmp.path().join("a.bin");
    std::fs::write(&path, "payload").unwrap();
    add(&repo, &[PathBuf::from("a.bin")], &NoopProgress).unwrap();
    let oid = common::only_tracked_oid(tmp.path());
    let cache = cache_root(&repo);
    std::fs::remove_dir_all(cache.display_path()).unwrap();
    let effects = cancel_after(
        &repo,
        SyncRequest {
            fetch: true,
            rematerialize: true,
            ..request()
        },
        ProgressActivity::ValidatingWorkingTree,
    );
    assert_eq!(
        effects,
        SyncChanges {
            recovered: 1,
            ..SyncChanges::default()
        }
    );
    assert!(cache.presence().contains(&oid));
    assert_eq!(std::fs::read(path).unwrap(), b"payload");
}

#[test]
fn sync_fetch_with_rematerialize_rewrites_each_file_once() {
    common::enter_remote_runtime!();
    let tmp = test_repo();
    let repo = ::test_support::repository(tmp.path());
    let (_remote, old, _) = checkout_needing_one_uncached_object(tmp.path(), &repo);
    // `clean.bin` is up to date but must be cached to be rematerialized.
    std::fs::write(tmp.path().join("clean.bin"), b"clean").unwrap();
    add(&repo, &[PathBuf::from("clean.bin")], &NoopProgress).unwrap();

    let rematerialize_before = gat_engine::test_support::do_rematerialize_calls();
    let progress = RecordingProgress::default();
    let outcome = gat_command::sync(
        &repo,
        SyncRequest {
            fetch: true,
            rematerialize: true,
            ..request()
        },
        &progress,
    )
    .unwrap();

    assert!(outcome.is_clean());
    assert_activity_progress(&progress, ProgressActivity::FetchingObjects, [1, 2], 2);
    assert_eq!(outcome.fetched, 1);
    assert_eq!(outcome.outcome.replaced, 1);
    assert_eq!(outcome.outcome.rematerialized, 1);
    assert_eq!(
        gat_engine::test_support::do_rematerialize_calls() - rematerialize_before,
        1
    );
    assert!(cache_root(&repo).object_path_for_test(&old).exists());
    assert_eq!(
        std::fs::read(tmp.path().join("tracked.bin")).unwrap(),
        b"old"
    );
}

#[test]
fn rematerialize_counts_interleaved_fetch_repair_and_cached_paths_once() {
    common::enter_remote_runtime!();
    let tmp = test_repo();
    let repo = ::test_support::repository(tmp.path());
    let (_remote, missing, damaged) = checkout_needing_one_uncached_object(tmp.path(), &repo);
    let root = cache_root(&repo);
    let writer = root.writer();
    let cached = writer.ingest(&b"cached"[..]).unwrap().0.oid;
    writer.ingest(&b"clean"[..]).unwrap();
    root.make_object_writable_for_test(&damaged).unwrap();
    std::fs::write(root.object_path_for_test(&damaged), b"corrupt").unwrap();
    let mut lock = gat_io::LockStore::load_repository(&layout(tmp.path())).unwrap();
    for (name, oid) in [
        ("a.bin", missing),
        ("middle.bin", cached),
        ("z.bin", damaged),
    ] {
        lock.upsert(
            gat_core::lexical_path::GatPath::parse_canonical(name).unwrap(),
            oid,
        );
    }
    repo.publish_lock_fixture(&lock).unwrap();

    let progress = RecordingProgress::new();
    let outcome = gat_command::sync(
        &repo,
        SyncRequest {
            fetch: true,
            repair: true,
            rematerialize: true,
            ..request()
        },
        &progress,
    )
    .unwrap();
    assert!(outcome.is_clean());
    assert_eq!(outcome.fetched, 1, "one distinct download");
    assert_eq!(outcome.repaired, 2, "two files share the repaired object");
    assert_activity_progress(&progress, ProgressActivity::FetchingObjects, [1, 3], 5);
    assert_activity_progress(&progress, ProgressActivity::RepairingObjects, [3, 5], 5);
    assert_eq!(progress.max_active_tasks(), 1);
}

/// One edited file with a corrupted cache object and a second file ready to publish.
fn checkout_needing_repair(dir: &Path, repo: &Repo) -> tempfile::TempDir {
    repo.write_config_fixture(&Config {
        cache: gat_core::config::CacheConfig {
            materialization_strategy: Some(MaterializationMode::Copy.into()),
            ..Default::default()
        },
        ..Default::default()
    })
    .unwrap();
    let remote_dir = tempfile::tempdir().unwrap();
    remote_add_with_default(
        repo,
        "origin",
        test_support_git::file_remote_url(remote_dir.path()),
    )
    .unwrap();
    std::fs::write(dir.join("a.bin"), b"original").unwrap();
    add(repo, &[PathBuf::from("a.bin")], &NoopProgress).unwrap();
    commit_all(dir, "track a.bin");
    push(repo, &NoopProgress);
    let mut lock = gat_io::LockStore::load_repository(&layout(dir)).unwrap();
    let oid = lock.entries[0].oid;
    let root = cache_root(repo);
    root.make_object_writable_for_test(&oid).unwrap();
    std::fs::write(root.object_path_for_test(&oid), b"corrupted").unwrap();
    std::fs::write(dir.join("a.bin"), b"edited").unwrap();
    let added = root.writer().ingest(&b"added"[..]).unwrap().0.oid;
    lock.upsert(
        gat_core::lexical_path::GatPath::parse_canonical("b.bin").unwrap(),
        added,
    );
    repo.publish_lock_fixture(&lock).unwrap();
    remote_dir
}

#[test]
fn cancellation_after_repair_excludes_planned_rematerialization() {
    common::enter_remote_runtime!();
    let tmp = test_repo();
    let repo = ::test_support::repository(tmp.path());
    let _remote = checkout_needing_repair(tmp.path(), &repo);
    let mut config = repo.load_config_scoped(ConfigScope::Project).unwrap();
    config.lock.shard_levels = Some(LockShardLevels::new(2).unwrap());
    repo.write_scoped_config_fixture(&config, ConfigScope::Project)
        .unwrap();

    let effects = cancel_after(
        &repo,
        SyncRequest {
            force: true,
            repair: true,
            rematerialize: true,
            ..request()
        },
        ProgressActivity::RepairingObjects,
    );
    assert_eq!(
        effects,
        SyncChanges {
            repaired: 1,
            reshaped: config.lock.shard_levels,
            ..Default::default()
        }
    );
    assert_eq!(std::fs::read(tmp.path().join("a.bin")).unwrap(), b"edited");
    assert!(!tmp.path().join("b.bin").exists());
}

#[test]
fn stale_repair_follow_up_preserves_first_pass_and_repair_effects() {
    common::enter_remote_runtime!();
    let tmp = test_repo();
    let repo = ::test_support::repository(tmp.path());
    let _remote = checkout_needing_repair(tmp.path(), &repo);
    let root = tmp.path().to_owned();
    let change = OnSync::new(move |activity| {
        if *activity == ProgressActivity::RepairingObjects {
            ::test_support::repository(&root)
                .publish_lock_fixture(&Lock::default())
                .unwrap();
        }
    });
    let error = gat_command::sync(
        &repo,
        SyncRequest {
            force: true,
            repair: true,
            ..request()
        },
        &change,
    )
    .unwrap_err();
    let SyncError::Partial { source, effects } = error else {
        panic!("expected a completed first pass and repair, got {error:?}");
    };
    assert!(matches!(*source, SyncError::Reconciliation(ref error)
        if error.kind() == &gat_engine::SyncErrorKind::MutationAuthority(
            gat_engine::SyncMutationAuthorityFailureKind::Conflict)));
    assert_eq!(
        effects,
        SyncChanges {
            repaired: 1,
            materialized: 1,
            gitignore_rules: Some(2),
            ..Default::default()
        }
    );
    assert_eq!(std::fs::read(tmp.path().join("b.bin")).unwrap(), b"added");
    assert_eq!(std::fs::read(tmp.path().join("a.bin")).unwrap(), b"edited");
}

/// The report of a sync with a repair follow-up adds the work of both passes.
#[test]
fn repair_follow_up_reports_work_from_both_passes() {
    common::enter_remote_runtime!();
    let tmp = test_repo();
    let dir = tmp.path();
    let repo = ::test_support::repository(dir);
    let _remote = checkout_needing_repair(dir, &repo);

    let progress = RecordingProgress::new();
    let outcome = gat_command::sync(
        &repo,
        SyncRequest {
            force: true,
            repair: true,
            ..request()
        },
        &progress,
    )
    .unwrap();

    assert_activity_progress(&progress, ProgressActivity::RepairingObjects, [1, 2], 2);
    assert!(outcome.is_clean());
    assert_eq!(outcome.repaired, 1);
    assert_eq!(
        outcome.outcome.materialized, 1,
        "b.bin, from the first pass"
    );
    assert_eq!(
        outcome.outcome.replaced, 1,
        "a.bin, from the follow-up pass"
    );
    assert_eq!(std::fs::read(dir.join("a.bin")).unwrap(), b"original");
    assert_eq!(std::fs::read(dir.join("b.bin")).unwrap(), b"added");
}

#[test]
fn matching_files_awaiting_cache_repair_and_offline_misses_count_once() {
    common::enter_remote_runtime!();
    let tmp = test_repo();
    let dir = tmp.path();
    let repo = ::test_support::repository(dir);
    let _remote = checkout_needing_repair(dir, &repo);
    // The working file matches the lock. Without a trusted prior row,
    // adoption still checks the cache and finds the damaged object.
    std::fs::write(dir.join("a.bin"), b"original").unwrap();
    std::fs::remove_dir_all(dir.join(".gat/state")).unwrap();
    let mut lock = gat_io::LockStore::load_repository(&layout(dir)).unwrap();
    lock.upsert(
        gat_core::lexical_path::GatPath::parse_canonical("offline.bin").unwrap(),
        gat_core::oid::Oid::from_bytes([7; 32]),
    );
    repo.publish_lock_fixture(&lock).unwrap();

    for (dry_run, repair, rematerialize) in [
        (true, false, false),
        (false, false, false),
        (false, true, false),
        (false, true, true),
    ] {
        let progress = RecordingProgress::new();
        let outcome = gat_command::sync(
            &repo,
            SyncRequest {
                dry_run,
                repair,
                rematerialize,
                ..request()
            },
            &progress,
        )
        .unwrap();
        assert_eq!(outcome.outcome.missing.len(), 1);
        assert_eq!(outcome.outcome.corrupted.len(), usize::from(!repair));
        let task = progress.only(ProgressOperation::Synchronizing);
        assert_eq!(task.position, 3);
        if !dry_run {
            let validation = task
                .activities
                .iter()
                .position(|activity| *activity == ProgressActivity::ReconcilingWorkingTree)
                .unwrap();
            assert_eq!(
                task.activity_positions[validation + 1],
                if repair && !rematerialize { 2 } else { 3 },
                "offline paths finish during validation"
            );
        }
        if rematerialize {
            assert_eq!(outcome.outcome.rematerialized, 2);
        } else if repair {
            assert_activity_progress(&progress, ProgressActivity::RepairingObjects, [2, 3], 3);
            assert_eq!(outcome.repaired, 1);
            assert_eq!(outcome.outcome.replaced, 0);
        }
    }
}

/// A hook that needs no object opens no remote, even with auto-fetch on.
#[test]
fn hook_auto_fetch_opens_no_remote_when_nothing_is_missing() {
    common::enter_remote_runtime!();
    let tmp = test_repo();
    let repo = ::test_support::repository(tmp.path());
    let (_remote, _, _) = checkout_needing_one_uncached_object(tmp.path(), &repo);
    std::fs::write(tmp.path().join("tracked.bin"), b"old").unwrap();
    add(&repo, &[PathBuf::from("tracked.bin")], &NoopProgress).unwrap();
    assert!(
        gat_command::sync(&repo, request(), &NoopProgress)
            .unwrap()
            .is_clean()
    );

    let remote_opens_before = gat_engine::test_support::remote_opens();
    let hooked = gat_command::hook(&repo, &NoopProgress).unwrap();

    assert!(hooked.is_clean());
    assert_eq!(hooked.fetched, 0);
    assert_eq!(
        gat_engine::test_support::remote_opens() - remote_opens_before,
        0
    );
}

/// Checking out a branch that replaces file `a` with `a/b`, and back again,
/// converges in one sync each way, whether or not sync trusts its state.
#[test]
fn branch_switch_between_a_file_and_a_directory_converges_in_one_sync() {
    for trust_state in [false, true] {
        let tmp = test_repo();
        let dir = tmp.path();
        let repo = ::test_support::repository(dir);
        std::fs::write(dir.join("a"), b"file").unwrap();
        add(&repo, &[PathBuf::from("a")], &NoopProgress).unwrap();
        commit_all(dir, "track file a");
        run_git(dir, &["checkout", "-q", "-b", "nested"]);
        let nested = cache_root(&repo).writer().ingest(&b"nested"[..]).unwrap().0;
        let mut lock = Lock::default();
        lock.upsert(
            gat_core::lexical_path::GatPath::parse_canonical("a/b").unwrap(),
            nested.oid,
        );
        repo.publish_lock_fixture(&lock).unwrap();
        commit_all(dir, "replace file a with a/b");
        let sync = || {
            gat_command::sync(
                &repo,
                SyncRequest {
                    trust_state,
                    ..request()
                },
                &NoopProgress,
            )
            .unwrap()
        };

        let to_directory = sync();
        assert!(to_directory.is_clean(), "trust_state={trust_state}");
        assert_eq!(std::fs::read(dir.join("a/b")).unwrap(), b"nested");

        run_git(dir, &["checkout", "-q", "-"]);
        let to_file = sync();
        assert!(to_file.is_clean(), "trust_state={trust_state}");
        assert_eq!(std::fs::read(dir.join("a")).unwrap(), b"file");
    }
}

/// Unmanaged data left where a branch switch needs a file obstructs that path
/// in sync, preview, and hook reports alike; force never removes the data.
#[test]
fn unmanaged_data_obstructs_a_branch_switch_back_to_a_file() {
    let tmp = test_repo();
    let dir = tmp.path();
    let repo = ::test_support::repository(dir);
    std::fs::write(dir.join("a"), b"file").unwrap();
    add(&repo, &[PathBuf::from("a")], &NoopProgress).unwrap();
    commit_all(dir, "track file a");
    run_git(dir, &["checkout", "-q", "-b", "nested"]);
    let nested = cache_root(&repo).writer().ingest(&b"nested"[..]).unwrap().0;
    let mut lock = Lock::default();
    lock.upsert(
        gat_core::lexical_path::GatPath::parse_canonical("a/b").unwrap(),
        nested.oid,
    );
    repo.publish_lock_fixture(&lock).unwrap();
    commit_all(dir, "replace file a with a/b");
    assert!(
        gat_command::sync(&repo, request(), &NoopProgress)
            .unwrap()
            .is_clean()
    );
    std::fs::write(dir.join("a/user.txt"), b"user data").unwrap();

    run_git(dir, &["checkout", "-q", "-"]);
    let expected = vec![(
        gat_core::lexical_path::GatPath::parse_canonical("a").unwrap(),
        gat_engine::SyncObstruction::Directory,
    )];
    let preview = gat_command::sync(
        &repo,
        SyncRequest {
            dry_run: true,
            ..request()
        },
        &NoopProgress,
    )
    .unwrap();
    assert_eq!(preview.outcome.obstructed, expected);
    let forced = gat_command::sync(
        &repo,
        SyncRequest {
            force: true,
            ..request()
        },
        &NoopProgress,
    )
    .unwrap();
    let hooked = gat_command::hook(&repo, &NoopProgress).unwrap();
    for report in [&preview, &forced, &hooked] {
        assert!(!report.is_clean());
        assert!(report.outcome.conflicts.is_empty());
        assert_eq!(report.outcome.obstructed, expected);
    }
    assert_eq!(forced.outcome.removed, 1);
    assert!(!dir.join("a/b").exists());
    assert_eq!(std::fs::read(dir.join("a/user.txt")).unwrap(), b"user data");
}
