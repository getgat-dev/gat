//! Root cross-layer characterization for the command-owned sync use case.

mod common;

use ::test_support::add;
use common::RecordingProgress;
use gat_command::{SyncError, SyncRequest};
use gat_core::config::{Config, ConfigScope};
use gat_core::lock::{Lock, LockShardLevels};
use gat_core::progress::{NoopProgress, ProgressReporter};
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
        selection: Some(Selection::root()),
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
    let selection = Selection::root();
    gat_command::push(
        repo,
        gat_command::PushRequest {
            selection: Some(&selection),
            remote: None,
            source: gat_command::PushSource::Current,
        },
        progress,
    )
    .unwrap();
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
    repo.save_lock(&lock).unwrap();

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
            materialization_strategy: Some("copy".parse().unwrap()),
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
        gat_io::remote_file_url_for_test(remote_dir.path()),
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
    config.cache.materialization_strategy = Some("symlink".parse().unwrap());
    repo.write_scoped_config_fixture(&config, ConfigScope::Project)
        .unwrap();

    let config_loads_before = gat_engine::test_support::config_loads();
    let remote_opens_before = gat_engine::test_support::remote_opens();
    let rematerialize_before = gat_engine::test_support::do_rematerialize_calls();
    let outcome = gat_command::sync(
        &repo,
        SyncRequest {
            rematerialize: true,
            repair: true,
            ..request()
        },
        &NoopProgress,
    )
    .unwrap();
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
    let materialization_strategy_resolutions_before =
        gat_engine::test_support::materialization_strategy_resolutions();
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
    assert_eq!(
        gat_engine::test_support::materialization_strategy_resolutions()
            - materialization_strategy_resolutions_before,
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
            materialization_strategy: Some("copy".parse().unwrap()),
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
        gat_io::remote_file_url_for_test(remote_dir.path()),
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
    gat_command::hook(&repo, gat_command::HookRequest, &NoopProgress).unwrap();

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
            materialization_strategy: Some("copy".parse().unwrap()),
            ..Default::default()
        },
        ..Default::default()
    })
    .unwrap();
    std::fs::write(tmp.path().join("a.bin"), b"hello").unwrap();
    add(&repo, &[PathBuf::from("a.bin")], &NoopProgress).unwrap();
    commit_all(tmp.path(), "add file");
    gat_command::hook(&repo, gat_command::HookRequest, &NoopProgress).unwrap();

    let mut config = repo.load_config_scoped(ConfigScope::Project).unwrap();
    config.cache.materialization_strategy = Some("symlink".parse().unwrap());
    repo.write_scoped_config_fixture(&config, ConfigScope::Project)
        .unwrap();
    let outcome = gat_command::hook(&repo, gat_command::HookRequest, &NoopProgress).unwrap();

    assert_eq!(outcome.outcome.rematerialized, 0);
    assert!(
        !std::fs::symlink_metadata(tmp.path().join("a.bin"))
            .unwrap()
            .file_type()
            .is_symlink()
    );
}

#[test]
fn reshape_and_reconciliation_share_one_progress_task() {
    let tmp = test_repo();
    let repo = ::test_support::repository(tmp.path());
    std::fs::write(tmp.path().join("a.bin"), b"payload").unwrap();
    add(&repo, &[PathBuf::from("a.bin")], &NoopProgress).unwrap();
    let mut config = repo.load_config_scoped(ConfigScope::Project).unwrap();
    config.lock.shard_levels = Some(LockShardLevels::new(2).unwrap());
    repo.write_scoped_config_fixture(&config, ConfigScope::Project)
        .unwrap();

    let progress = RecordingProgress::new();
    let outcome = gat_command::sync(&repo, request(), &progress).unwrap();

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
fn sync_and_hook_return_reports_with_the_same_unresolved_paths() {
    let tmp = test_repo();
    let repo = ::test_support::repository(tmp.path());
    repo.write_config_fixture(&Config {
        cache: gat_core::config::CacheConfig {
            materialization_strategy: Some("copy".parse().unwrap()),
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
    let hooked = gat_command::hook(&repo, gat_command::HookRequest, &NoopProgress).unwrap();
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
        repo.save_lock(&lock).unwrap();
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
    repo.save_lock(&lock).unwrap();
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
    let hooked = gat_command::hook(&repo, gat_command::HookRequest, &NoopProgress).unwrap();
    for report in [&preview, &forced, &hooked] {
        assert!(!report.is_clean());
        assert!(report.outcome.conflicts.is_empty());
        assert_eq!(report.outcome.obstructed, expected);
    }
    assert_eq!(forced.outcome.removed, 1);
    assert!(!dir.join("a/b").exists());
    assert_eq!(std::fs::read(dir.join("a/user.txt")).unwrap(), b"user data");
}
