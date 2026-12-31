use gat_core::progress::NoopProgress;
use gat_core::progress::ProgressSpec;
mod common;

#[path = "transfer/network.rs"]
mod network;

use common::RecordingProgress;
use gat_core::config::{MaterializationMode, MountConfig, RouteConfig};
use gat_core::history::{HistoryRoot, HistorySelection, HistoryTraversal};
use gat_core::lexical_path::GatSubpath;
use gat_core::name::RemoteName;
use gat_core::progress::{ProgressActivity, ProgressOperation, ProgressReporter};
use gat_core::selection::Selection;
use gat_engine::{DesiredOperation, ExecutionLimits, Repository as Repo};
use gat_io as storage;
use gat_io::{hash_file_call_count, with_exclusive_hash_file_call_count};
use std::path::{Path, PathBuf};

use ::test_support::add;
use test_support::{git_repo_with_initial_commit as test_repo, remote_add_with_default, route_add};
use test_support_git::{commit_all, stage_all};

/// Enough distinct objects to exceed several tiny in-flight limits.
const REPAIR_FILLERS: usize = 64;

fn layout(root: &Path) -> gat_io::RepositoryLayout {
    gat_io::RepositoryLayout::at(root.to_path_buf())
}

fn scoped_selection(path: &Path) -> Selection {
    Selection::from_scope_patterns(GatSubpath::normalize(path).unwrap(), Vec::new(), Vec::new())
}

fn cache_path(repo: &Repo) -> PathBuf {
    cache_root(repo).display_path().to_path_buf()
}

fn cache_root(repo: &Repo) -> gat_io::CacheRoot {
    gat_engine::test_support::cache_root(repo)
}

fn push(
    repo: &Repo,
    selection: Option<&Selection>,
    remote: Option<&RemoteName>,
    progress: &dyn ProgressReporter,
) -> Result<gat_command::PushOutcome, gat_command::PushError> {
    gat_command::push(
        repo,
        gat_command::TransferRequest {
            selection: selection.cloned().map(Into::into).unwrap_or_default(),
            remote: remote.cloned(),
            history: None,
        },
        progress,
    )
}

fn push_with_history(
    repo: &Repo,
    selection: &Selection,
    remote: Option<&RemoteName>,
    history: &HistorySelection,
    progress: &dyn ProgressReporter,
) -> Result<gat_command::PushOutcome, gat_command::PushError> {
    gat_command::push(
        repo,
        gat_command::TransferRequest {
            selection: selection.clone().into(),
            remote: remote.cloned(),
            history: Some(history.clone()),
        },
        progress,
    )
}

fn push_selected(
    desired: DesiredOperation<'_>,
    remote: Option<&RemoteName>,
    progress: &dyn ProgressReporter,
) -> Result<gat_command::PushOutcome, gat_command::PushError> {
    gat_command::test_support::push_with_desired_operation(
        desired,
        gat_command::TransferRequest {
            selection: Selection::root().into(),
            remote: remote.cloned(),
            history: None,
        },
        progress,
    )
}

fn repair_corrupted(
    operation: &mut gat_engine::Operation<'_>,
    remote: Option<&RemoteName>,
    corrupted: &[(gat_core::lexical_path::GatPath, gat_core::oid::Oid)],
    progress: &gat_core::progress::ProgressHandle,
) -> gat_command::test_support::RepairOutcome {
    gat_command::test_support::repair_with_operation(
        operation,
        gat_command::test_support::RepairRequest { corrupted, remote },
        progress,
    )
    .unwrap()
}

fn fetch_current(
    repo: &Repo,
    selection: &Selection,
    remote: Option<&RemoteName>,
    progress: &dyn ProgressReporter,
) -> Result<gat_command::FetchOutcome, gat_command::FetchError> {
    gat_command::fetch(
        repo,
        gat_command::TransferRequest {
            selection: selection.clone().into(),
            remote: remote.cloned(),
            history: None,
        },
        progress,
    )
}

fn fetch_history(
    repo: &Repo,
    selection: &Selection,
    remote: Option<&RemoteName>,
    history: &HistorySelection,
    progress: &dyn ProgressReporter,
) -> Result<gat_command::FetchOutcome, gat_command::FetchError> {
    gat_command::fetch(
        repo,
        gat_command::TransferRequest {
            selection: selection.clone().into(),
            remote: remote.cloned(),
            history: Some(history.clone()),
        },
        progress,
    )
}

fn fetch_selected(
    desired: &mut DesiredOperation<'_>,
    selection: &Selection,
    remote: Option<&RemoteName>,
    progress: &dyn ProgressReporter,
) -> Result<gat_command::FetchOutcome, gat_command::FetchError> {
    gat_command::test_support::fetch_with_desired_operation(
        desired,
        gat_command::TransferRequest {
            selection: selection.clone().into(),
            remote: remote.cloned(),
            history: None,
        },
        progress,
    )
}

fn pull_current(
    repo: &Repo,
    selection: Selection,
    remote: Option<RemoteName>,
    progress: &dyn ProgressReporter,
) -> Result<gat_command::SyncOutcome, gat_command::SyncError> {
    gat_command::pull(
        repo,
        gat_command::TransferRequest {
            selection: selection.into(),
            remote,
            history: None,
        },
        progress,
    )
}

fn pull_selected(
    desired: DesiredOperation<'_>,
    selection: Selection,
    remote: Option<RemoteName>,
    history: Option<HistorySelection>,
    progress: &dyn ProgressReporter,
) -> Result<gat_command::SyncOutcome, gat_command::SyncError> {
    gat_command::test_support::pull_with_desired_operation(
        desired,
        gat_command::TransferRequest {
            selection: selection.into(),
            remote,
            history,
        },
        progress,
    )
}

fn gp(path: &str) -> gat_core::lexical_path::GatPath {
    gat_core::lexical_path::GatPath::parse_canonical(path).unwrap()
}

fn mount_config(target: &str) -> MountConfig {
    MountConfig {
        url: "https://example.com/source.git".to_string().into(),
        target: gp(target),
        path: gat_core::lexical_path::GatSubpath::Root,
        rev: None,
        rev_lock: Some("deadbeef".repeat(5).parse().unwrap()),
        include: Vec::new(),
        exclude: Vec::new(),
    }
}

#[test]
fn history_aware_push_reports_resolution_before_pushing() {
    common::enter_remote_runtime!();
    let tmp = test_repo();
    let repo = ::test_support::repository(tmp.path());
    std::fs::write(tmp.path().join("a.bin"), b"payload").unwrap();
    add(&repo, &[PathBuf::from("a.bin")], &NoopProgress).unwrap();
    commit_all(tmp.path(), "add a.bin");
    let remote_dir = tempfile::tempdir().unwrap();
    remote_add_with_default(
        &repo,
        "origin",
        test_support_git::file_remote_url(remote_dir.path()),
    )
    .unwrap();
    let progress = RecordingProgress::new();
    let selection = gat_core::history::HistorySelection::new(
        vec![HistoryRoot::Revision("HEAD".to_string().into())],
        HistoryTraversal::Ancestors { per_root: None },
    );

    push_with_history(&repo, &Selection::root(), None, &selection, &progress).unwrap();

    // Remote checking and uploading are both represented as activity on
    // the *same* logical `Pushing` task, never as separate task
    // lifecycles: exactly one such task must exist for this push, and
    // selection resolution must be reported as the task's *first*
    // activity, before any per-object upload activity.
    assert_eq!(progress.count_of(ProgressOperation::Pushing), 1);
    let task = progress.only(ProgressOperation::Pushing);
    assert_eq!(
        task.activities.first(),
        Some(&ProgressActivity::ResolvingSelection)
    );
    assert!(task.activities.contains(&ProgressActivity::Working));
    assert_eq!(task.position, 1);
    assert_eq!(progress.max_active_tasks(), 1);
}

#[test]
fn fetch_progress_reports_completed_objects() {
    common::enter_remote_runtime!();
    let tmp = test_repo();
    let repo = ::test_support::repository(tmp.path());
    std::fs::write(tmp.path().join("a.bin"), b"payload").unwrap();
    add(&repo, &[PathBuf::from("a.bin")], &NoopProgress).unwrap();
    commit_all(tmp.path(), "add a.bin");
    let remote_dir = tempfile::tempdir().unwrap();
    remote_add_with_default(
        &repo,
        "origin",
        test_support_git::file_remote_url(remote_dir.path()),
    )
    .unwrap();
    push(&repo, None, None, &NoopProgress).unwrap();
    std::fs::remove_dir_all(cache_path(&repo)).unwrap();
    let progress = RecordingProgress::new();

    fetch_current(&repo, &Selection::root(), None, &progress).unwrap();

    // The one logical `Fetching` task must have advanced its item
    // position and a stable operation activity.
    let fetch_task = progress.only(ProgressOperation::Fetching);
    assert!(fetch_task.position > 0);
    assert!(fetch_task.activities.contains(&ProgressActivity::Working));
}

#[test]
fn push_then_fetch_roundtrips_through_file_remote() {
    common::enter_remote_runtime!();
    let tmp = test_repo();
    let repo = ::test_support::repository(tmp.path());
    std::fs::write(tmp.path().join("big.bin"), b"payload").unwrap();
    add(&repo, &[PathBuf::from("big.bin")], &NoopProgress).unwrap();
    let oid = gat_io::LockStore::load_repository(&layout(tmp.path()))
        .unwrap()
        .entries[0]
        .oid;
    commit_all(tmp.path(), "add big.bin");

    let remote_dir = tempfile::tempdir().unwrap();
    let url = test_support_git::file_remote_url(remote_dir.path());
    remote_add_with_default(&repo, "origin", url).unwrap();
    push(&repo, None, None, &NoopProgress).unwrap();

    std::fs::remove_dir_all(cache_path(&repo)).unwrap();
    fetch_current(&repo, &Selection::root(), None, &NoopProgress).unwrap();
    assert!(cache_root(&repo).presence().contains(&oid));
}

/// Both `dir_sync` modes publish through the full push stack on a healthy file
/// remote; any other value, including `best-effort`, is rejected before
/// anything is written.
/// Behaviour under a failing directory sync is covered beside the file writer.
#[test]
fn push_accepts_each_dir_sync_mode_and_rejects_unknown_modes() {
    common::enter_remote_runtime!();
    for (mode, accepted) in [
        ("required", true),
        ("disabled", true),
        ("best-effort", false),
        ("warn", false),
    ] {
        let tmp = test_repo();
        let repo = ::test_support::repository(tmp.path());
        std::fs::write(tmp.path().join("big.bin"), b"payload").unwrap();
        add(&repo, &[PathBuf::from("big.bin")], &NoopProgress).unwrap();
        let oid = gat_io::LockStore::load_repository(&layout(tmp.path()))
            .unwrap()
            .entries[0]
            .oid;
        let remote_dir = tempfile::tempdir().unwrap();
        let url = format!(
            "{}?dir_sync={mode}",
            test_support_git::file_remote_url(remote_dir.path())
        );
        let pushed = remote_add_with_default(&repo, "origin", url)
            .map_err(drop)
            .and_then(|_| push(&repo, None, None, &NoopProgress).map_err(drop));
        let object = remote_dir.path().join(gat_io::object_key_oid(&oid));
        if accepted {
            assert_eq!(pushed.unwrap().total, 1, "{mode}");
            assert_eq!(std::fs::read(object).unwrap(), b"payload", "{mode}");
        } else {
            assert!(pushed.is_err(), "{mode}");
            assert!(!object.exists(), "{mode}");
        }
    }
}

/// `fetch` must still succeed and download objects correctly even
/// when the shared proof DB opens fine but then fails mid-operation
/// persisting a download's proof: `cache.sqlite3` is a disposable
/// accelerator, so a raw `SQLite` failure there must only cost a
/// later re-verification hash, never fail an otherwise-successful
/// fetch.
#[test]
fn fetch_succeeds_when_the_proof_db_fails_after_opening_successfully() {
    common::enter_remote_runtime!();
    let tmp = test_repo();
    let repo = ::test_support::repository(tmp.path());
    std::fs::write(tmp.path().join("big.bin"), b"payload").unwrap();
    add(&repo, &[PathBuf::from("big.bin")], &NoopProgress).unwrap();
    let oid = gat_io::LockStore::load_repository(&layout(tmp.path()))
        .unwrap()
        .entries[0]
        .oid;
    commit_all(tmp.path(), "add big.bin");

    let remote_dir = tempfile::tempdir().unwrap();
    let url = test_support_git::file_remote_url(remote_dir.path());
    remote_add_with_default(&repo, "origin", url).unwrap();
    push(&repo, None, None, &NoopProgress).unwrap();

    std::fs::remove_dir_all(cache_path(&repo)).unwrap();
    let objects_dir = cache_path(&repo);
    std::fs::create_dir_all(&objects_dir).unwrap();
    {
        cache_root(&repo).break_database_for_test();
    }

    fetch_current(&repo, &Selection::root(), None, &NoopProgress).unwrap();
    assert!(cache_root(&repo).presence().contains(&oid));
}

/// Repair persists proofs with the same best-effort contract as fetch: a
/// proof DB that fails after opening must not turn a durably repaired object
/// into a reported repair failure.
#[test]
fn repair_succeeds_when_the_proof_db_fails_after_opening_successfully() {
    common::enter_remote_runtime!();
    let tmp = test_repo();
    let repo = ::test_support::repository(tmp.path());
    std::fs::write(tmp.path().join("big.bin"), b"payload").unwrap();
    add(&repo, &[PathBuf::from("big.bin")], &NoopProgress).unwrap();
    let oid = gat_io::LockStore::load_repository(&layout(tmp.path()))
        .unwrap()
        .entries[0]
        .oid;
    commit_all(tmp.path(), "add big.bin");

    let remote_dir = tempfile::tempdir().unwrap();
    let url = test_support_git::file_remote_url(remote_dir.path());
    remote_add_with_default(&repo, "origin", url).unwrap();
    push(&repo, None, None, &NoopProgress).unwrap();

    std::fs::remove_dir_all(cache_path(&repo)).unwrap();
    std::fs::create_dir_all(cache_path(&repo)).unwrap();
    cache_root(&repo).break_database_for_test();

    let mut operation =
        gat_engine::acquire_operation_without_desired_state(&repo, &NoopProgress).unwrap();
    let corrupted = vec![(gp("big.bin"), oid)];
    let task = NoopProgress.begin(ProgressSpec::indeterminate(
        ProgressOperation::Synchronizing,
    ));
    let outcome = repair_corrupted(&mut operation, None, &corrupted, &task.handle());

    assert!(outcome.failures.is_empty(), "{:?}", outcome.failures);
    assert_eq!(outcome.repaired, 1);
    assert!(cache_root(&repo).presence().contains(&oid));
}

#[test]
fn fetch_skips_remote_and_hash_when_cached_object_is_already_verified() {
    common::enter_remote_runtime!(rt);
    let tmp = test_repo();
    let repo = ::test_support::repository(tmp.path());
    std::fs::write(tmp.path().join("big.bin"), b"payload").unwrap();
    add(&repo, &[PathBuf::from("big.bin")], &NoopProgress).unwrap();

    let remote_dir = tempfile::tempdir().unwrap();
    let url = test_support_git::file_remote_url(remote_dir.path());
    remote_add_with_default(&repo, "origin", url).unwrap();
    let handle = rt.handle().clone();

    let fetched = with_exclusive_hash_file_call_count(|| {
        let _enter = handle.enter();
        fetch_current(&repo, &Selection::root(), None, &NoopProgress)
            .unwrap()
            .fetched
    });
    assert_eq!(fetched, 0);
    assert_eq!(hash_file_call_count(), 0);
}

#[test]
fn fetch_downloads_a_file_added_but_not_yet_git_added_or_committed() {
    common::enter_remote_runtime!();
    let tmp = test_repo();
    let repo = ::test_support::repository(tmp.path());
    std::fs::write(tmp.path().join("big.bin"), b"payload").unwrap();
    add(&repo, &[PathBuf::from("big.bin")], &NoopProgress).unwrap();
    // deliberately no `git add`/commit: push/fetch both always use the
    // on-disk (unstaged) lock.

    let remote_dir = tempfile::tempdir().unwrap();
    let url = test_support_git::file_remote_url(remote_dir.path());
    remote_add_with_default(&repo, "origin", url).unwrap();
    push(&repo, None, None, &NoopProgress).unwrap();

    let oid = gat_io::LockStore::load_repository(&layout(tmp.path()))
        .unwrap()
        .entries[0]
        .oid;
    std::fs::remove_dir_all(cache_path(&repo)).unwrap();
    fetch_current(&repo, &Selection::root(), None, &NoopProgress).unwrap();
    assert!(cache_root(&repo).presence().contains(&oid));
}

#[test]
fn pull_recovers_from_a_matching_working_file_while_fetch_remains_cache_only() {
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
    std::fs::write(tmp.path().join("a.bin"), b"local").unwrap();
    add(&repo, &[PathBuf::from("a.bin")], &NoopProgress).unwrap();
    let object = common::only_cached_object_path(tmp.path());
    std::fs::remove_dir_all(cache_path(&repo)).unwrap();

    assert!(fetch_current(&repo, &Selection::root(), None, &NoopProgress).is_err());
    assert!(!object.exists());
    // No materialized proof survives. The coherent recovery read itself
    // can supply one, subject to reconciliation checking the file again.
    std::fs::remove_dir_all(tmp.path().join(".gat/state")).unwrap();
    let reads = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let count = reads.clone();
    let _hook = gat_io::cache_race_test_hooks::install(tmp.path().join("a.bin"), move |_| {
        count.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    });
    let progress = RecordingProgress::new();
    let outcome = pull_current(&repo, Selection::root(), None, &progress).unwrap();
    assert!(outcome.is_clean());
    assert_eq!(outcome.fetched, 0);
    assert_eq!(outcome.changes().recovered, 1);
    assert_eq!(outcome.outcome.replaced, 0);
    assert_eq!(std::fs::read(object).unwrap(), b"local");
    assert_eq!(reads.load(std::sync::atomic::Ordering::Relaxed), 1);
    let store = storage::StateStore::open(&layout(tmp.path())).unwrap();
    let rows = store.load_all_raw().unwrap();
    assert_eq!(rows.len(), 1);
    assert!(storage::state_materialized_row_has_proof_for_test(&rows[0]));
    let task = progress.only(ProgressOperation::Pulling);
    assert_eq!(task.position, 1);
    assert!(
        task.activities
            .contains(&ProgressActivity::ReconcilingWorkingTree)
    );
    assert_eq!(
        progress
            .tasks()
            .iter()
            .filter(|task| task.unit.is_some())
            .count(),
        1
    );
}

#[test]
fn pull_counts_cached_recovered_and_downloaded_objects_once_and_preserves_edits() {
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
    for file in ["cached", "recover", "download", "edited"] {
        std::fs::write(tmp.path().join(file), file).unwrap();
    }
    add(&repo, &[PathBuf::from(".")], &NoopProgress).unwrap();
    push(&repo, None, None, &NoopProgress).unwrap();
    let cache = cache_root(&repo);
    let lock = gat_io::LockStore::load_repository(&layout(tmp.path())).unwrap();
    for entry in &lock.entries {
        if entry.path.as_str() != "cached" {
            cache.make_object_writable_for_test(&entry.oid).unwrap();
            std::fs::remove_file(cache.object_path_for_test(&entry.oid)).unwrap();
        }
        if entry.path.as_str() == "recover" {
            std::fs::remove_file(remote.path().join(storage::object_key_oid(&entry.oid))).unwrap();
        }
    }
    std::fs::remove_file(tmp.path().join("download")).unwrap();
    std::fs::write(tmp.path().join("edited"), b"edited locally").unwrap();
    let progress = RecordingProgress::new();
    let outcome = pull_current(&repo, Selection::root(), None, &progress).unwrap();
    assert_eq!(outcome.fetched, 2);
    assert_eq!(outcome.changes().recovered, 1);
    assert_eq!(outcome.outcome.conflicts, ["edited".to_owned()]);
    assert_eq!(
        std::fs::read(tmp.path().join("edited")).unwrap(),
        b"edited locally"
    );
    assert_eq!(
        std::fs::read(tmp.path().join("download")).unwrap(),
        b"download"
    );
    assert_eq!(progress.only(ProgressOperation::Pulling).position, 4);
    for entry in &lock.entries {
        assert_eq!(
            std::fs::read(cache.object_path_for_test(&entry.oid)).unwrap(),
            entry.path.as_str().as_bytes()
        );
    }
}

#[test]
fn push_recovers_current_content_only_when_the_remote_also_needs_it() {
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
    std::fs::write(tmp.path().join("a.bin"), b"local").unwrap();
    add(&repo, &[PathBuf::from("a.bin")], &NoopProgress).unwrap();
    let oid = common::only_tracked_oid(tmp.path());
    let object = cache_root(&repo).object_path_for_test(&oid);
    let uploaded = remote.path().join(storage::object_key_oid(&oid));

    for needs_upload in [true, false] {
        std::fs::remove_dir_all(cache_path(&repo)).unwrap();
        let progress = RecordingProgress::new();
        let outcome = push(&repo, None, None, &progress).unwrap();
        assert!(outcome.skipped.is_empty());
        assert_eq!(std::fs::read(&uploaded).unwrap(), b"local");
        assert_eq!(object.exists(), needs_upload);
        assert_eq!(progress.only(ProgressOperation::Pushing).position, 1);
        assert_eq!(common::only_tracked_oid(tmp.path()), oid);
    }
}

#[test]
fn current_transfers_skip_a_proven_previous_version_before_trying_another_copy() {
    common::enter_remote_runtime!();
    for (pulling, edited) in [(true, true), (true, false), (false, false)] {
        let tmp = test_repo();
        let repo = ::test_support::repository(tmp.path());
        let remote = tempfile::tempdir().unwrap();
        remote_add_with_default(
            &repo,
            "origin",
            test_support_git::file_remote_url(remote.path()),
        )
        .unwrap();
        let prior = tmp.path().join("a.bin");
        std::fs::write(&prior, b"stale previous version").unwrap();
        std::fs::write(tmp.path().join("z.bin"), b"desired").unwrap();
        add(&repo, &[PathBuf::from("*.bin")], &NoopProgress).unwrap();
        let mut lock = gat_io::LockStore::load_repository(&layout(tmp.path())).unwrap();
        let desired = lock.entries[1].oid;
        lock.entries[0].oid = desired;
        repo.publish_lock_fixture(&lock).unwrap();
        std::fs::remove_dir_all(cache_path(&repo)).unwrap();

        if edited {
            common::edit_preserving_stat(&prior, b"local previous version");
        }
        let object = cache_root(&repo).object_path_for_test(&desired);
        let _guard = gat_io::cache_race_test_hooks::install(prior.clone(), move |_| {
            // Only checkout can read this path, after another copy has
            // supplied the object and a replacement is possible.
            assert!(
                pulling && object.is_file(),
                "used a known previous version as a source"
            );
        });
        if pulling {
            let result = pull_current(&repo, Selection::root(), None, &NoopProgress).unwrap();
            assert_eq!(result.changes().recovered, 1);
            if edited {
                assert_eq!(result.outcome.conflicts, ["a.bin"]);
                assert_eq!(std::fs::read(prior).unwrap(), b"local previous version");
            } else {
                assert!(result.is_clean());
                assert_eq!(std::fs::read(prior).unwrap(), b"desired");
            }
        } else {
            let result = push(&repo, None, None, &NoopProgress).unwrap();
            assert!(result.is_complete());
            assert_eq!(
                std::fs::read(remote.path().join(storage::object_key_oid(&desired))).unwrap(),
                b"desired"
            );
            assert_eq!(std::fs::read(prior).unwrap(), b"stale previous version");
        }
    }
}

/// The first path can restore the cache before any worker visits the
/// edited destination. Its old length and timestamp still look valid.
fn prepare_replacement(repo: &Repo, root: &Path, remote: &Path) -> [gat_core::oid::Oid; 2] {
    remote_add_with_default(repo, "origin", test_support_git::file_remote_url(remote)).unwrap();
    for (name, bytes) in [
        ("a.bin", "one"),
        ("b.bin", "other"),
        ("y.bin", "prior"),
        ("z.bin", "old"),
    ] {
        std::fs::write(root.join(name), bytes).unwrap();
    }
    add(repo, &[PathBuf::from("*.bin")], &NoopProgress).unwrap();
    let mut lock = gat_io::LockStore::load_repository(&layout(root)).unwrap();
    let recovered = lock.entries[0].oid;
    // Both destinations change. Only z needs the evicted object.
    lock.entries[2].oid = lock.entries[1].oid;
    lock.entries[3].oid = recovered;
    repo.publish_lock_fixture(&lock).unwrap();
    common::edit_preserving_stat(&root.join("z.bin"), b"new");
    let cache = cache_root(repo);
    cache.make_object_writable_for_test(&recovered).unwrap();
    std::fs::remove_file(cache.object_path_for_test(&recovered)).unwrap();
    [recovered, lock.entries[1].oid]
}

#[test]
fn retrying_a_failed_pull_protects_the_previous_version_of_a_recovered_object() {
    common::enter_remote_runtime!();
    let tmp = test_repo();
    let repo = ::test_support::repository(tmp.path());
    let remote = tempfile::tempdir().unwrap();
    let [recovered, missing] = prepare_replacement(&repo, tmp.path(), remote.path());
    let edited = tmp.path().join("z.bin");
    std::fs::remove_file(tmp.path().join("b.bin")).unwrap();
    let cache = cache_root(&repo);
    cache.make_object_writable_for_test(&missing).unwrap();
    std::fs::remove_file(cache.object_path_for_test(&missing)).unwrap();

    let pull = || pull_current(&repo, Selection::root(), None, &NoopProgress);
    assert!(pull().is_err());
    assert!(cache.presence().contains(&recovered));
    assert_eq!(std::fs::read(&edited).unwrap(), b"new");

    let object = remote.path().join(storage::object_key_oid(&missing));
    std::fs::create_dir_all(object.parent().unwrap()).unwrap();
    std::fs::write(object, b"other").unwrap();
    let retry = pull().unwrap();
    assert_eq!(retry.outcome.conflicts, ["z.bin"]);
    assert_eq!(std::fs::read(&edited).unwrap(), b"new");
    assert_eq!(std::fs::read(tmp.path().join("b.bin")).unwrap(), b"other");
}

fn rematerialize(
    repo: &Repo,
    selection: Selection,
) -> Result<gat_engine::SyncOutcome, gat_engine::SyncError> {
    let mut operation = DesiredOperation::acquire(repo, &NoopProgress)
        .unwrap()
        .finish_selection();
    gat_engine::test_support::sync_from_snapshot(
        &mut operation,
        &gat_engine::SyncOptions {
            selection,
            policy: gat_engine::ReconciliationPolicy::Validate {
                rematerialize: true,
            },
            ..Default::default()
        },
        None,
    )
}

#[test]
fn recovery_before_checkout_requires_a_durable_replacement_check() {
    common::enter_remote_runtime!();
    for command in ["pull", "push", "repair", "add", "add-new", "sync"] {
        let tmp = test_repo();
        let repo = ::test_support::repository(tmp.path());
        let remote = tempfile::tempdir().unwrap();
        let [target, _] = prepare_replacement(&repo, tmp.path(), remote.path());
        // A newly added path can also supply bytes for another path's
        // pending replacement, without a reuse candidate in the ledger.
        if command == "add-new" {
            std::fs::write(tmp.path().join("x.bin"), b"one").unwrap();
        }
        let db = rusqlite::Connection::open(tmp.path().join(".gat/state/state.sqlite3")).unwrap();
        db.execute_batch(
            "CREATE TRIGGER reject_checkpoint BEFORE UPDATE OF pending_recovery ON reconciliation_meta
             WHEN OLD.pending_recovery = 0 AND (NEW.pending_recovery <> 0 OR NEW.pending_replacements IS NOT NULL)
             BEGIN SELECT RAISE(FAIL, 'test write failure'); END;",
        ).unwrap();
        let scoped = scoped_selection(Path::new("a.bin"));
        let recover = || match command {
            "pull" => pull_current(&repo, scoped.clone(), None, &NoopProgress).is_ok(),
            "push" => push(&repo, Some(&scoped), None, &NoopProgress).is_ok(),
            "repair" => repo.maintenance().repair_cache(&Default::default()).is_ok(),
            "sync" => rematerialize(&repo, scoped.clone()).is_ok(),
            "add" => add(&repo, &[PathBuf::from("a.bin")], &NoopProgress).is_ok(),
            "add-new" => add(&repo, &[PathBuf::from("x.bin")], &NoopProgress).is_ok(),
            _ => unreachable!(),
        };
        assert!(!recover(), "{command} ignored a failed checkpoint");
        assert!(!cache_root(&repo).presence().contains(&target), "{command}");

        db.execute_batch("DROP TRIGGER reject_checkpoint").unwrap();
        assert!(recover(), "{command}");
        assert!(cache_root(&repo).presence().contains(&target));
        // A successful checkout confined to a.bin cannot discharge
        // validation for the unvisited z.bin.
        let unrelated = tmp.path().join("y.bin");
        let _guard = gat_io::cache_race_test_hooks::install(unrelated.clone(), |_| {
            panic!("a different recovered object cannot require this file's bytes");
        });
        let result = pull_current(&repo, Selection::root(), None, &NoopProgress).unwrap();
        assert_eq!(result.outcome.conflicts, ["z.bin"], "{command}");
        assert_eq!(std::fs::read(unrelated).unwrap(), b"other");
        assert_eq!(std::fs::read(tmp.path().join("z.bin")).unwrap(), b"new");
    }
}

#[test]
fn interrupting_local_recovery_skips_siblings_and_discards_unpublished_bytes() {
    common::enter_remote_runtime!();
    for pulling in [true, false] {
        for matching in [true, false] {
            let tmp = test_repo();
            let repo = ::test_support::repository(tmp.path());
            let remote = tempfile::tempdir().unwrap();
            remote_add_with_default(
                &repo,
                "origin",
                test_support_git::file_remote_url(remote.path()),
            )
            .unwrap();
            for name in ["a.bin", "b.bin", "z.bin"] {
                std::fs::write(tmp.path().join(name), b"shared").unwrap();
            }
            add(&repo, &[PathBuf::from("*.bin")], &NoopProgress).unwrap();
            let oid = gat_core::oid::Oid::from_bytes(*blake3::hash(b"shared").as_bytes());
            let object = cache_root(&repo).object_path_for_test(&oid);
            if !matching {
                std::fs::write(tmp.path().join("a.bin"), b"modified").unwrap();
            }
            std::fs::remove_dir_all(cache_path(&repo)).unwrap();
            std::fs::remove_dir_all(tmp.path().join(".gat/state")).unwrap();
            let desired = DesiredOperation::acquire(&repo, &NoopProgress).unwrap();
            let cancellation = desired.operation().transfer_cancellation();
            let _first =
                gat_io::cache_race_test_hooks::install(tmp.path().join("a.bin"), move |_| {
                    cancellation.cancel();
                });
            let _next = gat_io::cache_race_test_hooks::install(tmp.path().join("b.bin"), |_| {
                panic!("recovery opened a new source after cancellation")
            });
            if pulling {
                let error = pull_selected(desired, Selection::root(), None, None, &NoopProgress)
                    .unwrap_err();
                assert!(matches!(error, gat_command::SyncError::Fetch(source)
                    if matches!(*source, gat_command::FetchError::Download(gat_engine::ReceiveError::Cancelled))));
            } else {
                let error = push_selected(desired, None, &NoopProgress).unwrap_err();
                assert!(matches!(
                    error,
                    gat_command::PushError::Upload(gat_engine::UploadError::Cancelled)
                ));
            }
            assert!(!object.exists());
        }
    }
}

#[test]
fn pull_starts_an_earlier_download_while_later_local_reads_are_pending() {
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
    std::fs::write(tmp.path().join("a.bin"), b"remote").unwrap();
    std::fs::write(tmp.path().join("z.bin"), b"local").unwrap();
    add(&repo, &[PathBuf::from("*.bin")], &NoopProgress).unwrap();
    push(&repo, None, None, &NoopProgress).unwrap();
    std::fs::remove_dir_all(cache_path(&repo)).unwrap();
    std::fs::remove_file(tmp.path().join("a.bin")).unwrap();

    let oid = gat_core::oid::Oid::from_bytes(*blake3::hash(b"remote").as_bytes());
    let (start, started) = std::sync::mpsc::channel();
    let object = remote.path().join(storage::object_key_oid(&oid));
    let _remote = gat_io::cache_race_test_hooks::install(object, move |_| start.send(()).unwrap());
    let _local = gat_io::cache_race_test_hooks::install(tmp.path().join("z.bin"), move |_| {
        started
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("download waited for later local reads");
    });

    let result = pull_current(&repo, Selection::root(), None, &NoopProgress).unwrap();
    assert!(result.is_clean());
    assert_eq!(result.fetched, 1);
    assert_eq!(result.changes().recovered, 1);
    assert_eq!(std::fs::read(tmp.path().join("a.bin")).unwrap(), b"remote");
}

/// A timestamp-preserving edit disproves a stat shortcut only when recovery
/// reads the file. The next command must see the edit even if checkout never ran.
fn check_recovery_evidence(interrupted: bool, recover: impl FnOnce(&Repo, &Path)) {
    let tmp = test_repo();
    let repo = ::test_support::repository(tmp.path());
    let remote = tempfile::tempdir().unwrap();
    remote_add_with_default(
        &repo,
        "origin",
        test_support_git::file_remote_url(remote.path()),
    )
    .unwrap();
    let edited = tmp.path().join("a.bin");
    let sibling = tmp.path().join("b.bin");
    std::fs::write(&edited, b"old").unwrap();
    std::fs::write(&sibling, b"old").unwrap();
    add(&repo, &[PathBuf::from("*.bin")], &NoopProgress).unwrap();
    common::edit_preserving_stat(&edited, b"new");
    std::fs::remove_dir_all(cache_path(&repo)).unwrap();

    recover(&repo, tmp.path());

    let store = storage::StateStore::open(&layout(tmp.path())).unwrap();
    let rows = store
        .materialized_rows_for([&gp("a.bin"), &gp("b.bin")])
        .unwrap();
    assert_eq!(rows.len(), 2);
    assert!(!storage::state_materialized_row_has_proof_for_test(
        &rows[0]
    ));
    assert!(storage::state_materialized_row_has_proof_for_test(&rows[1]));
    assert_eq!(std::fs::read(&edited).unwrap(), b"new");
    if interrupted {
        return;
    }
    assert!(
        cache_root(&repo)
            .object_path_for_test(&rows[0].oid())
            .is_file()
    );
    let result = rematerialize(&repo, scoped_selection(Path::new("a.bin"))).unwrap();
    assert_eq!(result.conflicts, [gp("a.bin")]);
    assert_eq!(std::fs::read(edited).unwrap(), b"new");
    add(&repo, &[PathBuf::from("a.bin")], &NoopProgress).unwrap();
    let lock = storage::LockStore::load_repository(&layout(tmp.path())).unwrap();
    assert_eq!(
        lock.entries[0].oid.as_bytes(),
        blake3::hash(b"new").as_bytes()
    );
}

#[test]
fn recovery_retires_disproved_stats_before_an_alternate_can_restore_the_object() {
    common::enter_remote_runtime!();
    for command in ["push", "pull", "repair"] {
        check_recovery_evidence(false, |repo, root| {
            let (send, observed) = std::sync::mpsc::channel();
            let layout = layout(root);
            // Read through a separate connection while the operation is still
            // live, before any consumer can see the recovered cache object.
            let _hook = gat_io::cache_race_test_hooks::install(root.join("b.bin"), move |_| {
                let store = storage::StateStore::open(&layout).unwrap();
                let rows = store.materialized_rows_for([&gp("a.bin")]).unwrap();
                send.send(storage::state_materialized_row_has_proof_for_test(&rows[0]))
                    .unwrap();
            });
            match command {
                "push" => {
                    let desired = DesiredOperation::acquire(repo, &NoopProgress).unwrap();
                    push_selected(desired, None, &NoopProgress).unwrap();
                }
                "pull" => {
                    pull_current(repo, Selection::root(), None, &NoopProgress).unwrap();
                }
                _ => {
                    repo.maintenance()
                        .repair_cache(&gat_core::progress::ProgressHandle::default())
                        .unwrap();
                }
            }
            assert!(
                !observed.try_recv().unwrap(),
                "{command} left a stale proof visible"
            );
        });
    }
}

#[test]
fn stale_transfers_still_retire_disproved_worktree_proofs() {
    common::enter_remote_runtime!();
    for push in [true, false] {
        check_recovery_evidence(false, |repo, root| {
            let desired = DesiredOperation::acquire(repo, &NoopProgress).unwrap();
            // Advance the desired revision without replacing either proof
            // held by the pinned reader.
            std::fs::write(root.join("unrelated"), b"other").unwrap();
            add(repo, &[PathBuf::from("unrelated")], &NoopProgress).unwrap();
            let conflict = if push {
                let error = push_selected(desired, None, &NoopProgress).unwrap_err();
                let gat_command::PushError::Partial { source, uploaded } = error else {
                    panic!("expected a completed upload, got {error:?}");
                };
                assert_eq!(uploaded.get(), 1);
                let gat_command::PushError::Recovery(conflict) = *source else {
                    panic!("expected a recovery failure, got {source:?}");
                };
                conflict
            } else {
                let error = pull_selected(desired, Selection::root(), None, None, &NoopProgress)
                    .unwrap_err();
                let gat_command::SyncError::Partial { source, effects } = error else {
                    panic!("expected a completed recovery, got {error:?}");
                };
                assert_eq!(effects.recovered, 1);
                let gat_command::SyncError::Reconciliation(conflict) = *source else {
                    panic!("expected a reconciliation failure, got {source:?}");
                };
                conflict
            };
            assert_eq!(
                conflict.kind(),
                &gat_engine::SyncErrorKind::MutationAuthority(
                    gat_engine::SyncMutationAuthorityFailureKind::Conflict
                )
            );
        });
    }
}

#[test]
fn stopped_pull_discards_only_disproved_stats_before_another_checkout() {
    common::enter_remote_runtime!();
    for cancel in [false, true] {
        check_recovery_evidence(cancel, |repo, root| {
            let missing = root.join("c.bin");
            std::fs::write(&missing, b"other").unwrap();
            add(repo, &[PathBuf::from("c.bin")], &NoopProgress).unwrap();
            std::fs::remove_file(missing).unwrap();
            std::fs::remove_dir_all(cache_path(repo)).unwrap();

            // Exercise both an error during the walk and cancellation at drain.
            let limits = ExecutionLimits::for_test(if cancel { 8 } else { 1 }, 4096, 8, 4);
            let desired =
                DesiredOperation::acquire_with_limits(repo, &NoopProgress, limits).unwrap();
            let _hook = cancel.then(|| {
                let token = desired.operation().transfer_cancellation();
                gat_io::cache_race_test_hooks::install(root.join("b.bin"), move |_| token.cancel())
            });
            let error =
                pull_selected(desired, Selection::root(), None, None, &NoopProgress).unwrap_err();
            assert!(
                matches!(error, gat_command::SyncError::Fetch(_)),
                "{error:?}"
            );
        });
    }
}

#[test]
fn push_discards_disproved_stats_even_when_recovery_is_cancelled() {
    common::enter_remote_runtime!();
    for cancel in [false, true] {
        check_recovery_evidence(cancel, |repo, root| {
            let desired = DesiredOperation::acquire(repo, &NoopProgress).unwrap();
            let _hook = cancel.then(|| {
                let token = desired.operation().transfer_cancellation();
                gat_io::cache_race_test_hooks::install(root.join("b.bin"), move |_| token.cancel())
            });
            let result = push_selected(desired, None, &NoopProgress);
            if cancel {
                assert!(matches!(
                    result,
                    Err(gat_command::PushError::Upload(
                        gat_engine::UploadError::Cancelled
                    ))
                ));
            } else {
                assert!(result.unwrap().is_complete());
            }
        });
    }
}

/// The desired state changes during an interrupted transfer, so committing
/// its recovery evidence fails too. The interruption is what gets reported.
#[test]
fn an_interrupted_transfer_is_reported_over_a_conflicting_recovery_commit() {
    common::enter_remote_runtime!();
    for push in [true, false] {
        check_recovery_evidence(true, |repo, root| {
            let desired = DesiredOperation::acquire(repo, &NoopProgress).unwrap();
            std::fs::write(root.join("unrelated"), b"other").unwrap();
            add(repo, &[PathBuf::from("unrelated")], &NoopProgress).unwrap();
            let token = desired.operation().transfer_cancellation();
            let _hook = gat_io::cache_race_test_hooks::install(root.join("b.bin"), move |_| {
                token.cancel();
            });
            if push {
                let error = push_selected(desired, None, &NoopProgress).unwrap_err();
                assert!(
                    matches!(
                        error,
                        gat_command::PushError::Upload(gat_engine::UploadError::Cancelled)
                    ),
                    "{error:?}"
                );
            } else {
                let error = pull_selected(desired, Selection::root(), None, None, &NoopProgress)
                    .unwrap_err();
                assert!(
                    matches!(error, gat_command::SyncError::Fetch(_)),
                    "{error:?}"
                );
            }
        });
    }
}

#[test]
fn trusted_pull_discards_disproved_stats_without_checkout_validation() {
    common::enter_remote_runtime!();
    check_recovery_evidence(false, |repo, _| {
        let mut cfg = repo.load_config().unwrap();
        cfg.sync.trust_state = Some(true);
        repo.write_config_fixture(&cfg).unwrap();
        pull_current(repo, Selection::root(), None, &NoopProgress).unwrap();
    });
}

#[test]
fn cache_repair_discards_disproved_stats_without_adopting_edits() {
    common::enter_remote_runtime!();
    check_recovery_evidence(false, |repo, _| {
        repo.maintenance()
            .repair_cache(&gat_core::progress::ProgressHandle::default())
            .unwrap();
    });
}

#[test]
fn partial_cache_repair_retires_disproved_stats_before_reporting_the_error() {
    common::enter_remote_runtime!();
    check_recovery_evidence(false, |repo, root| {
        std::fs::write(root.join("c.bin"), b"other").unwrap();
        add(repo, &[PathBuf::from("c.bin")], &NoopProgress).unwrap();
        let cache = cache_root(repo);
        let oid = gat_core::oid::Oid::from_bytes(*blake3::hash(b"other").as_bytes());
        let object = cache.object_path_for_test(&oid);
        cache.make_object_writable_for_test(&oid).unwrap();
        std::fs::remove_file(&object).unwrap();
        std::fs::create_dir(&object).unwrap();

        let mut failure = repo
            .maintenance()
            .repair_cache(&gat_core::progress::ProgressHandle::default())
            .unwrap_err();
        assert!(matches!(
            failure.take_completed_cache_repair(),
            Some(gat_engine::CacheRepair::Ready {
                recovered: 1,
                missing: 0,
                ..
            })
        ));
    });
}

#[test]
fn pull_never_starts_local_recovery_after_an_earlier_remote_open_failure() {
    common::enter_remote_runtime!();
    let tmp = test_repo();
    let repo = ::test_support::repository(tmp.path());
    std::fs::write(
        tmp.path().join("gat.yaml"),
        "remotes:\n  default: origin\n  origin:\n    url: '${GAT_TEST_UNSET_REMOTE}'\n",
    )
    .unwrap();
    for name in ["a.bin", "b.bin"] {
        std::fs::write(tmp.path().join(name), name).unwrap();
    }
    add(&repo, &[PathBuf::from("*.bin")], &NoopProgress).unwrap();
    let root = cache_root(&repo);
    let lock = storage::LockStore::load_repository(&layout(tmp.path())).unwrap();
    let first = &lock.entries[0].oid;
    root.make_object_writable_for_test(first).unwrap();
    std::fs::write(root.object_path_for_test(first), b"corrupt").unwrap();
    let later = root.object_path_for_test(&lock.entries[1].oid);
    root.make_object_writable_for_test(&lock.entries[1].oid)
        .unwrap();
    std::fs::remove_file(&later).unwrap();
    let error = pull_current(&repo, Selection::root(), None, &NoopProgress).unwrap_err();
    assert!(
        !later.exists(),
        "recovered a later object after remote open failed"
    );
    assert!(matches!(error, gat_command::SyncError::Fetch(source)
        if matches!(*source, gat_command::FetchError::Download(gat_engine::ReceiveError::RemoteOpen { .. }))));
}

#[test]
fn pull_uses_a_failed_recovery_read_to_report_a_conflict_once() {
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
    let path = tmp.path().join("edited.bin");
    std::fs::write(&path, b"desired").unwrap();
    add(&repo, &[PathBuf::from("edited.bin")], &NoopProgress).unwrap();
    push(&repo, None, None, &NoopProgress).unwrap();
    std::fs::remove_dir_all(cache_path(&repo)).unwrap();
    std::fs::remove_dir_all(tmp.path().join(".gat/state")).unwrap();
    std::fs::write(&path, b"local edit").unwrap();
    let mut read = false;
    let _guard = gat_io::cache_race_test_hooks::install(path.clone(), move |_| {
        assert!(
            !std::mem::replace(&mut read, true),
            "conflicting file read twice"
        );
    });
    let outcome = pull_current(&repo, Selection::root(), None, &NoopProgress).unwrap();
    assert_eq!(outcome.fetched, 1);
    assert_eq!(outcome.outcome.conflicts.len(), 1);
    assert_eq!(std::fs::read(path).unwrap(), b"local edit");
}

#[test]
fn selected_copies_can_supply_an_earlier_missing_path_across_transfer_windows() {
    common::enter_remote_runtime!();
    for pulling in [true, false] {
        let tmp = test_repo();
        let repo = ::test_support::repository(tmp.path());
        let remote = tempfile::tempdir().unwrap();
        remote_add_with_default(
            &repo,
            "origin",
            test_support_git::file_remote_url(remote.path()),
        )
        .unwrap();
        for (path, bytes) in [("a.bin", "shared"), ("b.bin", "other"), ("c.bin", "shared")] {
            std::fs::write(tmp.path().join(path), bytes).unwrap();
        }
        add(&repo, &[PathBuf::from("*.bin")], &NoopProgress).unwrap();
        std::fs::remove_file(tmp.path().join("a.bin")).unwrap();
        std::fs::remove_dir_all(cache_path(&repo)).unwrap();

        // Restricting the selection must keep the second copy out of scope.
        let selection = scoped_selection(Path::new("a.bin"));
        if pulling {
            assert!(pull_current(&repo, selection, None, &NoopProgress).is_err());
        } else {
            assert_eq!(
                push(&repo, Some(&selection), None, &NoopProgress)
                    .unwrap()
                    .skipped
                    .len(),
                1
            );
        }

        let progress = RecordingProgress::new();
        let limits = ExecutionLimits::for_test(1, 4096, 8, 4);
        let desired = DesiredOperation::acquire_with_limits(&repo, &NoopProgress, limits).unwrap();
        if pulling {
            let outcome = pull_selected(desired, Selection::root(), None, None, &progress).unwrap();
            assert!(outcome.is_clean());
            assert_eq!(outcome.changes().recovered, 2);
            assert_eq!(outcome.fetched, 0);
            assert_eq!(std::fs::read(tmp.path().join("a.bin")).unwrap(), b"shared");
            assert_eq!(progress.only(ProgressOperation::Pulling).position, 3);
        } else {
            let outcome = push_selected(desired, None, &progress).unwrap();
            assert!(outcome.skipped.is_empty());
            let shared = gat_core::oid::Oid::from_bytes(*blake3::hash(b"shared").as_bytes());
            assert_eq!(
                std::fs::read(remote.path().join(storage::object_key_oid(&shared))).unwrap(),
                b"shared"
            );
            assert!(!tmp.path().join("a.bin").exists());
            assert_eq!(progress.only(ProgressOperation::Pushing).position, 3);
        }
    }
}

#[test]
fn broad_push_never_recovers_from_an_excluded_mount() {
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
    std::fs::create_dir(tmp.path().join("vendor")).unwrap();
    for file in ["a.bin", "vendor/a.bin"] {
        std::fs::write(tmp.path().join(file), b"shared").unwrap();
    }
    add(&repo, &[PathBuf::from(".")], &NoopProgress).unwrap();
    let mut cfg = repo.load_config().unwrap();
    cfg.mounts
        .by_name
        .insert("models".into(), mount_config("vendor"));
    repo.write_config_fixture(&cfg).unwrap();
    std::fs::remove_file(tmp.path().join("a.bin")).unwrap();
    std::fs::remove_dir_all(cache_path(&repo)).unwrap();

    let outcome = push(&repo, None, None, &NoopProgress).unwrap();
    assert_eq!(outcome.skipped.len(), 1);
    assert_eq!(outcome.excluded_mounts.len(), 1);
    let selection = scoped_selection(Path::new("vendor"));
    let selected = push(&repo, Some(&selection), None, &NoopProgress).unwrap();
    assert!(selected.skipped.is_empty());
}

#[test]
fn pull_fetches_and_checks_out() {
    common::enter_remote_runtime!();
    let tmp = test_repo();
    let repo = ::test_support::repository(tmp.path());
    std::fs::write(tmp.path().join("big.bin"), b"payload").unwrap();
    add(&repo, &[PathBuf::from("big.bin")], &NoopProgress).unwrap();
    commit_all(tmp.path(), "add big.bin");

    let remote_dir = tempfile::tempdir().unwrap();
    let url = test_support_git::file_remote_url(remote_dir.path());
    remote_add_with_default(&repo, "origin", url).unwrap();
    push(&repo, None, None, &NoopProgress).unwrap();
    let mut cfg = repo.load_config().unwrap();
    cfg.sync.trust_state = Some(false);
    repo.write_config_fixture(&cfg).unwrap();

    std::fs::remove_file(tmp.path().join("big.bin")).unwrap();
    std::fs::remove_dir_all(cache_path(&repo)).unwrap();
    pull_current(&repo, Selection::root(), None, &NoopProgress).unwrap();
    assert_eq!(
        std::fs::read(tmp.path().join("big.bin")).unwrap(),
        b"payload"
    );
}

#[test]
fn pull_never_rematerializes_an_already_correct_file_after_a_strategy_change() {
    common::enter_remote_runtime!();
    let tmp = test_repo();
    let repo = ::test_support::repository(tmp.path());
    repo.write_config_fixture(&gat_core::config::Config {
        cache: gat_core::config::CacheConfig {
            materialization_strategy: Some(MaterializationMode::Copy.into()),
            ..Default::default()
        },
        ..Default::default()
    })
    .unwrap();
    std::fs::write(tmp.path().join("a.bin"), b"hello").unwrap();
    add(&repo, &[PathBuf::from("a.bin")], &NoopProgress).unwrap();
    commit_all(tmp.path(), "add a.bin");

    let remote_dir = tempfile::tempdir().unwrap();
    let url = test_support_git::file_remote_url(remote_dir.path());
    remote_add_with_default(&repo, "origin", url).unwrap();
    push(&repo, None, None, &NoopProgress).unwrap();
    pull_current(&repo, Selection::root(), None, &NoopProgress).unwrap();

    // Only the materialization strategy changes; `gat pull` has no
    // `--rematerialize` option of its own, and `gat_command::pull` never
    // requests rematerialization during reconciliation, so the
    // already-correct file must be left exactly as it was.
    let mut cfg = repo
        .load_config_scoped(gat_core::config::ConfigScope::Project)
        .unwrap();
    cfg.cache.materialization_strategy = Some(MaterializationMode::Symlink.into());
    repo.write_scoped_config_fixture(&cfg, gat_core::config::ConfigScope::Project)
        .unwrap();

    let outcome = pull_current(&repo, Selection::root(), None, &NoopProgress).unwrap();

    assert_eq!(outcome.outcome.rematerialized, 0);
    assert!(
        !std::fs::symlink_metadata(tmp.path().join("a.bin"))
            .unwrap()
            .file_type()
            .is_symlink(),
        "gat pull must never rematerialize an already-correct file merely \
         because the strategy config changed"
    );
}

/// `pull`'s worktree-mutating sync phase
/// must reject -- via `StaleDesiredRevisionError`, through
/// `Operation::mutate` -- before touching the working tree/materialized
/// state, if the desired state (`gat.lock`) changed after `pull`'s
/// `DesiredOperation` (and so its desired-state selection/remote work) was
/// already captured. Simulates the race directly rather than with real
/// threads (already covered for raw lock contention by
/// `concurrent_sync_attempts_do_not_corrupt_state`): builds one
/// `DesiredOperation` (as the real `pull` entry point does), then lands a
/// second, independent `gat add` -- exactly the kind of concurrent
/// desired-state mutation another process could commit while this
/// operation's fetch/selection work was in flight -- before feeding that
/// now-stale operation into `gat_command::test_support::pull_with_desired_operation`.
#[test]
fn pull_rejects_a_stale_desired_revision_before_any_worktree_mutation() {
    common::enter_remote_runtime!();
    assert_stale_pull(false);
    assert_stale_pull(true);
}

fn assert_stale_pull(evict: bool) {
    let tmp = test_repo();
    let repo = ::test_support::repository(tmp.path());
    std::fs::write(tmp.path().join("big.bin"), b"payload").unwrap();
    add(&repo, &[PathBuf::from("big.bin")], &NoopProgress).unwrap();
    commit_all(tmp.path(), "add big.bin");

    let remote_dir = tempfile::tempdir().unwrap();
    let url = test_support_git::file_remote_url(remote_dir.path());
    remote_add_with_default(&repo, "origin", url).unwrap();
    push(&repo, None, None, &NoopProgress).unwrap();

    std::fs::remove_file(tmp.path().join("big.bin")).unwrap();
    let oid = gat_io::LockStore::load_repository(&layout(tmp.path()))
        .unwrap()
        .entries[0]
        .oid;
    let root = cache_root(&repo);
    if evict {
        root.make_object_writable_for_test(&oid).unwrap();
        std::fs::remove_file(root.object_path_for_test(&oid)).unwrap();
    }

    // Captures this operation's desired-state revision now, before the
    // concurrent mutation below.
    let desired_op = DesiredOperation::acquire(&repo, &NoopProgress).unwrap();

    // A second, independent `gat add` -- simulating another process
    // committing a desired-state change while `desired_op`'s owner was
    // still doing fetch/selection work.
    std::fs::write(tmp.path().join("second.bin"), b"more payload").unwrap();
    add(&repo, &[PathBuf::from("second.bin")], &NoopProgress).unwrap();

    let err = pull_selected(desired_op, Selection::root(), None, None, &NoopProgress).unwrap_err();
    assert!(root.object_path_for_test(&oid).exists());
    let err = if evict {
        let gat_command::SyncError::Partial { source, effects } = err else {
            panic!("expected a completed download, got {err:?}");
        };
        assert_eq!(
            effects,
            gat_command::SyncChanges {
                fetched: 1,
                ..Default::default()
            }
        );
        *source
    } else {
        err
    };
    assert!(matches!(
        err,
        gat_command::SyncError::Reconciliation(ref sync)
            if sync.kind()
                == &gat_engine::SyncErrorKind::MutationAuthority(
                    gat_engine::SyncMutationAuthorityFailureKind::Conflict
                )
    ));

    // The rejected mutation must never have touched the working tree:
    // `big.bin` (which the stale, would-be reconciliation would have
    // recreated) stays absent.
    assert!(!tmp.path().join("big.bin").exists());
}

/// `hook()` (the Git-hook-triggered
/// fetch+sync entry point) and repair+resync both reconcile through the
/// exact same `sync_with_operation` -> `sync_with_operation_impl` ->
/// `sync_from_snapshot` -> `Operation::mutate` path `pull` does (there is no
/// separate bespoke acquire/revalidate/sync sequence per composite command,
/// for hook-triggered sync --
/// so a stale desired revision must be rejected there too, before any
/// worktree mutation, exactly as
/// `pull_rejects_a_stale_desired_revision_before_any_worktree_mutation`
/// proves for `pull`. Drives `sync_with_operation` directly (the shared
/// function both `hook()` and repair+resync call into) with a
/// `DesiredOperation` whose desired-state revision has gone stale, exactly
/// as `hook()`/`pull()` build one before their own sync phase.
#[test]
fn hook_and_repair_resync_share_pulls_stale_desired_revision_rejection_before_any_worktree_mutation()
 {
    common::enter_remote_runtime!();
    let tmp = test_repo();
    let repo = ::test_support::repository(tmp.path());
    std::fs::write(tmp.path().join("big.bin"), b"payload").unwrap();
    add(&repo, &[PathBuf::from("big.bin")], &NoopProgress).unwrap();
    commit_all(tmp.path(), "add big.bin");

    let remote_dir = tempfile::tempdir().unwrap();
    let url = test_support_git::file_remote_url(remote_dir.path());
    remote_add_with_default(&repo, "origin", url).unwrap();
    push(&repo, None, None, &NoopProgress).unwrap();

    std::fs::remove_file(tmp.path().join("big.bin")).unwrap();

    // Captures this operation's desired-state revision now, exactly as
    // `hook()`/repair+resync do before their own sync phase.
    let desired_op = DesiredOperation::acquire(&repo, &NoopProgress).unwrap();

    // A second, independent `gat add` -- simulating another process
    // committing a desired-state change while the hook/repair+resync
    // invocation's earlier work (fetch, or the repair pass itself) was
    // still in flight.
    std::fs::write(tmp.path().join("second.bin"), b"more payload").unwrap();
    add(&repo, &[PathBuf::from("second.bin")], &NoopProgress).unwrap();

    let mut operation = desired_op.finish_selection();
    let err = gat_command::test_support::sync_with_operation(
        &mut operation,
        gat_command::SyncRequest {
            selection: Selection::root().into(),
            force: false,
            dry_run: false,
            trust_state: false,
            fetch: false,
            repair: false,
            remote: None,
            rematerialize: false,
        },
        0,
        false,
        &NoopProgress,
    )
    .unwrap_err();
    assert!(matches!(
        err,
        gat_command::SyncError::Reconciliation(ref sync)
            if sync.kind()
                == &gat_engine::SyncErrorKind::MutationAuthority(
                    gat_engine::SyncMutationAuthorityFailureKind::Conflict
                )
    ));

    // The rejected mutation must never have touched the working tree:
    // `big.bin` (which the stale, would-be reconciliation would have
    // recreated) stays absent.
    assert!(!tmp.path().join("big.bin").exists());
}

/// One `gat pull` invocation -- its selection resolution,
/// `fetch_selected`, `sync_with_operation`, and any implicit repair that
/// sync triggers -- must share one coherent `Operation`/`Session`: exactly
/// one effective-config load for the
/// whole invocation, and at most one remote operator initialized per
/// effective remote actually used (never the configured-but-unused
/// second remote).
#[test]
fn pull_shares_one_coherent_context_across_fetch_sync_and_repair() {
    common::enter_remote_runtime!();
    let tmp = test_repo();
    let repo = ::test_support::repository(tmp.path());
    repo.write_config_fixture(&gat_core::config::Config {
        cache: gat_core::config::CacheConfig {
            materialization_strategy: Some(MaterializationMode::Copy.into()),
            ..Default::default()
        },
        sync: gat_core::config::SyncConfig {
            trust_state: Some(false),
            auto_repair: Some(true),
            ..Default::default()
        },
        ..Default::default()
    })
    .unwrap();

    std::fs::write(tmp.path().join("fetched.bin"), b"payload").unwrap();
    std::fs::write(tmp.path().join("a.bin"), b"hello").unwrap();
    std::fs::write(tmp.path().join("b.bin"), b"hello").unwrap();
    add(
        &repo,
        &[
            PathBuf::from("fetched.bin"),
            PathBuf::from("a.bin"),
            PathBuf::from("b.bin"),
        ],
        &NoopProgress,
    )
    .unwrap();
    commit_all(tmp.path(), "add fetched.bin, a.bin, and b.bin");

    let remote_dir = tempfile::tempdir().unwrap();
    let url = test_support_git::file_remote_url(remote_dir.path());
    remote_add_with_default(&repo, "origin", url).unwrap();
    // A second, configured-but-never-used remote: nothing routes to
    // it and it isn't the default, so a well-behaved pull must never
    // initialize its operator.
    let unused_remote_dir = tempfile::tempdir().unwrap();
    let unused_url = test_support_git::file_remote_url(unused_remote_dir.path());
    remote_add_with_default(&repo, "unused", unused_url).unwrap();
    push(&repo, None, None, &NoopProgress).unwrap();

    // Force a genuine fetch: remove the local checkout and cache
    // object for `fetched.bin` only, leaving `a.bin`/`b.bin`'s cache
    // entries intact so they can still be corrupted below.
    let lock = gat_io::LockStore::load_repository(&layout(tmp.path())).unwrap();
    let fetched_oid = lock
        .entries
        .iter()
        .find(|e| e.path == "fetched.bin")
        .unwrap()
        .oid;
    std::fs::remove_file(tmp.path().join("fetched.bin")).unwrap();
    let fetched_obj = cache_root(&repo).object_path_for_test(&fetched_oid);
    let _ = cache_root(&repo).make_object_writable_for_test(&fetched_oid);
    std::fs::remove_file(&fetched_obj).unwrap();

    // Force a genuine repair: corrupt the shared oid's cache object
    // and locally edit both paths referencing it.
    let oid = lock.entries.iter().find(|e| e.path == "a.bin").unwrap().oid;
    let cache_root = cache_root(&repo);
    let obj = cache_root.object_path_for_test(&oid);
    cache_root.make_object_writable_for_test(&oid).unwrap();
    std::fs::write(&obj, b"corrupted").unwrap();
    // Remove (rather than locally edit) the working copies so plan
    // has to materialize them from the cache and discovers the
    // corruption, instead of reporting a conflict against a local
    // edit (which `pull`, unlike `gat sync --force`, can never
    // override).
    std::fs::remove_file(tmp.path().join("a.bin")).unwrap();
    std::fs::remove_file(tmp.path().join("b.bin")).unwrap();

    let config_loads_before = gat_engine::test_support::config_loads();
    let remote_opens_before = gat_engine::test_support::remote_opens();
    let cache_db_opens_before = gat_io::cache_proof_test_support::snapshot().cache_db_opens;
    pull_current(&repo, Selection::root(), None, &NoopProgress).unwrap();
    let cache_db_opens_after = gat_io::cache_proof_test_support::snapshot().cache_db_opens;

    assert_eq!(
        gat_engine::test_support::config_loads() - config_loads_before,
        1,
        "one gat pull invocation (fetch, sync, and its repair pass) \
             must load effective config exactly once"
    );
    assert_eq!(
        gat_engine::test_support::remote_opens() - remote_opens_before,
        1,
        "fetching from and repairing against the same effective remote \
             must initialize its operator at most once, and the unused \
             second remote must never be initialized"
    );
    // This one operation's fetch, repair, and
    // (post-repair) resync phases must all share exactly one proof-index
    // (`cache.sqlite3`) connection -- no phase directly constructs its
    // own `CacheClient`/`CacheState`.
    assert_eq!(
        cache_db_opens_after - cache_db_opens_before,
        1,
        "one gat pull invocation (fetch, sync, and its repair pass) must \
             open the proof database exactly once, sharing one CacheSession \
             across every phase instead of each phase opening its own"
    );
    assert_eq!(
        std::fs::read(tmp.path().join("fetched.bin")).unwrap(),
        b"payload"
    );
    assert_eq!(std::fs::read(&obj).unwrap(), b"hello");
}

/// `gat pull`'s fetch phase
/// failing (a broken remote whose file URL root is a plain file, not a
/// directory) must never leave more than one task active, and the later
/// `Synchronizing`/`Repairing` phases must never begin once fetch has
/// already failed -- the `Fetching` task's owner must be dropped before
/// any subsequent phase could begin.
#[test]
fn pull_fetch_failure_never_advances_past_fetching() {
    common::enter_remote_runtime!();
    let tmp = test_repo();
    let repo = ::test_support::repository(tmp.path());
    std::fs::write(tmp.path().join("a.bin"), b"payload").unwrap();
    add(&repo, &[PathBuf::from("a.bin")], &NoopProgress).unwrap();
    commit_all(tmp.path(), "add a.bin");

    let not_a_dir = tmp.path().join("not-a-directory");
    std::fs::write(&not_a_dir, b"not a directory").unwrap();
    remote_add_with_default(
        &repo,
        "origin",
        test_support_git::file_remote_url(&not_a_dir),
    )
    .unwrap();

    // Force a genuine fetch attempt: remove the local checkout and cache
    // object so `pull` can't just synchronize from what's already local.
    let lock = gat_io::LockStore::load_repository(&layout(tmp.path())).unwrap();
    let oid = lock.entries[0].oid;
    std::fs::remove_file(tmp.path().join("a.bin")).unwrap();
    let obj = cache_root(&repo).object_path_for_test(&oid);
    let _ = cache_root(&repo).make_object_writable_for_test(&oid);
    std::fs::remove_file(&obj).unwrap();

    let progress = RecordingProgress::new();
    pull_current(&repo, Selection::root(), None, &progress).unwrap_err();

    assert_eq!(
        progress.max_active_tasks(),
        1,
        "a fetch failure must never leave more than one task active"
    );
    assert_eq!(
        progress.count_of(ProgressOperation::Synchronizing),
        0,
        "Synchronizing must never begin once the Fetching phase has already failed"
    );
}

#[test]
fn push_and_fetch_use_an_explicitly_named_non_default_remote() {
    common::enter_remote_runtime!();
    let tmp = test_repo();
    let repo = ::test_support::repository(tmp.path());
    std::fs::write(tmp.path().join("big.bin"), b"payload").unwrap();
    add(&repo, &[PathBuf::from("big.bin")], &NoopProgress).unwrap();
    commit_all(tmp.path(), "add big.bin");
    let oid = gat_io::LockStore::load_repository(&layout(tmp.path()))
        .unwrap()
        .entries[0]
        .oid;

    let origin_dir = tempfile::tempdir().unwrap();
    let backup_dir = tempfile::tempdir().unwrap();
    remote_add_with_default(
        &repo,
        "origin",
        test_support_git::file_remote_url(origin_dir.path()),
    )
    .unwrap();
    remote_add_with_default(
        &repo,
        "backup",
        test_support_git::file_remote_url(backup_dir.path()),
    )
    .unwrap();
    let backup = RemoteName::from_string("backup".to_string());
    push(&repo, None, Some(&backup), &NoopProgress).unwrap();
    assert!(
        backup_dir
            .path()
            .join(storage::object_key_oid(&oid))
            .is_file()
    );
    assert!(
        !origin_dir
            .path()
            .join(storage::object_key_oid(&oid))
            .exists()
    );

    std::fs::remove_dir_all(cache_path(&repo)).unwrap();
    let outcome = fetch_current(&repo, &Selection::root(), Some(&backup), &NoopProgress).unwrap();
    assert_eq!(outcome.fetched, 1);
    assert!(cache_root(&repo).presence().contains(&oid));
}

/// Route-consistent remote resolution: an empty selection
/// performs no path-based remote work, so `push` with a bare (no
/// explicit `--remote`) selection must succeed even with no
/// `remotes.default` configured.
#[test]
fn bare_push_with_an_empty_selection_and_no_configured_remote_succeeds() {
    common::enter_remote_runtime!();
    let tmp = test_repo();
    let repo = ::test_support::repository(tmp.path());
    // Deliberately no `gat add` and no configured remote at all.

    let outcome = push(&repo, None, None, &NoopProgress).unwrap();
    assert_eq!(outcome.total, 0);
}

/// Route-consistent remote resolution: even though an empty
/// selection does not require `remotes.default`; an *explicitly*
/// supplied `--remote NAME` must still be validated -- a typo'd
/// override name is a caller mistake that should surface clearly, not
/// be silently accepted just because there was nothing to push.
#[test]
fn explicit_remote_push_with_an_empty_selection_still_validates_the_name() {
    common::enter_remote_runtime!();
    let tmp = test_repo();
    let repo = ::test_support::repository(tmp.path());
    // Deliberately no `gat add` and no configured remote at all.

    let missing = RemoteName::from_string("does-not-exist".to_string());
    let err = push(&repo, None, Some(&missing), &NoopProgress).unwrap_err();
    assert!(err.to_string().contains("does-not-exist"));
}

/// Route-consistent remote resolution mirrors the push case:
/// an empty selection performs no path-based remote work, so `fetch`
/// with a bare (no explicit `--remote`) selection must succeed even
/// with no `remotes.default` configured.
#[test]
fn bare_fetch_with_an_empty_selection_and_no_configured_remote_succeeds() {
    common::enter_remote_runtime!();
    let tmp = test_repo();
    let repo = ::test_support::repository(tmp.path());
    // Deliberately no `gat add` and no configured remote at all.

    let outcome = fetch_current(&repo, &Selection::root(), None, &NoopProgress).unwrap();
    assert_eq!(outcome.fetched, 0);
}

/// Route-consistent remote resolution: even though an empty
/// selection does not require `remotes.default`; an *explicitly*
/// supplied `--remote NAME` must still be validated for `fetch`, same
/// as `push`.
#[test]
fn explicit_remote_fetch_with_an_empty_selection_still_validates_the_name() {
    common::enter_remote_runtime!();
    let tmp = test_repo();
    let repo = ::test_support::repository(tmp.path());
    // Deliberately no `gat add` and no configured remote at all.

    let remote = RemoteName::from_string("does-not-exist".to_string());
    let err = fetch_current(&repo, &Selection::root(), Some(&remote), &NoopProgress).unwrap_err();
    assert!(err.to_string().contains("does-not-exist"));
}

#[test]
fn push_with_nothing_tracked_reports_zero_items() {
    common::enter_remote_runtime!();
    let tmp = test_repo();
    let repo = ::test_support::repository(tmp.path());
    // Nothing has ever been `gat add`ed, so gat.lock has no entries.

    let remote_dir = tempfile::tempdir().unwrap();
    let url = test_support_git::file_remote_url(remote_dir.path());
    remote_add_with_default(&repo, "origin", url).unwrap();

    push(&repo, None, None, &NoopProgress).unwrap();
    assert!(
        std::fs::read_dir(remote_dir.path())
            .unwrap()
            .next()
            .is_none(),
        "nothing is tracked, so nothing should be pushed"
    );
}

#[test]
fn push_skips_entries_missing_from_local_cache_without_erroring() {
    common::enter_remote_runtime!();
    let tmp = test_repo();
    let repo = ::test_support::repository(tmp.path());
    std::fs::write(tmp.path().join("big.bin"), b"payload").unwrap();
    add(&repo, &[PathBuf::from("big.bin")], &NoopProgress).unwrap();
    commit_all(tmp.path(), "add big.bin");

    std::fs::remove_file(tmp.path().join("big.bin")).unwrap();
    // Simulate a fresh clone: gat.lock is committed but the local
    // object cache is empty (nothing was ever `gat add`ed/fetched here).
    std::fs::remove_dir_all(cache_path(&repo)).unwrap();
    std::fs::create_dir_all(cache_path(&repo)).unwrap();

    let remote_dir = tempfile::tempdir().unwrap();
    let url = test_support_git::file_remote_url(remote_dir.path());
    remote_add_with_default(&repo, "origin", url).unwrap();

    // Push must not error just because an object isn't cached locally.
    let progress = RecordingProgress::new();
    let outcome = push(&repo, None, None, &progress).unwrap();
    assert_eq!(outcome.total, 1);
    assert_eq!(outcome.skipped.len(), 1);
    assert_eq!(outcome.skipped[0].path, "big.bin");
    assert_eq!(
        outcome.skipped[0].reason,
        gat_command::PushSkipReason::CacheMissing {
            oid: gat_core::oid::Oid::from_bytes(*blake3::hash(b"payload").as_bytes()),
        }
    );

    // A missing-from-cache obligation still reaches a terminal outcome
    // (skipped) and must advance the `Pushing` position exactly once,
    // same as an uploaded or already-present obligation would.
    let task = progress.only(ProgressOperation::Pushing);
    assert_eq!(
        task.position, 1,
        "a skipped-missing obligation must still be counted as processed"
    );
    assert!(
        std::fs::read_dir(remote_dir.path())
            .unwrap()
            .next()
            .is_none(),
        "nothing should have been uploaded"
    );
}

/// An obligation that aborts on
/// a fatal error *before* reaching any terminal outcome (already-present,
/// uploaded, skipped-missing, skipped-corrupt) must never advance the
/// `Pushing` position. Routing the only obligation to a remote whose file
/// URL root is a plain file, not a directory, makes the remote-presence
/// check itself fail with a genuine `opendal` error -- not a graceful
/// per-object skip -- so the obligation never reaches a terminal outcome.
#[test]
fn push_fatal_presence_check_error_does_not_advance_the_pushing_position() {
    common::enter_remote_runtime!();
    let tmp = test_repo();
    let repo = ::test_support::repository(tmp.path());

    let not_a_dir = tmp.path().join("not-a-directory");
    std::fs::write(&not_a_dir, b"not a directory").unwrap();
    remote_add_with_default(
        &repo,
        "origin",
        test_support_git::file_remote_url(&not_a_dir),
    )
    .unwrap();

    std::fs::write(tmp.path().join("a.bin"), b"payload").unwrap();
    add(&repo, &[PathBuf::from("a.bin")], &NoopProgress).unwrap();

    let progress = RecordingProgress::new();
    push(&repo, None, None, &progress).unwrap_err();

    let task = progress.only(ProgressOperation::Pushing);
    assert_eq!(
        task.position, 0,
        "the sole obligation aborted on a fatal error before reaching a \
         terminal outcome and must not be counted as processed"
    );
}

#[test]
fn push_skips_corrupt_cached_objects_with_a_distinct_message() {
    common::enter_remote_runtime!();
    let tmp = test_repo();
    let repo = ::test_support::repository(tmp.path());
    std::fs::write(tmp.path().join("big.bin"), b"payload").unwrap();
    add(&repo, &[PathBuf::from("big.bin")], &NoopProgress).unwrap();

    let oid = gat_io::LockStore::load_repository(&layout(tmp.path()))
        .unwrap()
        .entries[0]
        .oid;
    let cache_root = cache_root(&repo);
    let path = cache_root.object_path_for_test(&oid);
    cache_root.make_object_writable_for_test(&oid).unwrap();
    std::fs::write(&path, b"corrupted bytes").unwrap();

    let remote_dir = tempfile::tempdir().unwrap();
    let url = test_support_git::file_remote_url(remote_dir.path());
    remote_add_with_default(&repo, "origin", url).unwrap();

    let progress = RecordingProgress::new();
    let outcome = push(&repo, None, None, &progress).unwrap();
    assert_eq!(outcome.total, 1);
    assert_eq!(outcome.skipped.len(), 1);
    assert_eq!(
        outcome.skipped[0].reason,
        gat_command::PushSkipReason::CacheCorrupt { oid }
    );
    // A corrupt-cache obligation still reaches a terminal outcome
    // (skipped) and must advance the `Pushing` position exactly once.
    let task = progress.only(ProgressOperation::Pushing);
    assert_eq!(
        task.position, 1,
        "a skipped-corrupt obligation must still be counted as processed"
    );
}

/// The representative keeps the first path and route, but the same remote
/// copy can be published through any eligible path, in either walk order.
#[test]
fn shared_remote_copies_can_be_pushed_via_non_mount_paths() {
    common::enter_remote_runtime!();
    let tmp = test_repo();
    let repo = ::test_support::repository(tmp.path());
    std::fs::create_dir(tmp.path().join("vendor")).unwrap();
    let files = [
        ("a.bin", "root-first"),
        ("vendor/a.bin", "root-first"),
        ("vendor/z.bin", "mount-first"),
        // This sibling shares the mount's text prefix, but not its directory.
        ("vendor0.bin", "mount-first"),
    ];
    for (path, content) in files {
        std::fs::write(tmp.path().join(path), content).unwrap();
    }
    add(
        &repo,
        &files.map(|(path, _)| PathBuf::from(path)),
        &NoopProgress,
    )
    .unwrap();
    commit_all(tmp.path(), "shared objects");
    let remote = tempfile::tempdir().unwrap();
    remote_add_with_default(
        &repo,
        "origin",
        test_support_git::file_remote_url(remote.path()),
    )
    .unwrap();
    let mut cfg = repo.load_config().unwrap();
    cfg.mounts
        .by_name
        .insert("models".into(), mount_config("vendor"));
    cfg.routes.by_name.insert(
        "models".into(),
        RouteConfig {
            path: gp("vendor"),
            remote: "origin".into(),
        },
    );
    repo.write_config_fixture(&cfg).unwrap();

    for history in [None, Some(rev_history_selection("HEAD"))] {
        let before = gat_engine::test_support::transfer_admissions();
        let progress = RecordingProgress::new();
        let (unit, position) = if history.is_some() {
            (gat_core::progress::ProgressUnit::Entries, 2)
        } else {
            (gat_core::progress::ProgressUnit::Files, 4)
        };
        let status = gat_command::remote_status(
            &repo,
            gat_command::TransferRequest {
                history,
                ..Default::default()
            },
            &progress,
        )
        .unwrap();
        let task = progress.only(ProgressOperation::RemoteStatus);
        assert_eq!((task.unit, task.position), (Some(unit), position));
        assert_eq!(gat_engine::test_support::transfer_admissions() - before, 2);
        assert_eq!(status.checked, 2);
        assert_eq!(status.missing.len(), 2);
        assert_eq!(status.missing[0].representative_path, "a.bin");
        assert_eq!(status.missing[0].route, None);
        assert_eq!(status.missing[1].representative_path, "vendor/z.bin");
        assert_eq!(status.missing[1].route, Some("models".into()));
        assert!(status.missing.iter().all(|copy| !copy.requires_mount_scope));
    }

    let outcome = push_with_history(
        &repo,
        &Selection::root(),
        None,
        &rev_history_selection("HEAD"),
        &NoopProgress,
    )
    .unwrap();
    assert_eq!(outcome.destinations["origin"].uploaded, 2);
    assert_eq!(outcome.excluded_mounts.len(), 1);
    assert_eq!(outcome.excluded_mounts["models"].entries, 2);
    assert!(outcome.skipped.is_empty());
}

#[test]
fn broad_push_skips_mount_owned_paths_but_explicit_mount_root_push_is_allowed() {
    common::enter_remote_runtime!();
    let tmp = test_repo();
    let repo = ::test_support::repository(tmp.path());

    std::fs::create_dir_all(tmp.path().join("vendor/models")).unwrap();
    std::fs::write(tmp.path().join("root.bin"), b"shared-bytes").unwrap();
    std::fs::write(tmp.path().join("vendor/models/model.bin"), b"shared-bytes").unwrap();
    add(
        &repo,
        &[
            PathBuf::from("root.bin"),
            PathBuf::from("vendor/models/model.bin"),
        ],
        &NoopProgress,
    )
    .unwrap();
    let oid = gat_io::LockStore::load_repository(&layout(tmp.path()))
        .unwrap()
        .entries[0]
        .oid;

    let origin_dir = tempfile::tempdir().unwrap();
    let backup_dir = tempfile::tempdir().unwrap();
    remote_add_with_default(
        &repo,
        "origin",
        test_support_git::file_remote_url(origin_dir.path()),
    )
    .unwrap();
    remote_add_with_default(
        &repo,
        "backup",
        test_support_git::file_remote_url(backup_dir.path()),
    )
    .unwrap();
    let mut cfg = repo.load_config().unwrap();
    cfg.mounts.by_name.insert(
        gat_core::name::MountName::from_string("models".to_string()),
        mount_config("vendor/models"),
    );
    cfg.routes.by_name.insert(
        gat_core::name::RouteName::from_string("vendor/models".to_string()),
        RouteConfig {
            path: gp("vendor/models"),
            remote: gat_core::name::RemoteName::from_string("backup".to_string()),
        },
    );
    repo.write_config_fixture(&cfg).unwrap();

    let status = gat_command::remote_status(
        &repo,
        gat_command::TransferRequest::default(),
        &NoopProgress,
    )
    .unwrap();
    assert_eq!(status.checked, 2);
    assert_eq!(status.missing.len(), 2);
    assert!(!status.missing[0].requires_mount_scope);
    assert!(status.missing[1].requires_mount_scope);
    let broad = push(&repo, None, None, &NoopProgress).unwrap();
    assert_eq!(broad.total, 1);
    assert!(broad.skipped.is_empty());
    assert_eq!(broad.excluded_mounts.len(), 1);
    assert_eq!(
        broad.excluded_mounts["models"],
        gat_command::MountExclusion {
            target: gp("vendor/models"),
            entries: 1,
        }
    );
    assert!(
        origin_dir
            .path()
            .join(storage::object_key_oid(&oid))
            .exists(),
        "the root-owned duplicate oid should still be pushed"
    );
    assert!(
        !backup_dir
            .path()
            .join(storage::object_key_oid(&oid))
            .exists(),
        "the mount-owned path should be skipped by the broad push"
    );

    // With no configured path, this include is relative to the repository root,
    // not explicit scope intent that permits publishing mount-owned objects.
    cfg.selections.default = Some("runtime".into());
    cfg.selections
        .by_name
        .entry("runtime".into())
        .or_default()
        .include = vec![gat_core::globs::GatGlobPattern::parse("vendor/models/**").unwrap()];
    repo.write_config_fixture(&cfg).unwrap();
    let configured = gat_command::push(
        &repo,
        gat_command::TransferRequest::default(),
        &NoopProgress,
    )
    .unwrap();
    assert_eq!(configured.total, 0);
    assert!(configured.skipped.is_empty());
    assert_eq!(configured.excluded_mounts, broad.excluded_mounts);
    assert!(
        !backup_dir
            .path()
            .join(storage::object_key_oid(&oid))
            .exists()
    );

    let selection = scoped_selection(Path::new("vendor/models"));
    for (scope, requires_mount_scope) in [
        (gat_command::RequestedSelection::Configured, true),
        (selection.clone().into(), false),
    ] {
        let status = gat_command::remote_status(
            &repo,
            gat_command::TransferRequest {
                selection: scope,
                ..Default::default()
            },
            &NoopProgress,
        )
        .unwrap();
        assert_eq!(status.missing.len(), 1);
        assert_eq!(status.missing[0].requires_mount_scope, requires_mount_scope);
    }
    let explicit = push(&repo, Some(&selection), None, &NoopProgress).unwrap();
    assert_eq!(explicit.total, 1);
    assert!(explicit.skipped.is_empty());
    assert!(explicit.excluded_mounts.is_empty());
    assert!(
        backup_dir
            .path()
            .join(storage::object_key_oid(&oid))
            .exists(),
        "an explicit mount-root selection should be allowed to seed its routed remote"
    );
}

#[test]
fn push_uploads_files_added_but_not_yet_git_added_or_committed() {
    common::enter_remote_runtime!();
    let tmp = test_repo();
    let repo = ::test_support::repository(tmp.path());
    std::fs::write(tmp.path().join("big.bin"), b"payload").unwrap();
    add(&repo, &[PathBuf::from("big.bin")], &NoopProgress).unwrap();
    // deliberately no `git add`/commit of gat.lock: push always uses
    // the on-disk (unstaged) lock, so `gat add` alone is enough.

    let remote_dir = tempfile::tempdir().unwrap();
    let url = test_support_git::file_remote_url(remote_dir.path());
    remote_add_with_default(&repo, "origin", url).unwrap();

    push(&repo, None, None, &NoopProgress).unwrap();
    assert!(
        std::fs::read_dir(remote_dir.path())
            .unwrap()
            .next()
            .is_some(),
        "the object added but not yet git added/committed should still be pushed"
    );
}

#[test]
fn push_uses_verified_cache_state_without_rehashing_when_remote_is_missing() {
    common::enter_remote_runtime!(rt);
    let tmp = test_repo();
    let repo = ::test_support::repository(tmp.path());
    assert!(!cache_path(&repo).exists());
    std::fs::write(tmp.path().join("big.bin"), b"payload").unwrap();
    add(&repo, &[PathBuf::from("big.bin")], &NoopProgress).unwrap();
    assert!(cache_path(&repo).join("cache.sqlite3").is_file());

    let remote_dir = tempfile::tempdir().unwrap();
    let url = test_support_git::file_remote_url(remote_dir.path());
    remote_add_with_default(&repo, "origin", url).unwrap();
    let handle = rt.handle().clone();
    let (outcome, hashes) = with_exclusive_hash_file_call_count(|| {
        let _enter = handle.enter();
        let outcome = push(&repo, None, None, &NoopProgress).unwrap();
        (outcome, hash_file_call_count())
    });
    assert_eq!(outcome.total, 1);
    assert!(outcome.skipped.is_empty());
    assert_eq!(hashes, 0, "the first push must reuse the first add's proof");

    let oid = gat_io::LockStore::load_repository(&layout(tmp.path()))
        .unwrap()
        .entries[0]
        .oid;
    std::fs::remove_file(remote_dir.path().join(storage::object_key_oid(&oid))).unwrap();
    // The first add established a persisted cache proof. Removing only the
    // remote object makes this second push need the local bytes again while
    // proving it can reuse that verification across operation boundaries.
    let (outcome, hashes) = with_exclusive_hash_file_call_count(|| {
        let _enter = handle.enter();
        let outcome = push(&repo, None, None, &NoopProgress).unwrap();
        (outcome, hash_file_call_count())
    });
    assert_eq!(outcome.total, 1);
    assert!(outcome.skipped.is_empty());
    assert_eq!(hashes, 0);
}

#[test]
fn push_batches_cache_proof_work_for_remote_missing_objects() {
    use gat_engine::ExecutionLimits;
    use gat_io::cache_proof_test_support as test_support;

    common::enter_remote_runtime!();
    let tmp = test_repo();
    let repo = ::test_support::repository(tmp.path());
    let count = 96;
    let mut paths = Vec::with_capacity(count);
    for index in 0..count {
        let path = format!("object-{index:03}.bin");
        std::fs::write(tmp.path().join(&path), format!("payload-{index}")).unwrap();
        paths.push(PathBuf::from(path));
    }
    add(&repo, &paths, &NoopProgress).unwrap();

    let remote_dir = tempfile::tempdir().unwrap();
    remote_add_with_default(
        &repo,
        "origin",
        test_support_git::file_remote_url(remote_dir.path()),
    )
    .unwrap();
    let _ = std::fs::remove_file(cache_path(&repo).join("cache.sqlite3"));

    let before = test_support::snapshot();
    let limits = ExecutionLimits::for_test(count, 4096, count, count);
    let operation = DesiredOperation::acquire_with_limits(&repo, &NoopProgress, limits).unwrap();
    let outcome = push_selected(operation, None, &NoopProgress).unwrap();
    let after = test_support::snapshot();

    assert_eq!(outcome.total, count);
    assert!(outcome.skipped.is_empty());
    assert!(
        after.proof_lookup_requests - before.proof_lookup_requests < count,
        "publish must prepare set-based verification batches, not one proof lookup per OID"
    );
    assert!(
        after.proof_mutation_transactions - before.proof_mutation_transactions < count,
        "publish must commit proof deltas in batches, not one transaction per OID"
    );
}

#[test]
fn push_uploads_one_oid_to_two_routed_remotes_and_hashes_it_once() {
    use gat_io::cache_proof_test_support as test_support;

    common::enter_remote_runtime!(rt);
    let tmp = test_repo();
    let repo = ::test_support::repository(tmp.path());

    std::fs::write(tmp.path().join("a.bin"), b"shared-bytes").unwrap();
    std::fs::write(tmp.path().join("b.bin"), b"shared-bytes").unwrap();
    add(
        &repo,
        &[PathBuf::from("a.bin"), PathBuf::from("b.bin")],
        &NoopProgress,
    )
    .unwrap();
    let oid = gat_io::LockStore::load_repository(&layout(tmp.path()))
        .unwrap()
        .entries[0]
        .oid;

    let origin_dir = tempfile::tempdir().unwrap();
    let backup_dir = tempfile::tempdir().unwrap();
    remote_add_with_default(
        &repo,
        "origin",
        test_support_git::file_remote_url(origin_dir.path()),
    )
    .unwrap();
    remote_add_with_default(
        &repo,
        "backup",
        test_support_git::file_remote_url(backup_dir.path()),
    )
    .unwrap();
    let mut cfg = repo.load_config().unwrap();
    cfg.routes.by_name.insert(
        gat_core::name::RouteName::from_string("b.bin".to_string()),
        RouteConfig {
            path: gp("b.bin"),
            remote: gat_core::name::RemoteName::from_string("backup".to_string()),
        },
    );
    repo.write_config_fixture(&cfg).unwrap();

    let _ = std::fs::remove_file(cache_path(&repo).join("cache.sqlite3"));
    let handle = rt.handle().clone();
    let (outcome, fs_verifications) = with_exclusive_hash_file_call_count(|| {
        let _enter = handle.enter();
        let before = test_support::snapshot();
        let outcome = push(&repo, None, None, &NoopProgress).unwrap();
        let after = test_support::snapshot();
        (outcome, after.fs_verifications - before.fs_verifications)
    });
    assert_eq!(outcome.total, 1);
    assert!(outcome.skipped.is_empty());
    assert_eq!(fs_verifications, 1);
    assert!(
        origin_dir
            .path()
            .join(storage::object_key_oid(&oid))
            .exists()
    );
    assert!(
        backup_dir
            .path()
            .join(storage::object_key_oid(&oid))
            .exists()
    );
}

/// Four paths, two obligations and one unique object.
#[test]
fn push_credits_every_path_once_across_duplicate_routes() {
    common::enter_remote_runtime!();
    let tmp = test_repo();
    let repo = ::test_support::repository(tmp.path());

    // Both destinations recur after the same OID has reached the other one.
    let paths = ["a.bin", "b.bin", "c.bin", "d.bin"].map(PathBuf::from);
    for path in &paths {
        std::fs::write(tmp.path().join(path), b"shared-bytes").unwrap();
    }
    add(&repo, &paths, &NoopProgress).unwrap();

    let origin_dir = tempfile::tempdir().unwrap();
    let backup_dir = tempfile::tempdir().unwrap();
    remote_add_with_default(
        &repo,
        "origin",
        test_support_git::file_remote_url(origin_dir.path()),
    )
    .unwrap();
    remote_add_with_default(
        &repo,
        "backup",
        test_support_git::file_remote_url(backup_dir.path()),
    )
    .unwrap();
    let mut cfg = repo.load_config().unwrap();
    for path in ["b.bin", "d.bin"] {
        cfg.routes.by_name.insert(
            path.into(),
            RouteConfig {
                path: gp(path),
                remote: "backup".into(),
            },
        );
    }
    repo.write_config_fixture(&cfg).unwrap();

    let progress = RecordingProgress::new();
    let outcome = push(&repo, None, None, &progress).unwrap();

    assert_eq!(outcome.total, 1, "one unique object");
    assert!(outcome.is_complete());
    assert_eq!(outcome.destinations.len(), 2);
    for name in ["origin", "backup"] {
        assert_eq!(
            outcome.destinations[name],
            gat_command::PushCounts {
                uploaded: 1,
                ..Default::default()
            }
        );
    }
    let repeat = push(&repo, None, None, &NoopProgress).unwrap();
    assert_eq!(repeat.destinations.len(), 2);
    for counts in repeat.destinations.values() {
        assert_eq!(
            *counts,
            gat_command::PushCounts {
                already_present: 1,
                ..Default::default()
            }
        );
    }
    let task = progress.only(ProgressOperation::Pushing);
    assert_eq!(task.unit, Some(gat_core::progress::ProgressUnit::Files));
    assert_eq!(task.position, 4);
}

/// Push must only open a remote operator for
/// a configured remote that at least one selected object actually routes
/// to -- a third configured remote with no route/default obligation
/// pointing at it must never be initialized, exactly like repair's
/// analogous laziness guarantee
/// ([`repair_corrupted_opens_the_shared_remote_once_for_several_distinct_oids_and_never_opens_an_unused_remote`]).
#[test]
fn push_never_opens_a_configured_remote_that_no_object_routes_to() {
    common::enter_remote_runtime!();
    let tmp = test_repo();
    let repo = ::test_support::repository(tmp.path());

    std::fs::write(tmp.path().join("a.bin"), b"payload").unwrap();
    add(&repo, &[PathBuf::from("a.bin")], &NoopProgress).unwrap();

    let origin_dir = tempfile::tempdir().unwrap();
    let unused_dir = tempfile::tempdir().unwrap();
    remote_add_with_default(
        &repo,
        "origin",
        test_support_git::file_remote_url(origin_dir.path()),
    )
    .unwrap();
    remote_add_with_default(
        &repo,
        "unused",
        test_support_git::file_remote_url(unused_dir.path()),
    )
    .unwrap();

    let origin_opens_before = gat_engine::test_support::remote_open_count_for("origin");
    let unused_opens_before = gat_engine::test_support::remote_open_count_for("unused");

    push(&repo, None, None, &NoopProgress).unwrap();

    assert_eq!(
        gat_engine::test_support::remote_open_count_for("origin") - origin_opens_before,
        1,
        "the default `origin` remote must be opened exactly once for the one pushed object"
    );
    assert_eq!(
        gat_engine::test_support::remote_open_count_for("unused") - unused_opens_before,
        0,
        "a configured remote with no routed/default obligation must never be opened"
    );
}

#[test]
fn push_does_not_verify_local_bytes_when_remote_already_has_the_oid() {
    common::enter_remote_runtime!();
    let tmp = test_repo();
    let repo = ::test_support::repository(tmp.path());
    std::fs::write(tmp.path().join("big.bin"), b"payload").unwrap();
    add(&repo, &[PathBuf::from("big.bin")], &NoopProgress).unwrap();

    let remote_dir = tempfile::tempdir().unwrap();
    let url = test_support_git::file_remote_url(remote_dir.path());
    remote_add_with_default(&repo, "origin", url).unwrap();
    push(&repo, None, None, &NoopProgress).unwrap();

    let oid = gat_io::LockStore::load_repository(&layout(tmp.path()))
        .unwrap()
        .entries[0]
        .oid;
    let cache_root = cache_root(&repo);
    let path = cache_root.object_path_for_test(&oid);
    cache_root.make_object_writable_for_test(&oid).unwrap();
    std::fs::write(&path, b"corrupted bytes").unwrap();

    let outcome = push(&repo, None, None, &NoopProgress).unwrap();
    assert_eq!(outcome.total, 1);
    assert!(
        outcome.skipped.is_empty(),
        "verifying the corrupted local bytes would have skipped the object as corrupt"
    );
    assert_eq!(
        std::fs::read(remote_dir.path().join(storage::object_key_oid(&oid))).unwrap(),
        b"payload"
    );
}

/// The all-remote-present fast path: when every selected oid is already
/// on the remote, `push` uploads nothing and must therefore open no
/// ordinary proof DB and hash no local bytes merely to "verify" objects
/// it won't send. Asserted structurally via the cache proof
/// instrumentation, not wall-clock timing.
#[test]
fn push_with_everything_already_remote_opens_no_proof_db_and_hashes_nothing() {
    use gat_io::cache_proof_test_support as test_support;

    common::enter_remote_runtime!(rt);
    let tmp = test_repo();
    let repo = ::test_support::repository(tmp.path());
    std::fs::write(tmp.path().join("big.bin"), b"payload").unwrap();
    add(&repo, &[PathBuf::from("big.bin")], &NoopProgress).unwrap();

    let remote_dir = tempfile::tempdir().unwrap();
    let url = test_support_git::file_remote_url(remote_dir.path());
    remote_add_with_default(&repo, "origin", url).unwrap();
    let handle = rt.handle().clone();
    // Prime the remote so the second push sees everything present.
    push(&repo, None, None, &NoopProgress).unwrap();

    let (opens, hashes) = with_exclusive_hash_file_call_count(|| {
        let _enter = handle.enter();
        let before = test_support::snapshot();
        push(&repo, None, None, &NoopProgress).unwrap();
        let after = test_support::snapshot();
        (
            after.cache_db_opens - before.cache_db_opens,
            hash_file_call_count(),
        )
    });
    assert_eq!(opens, 0, "all-remote-present push must open no proof DB");
    assert_eq!(hashes, 0, "all-remote-present push must not hash");
}

#[test]
fn push_uploads_the_latest_unstaged_content_even_after_staging_older_content() {
    common::enter_remote_runtime!();
    let tmp = test_repo();
    let repo = ::test_support::repository(tmp.path());
    std::fs::write(tmp.path().join("a.bin"), b"a-content").unwrap();
    add(&repo, &[PathBuf::from("a.bin")], &NoopProgress).unwrap();
    stage_all(tmp.path()); // a.bin staged

    // Re-`gat add` with new content after staging: gat.lock on disk now
    // has a newer oid for a.bin than what's staged.
    std::fs::write(tmp.path().join("a.bin"), b"a-content-v2").unwrap();
    add(&repo, &[PathBuf::from("a.bin")], &NoopProgress).unwrap();
    let newest_oid = gat_io::LockStore::load_repository(&layout(tmp.path()))
        .unwrap()
        .entries[0]
        .oid;

    let remote_dir = tempfile::tempdir().unwrap();
    let url = test_support_git::file_remote_url(remote_dir.path());
    remote_add_with_default(&repo, "origin", url).unwrap();

    push(&repo, None, None, &NoopProgress).unwrap();
    let uploaded = remote_dir.path().join(storage::object_key_oid(&newest_oid));
    assert!(
        uploaded.exists(),
        "the newest unstaged content should have been pushed, not the older staged one"
    );
}

#[test]
fn historical_push_selects_the_old_object_not_current_state() {
    common::enter_remote_runtime!();
    let tmp = test_repo();
    let repo = ::test_support::repository(tmp.path());

    std::fs::write(tmp.path().join("a.bin"), b"version-a").unwrap();
    add(&repo, &[PathBuf::from("a.bin")], &NoopProgress).unwrap();
    commit_all(tmp.path(), "version a");
    let oid_a = gat_io::LockStore::load_repository(&layout(tmp.path()))
        .unwrap()
        .entries[0]
        .oid;

    std::fs::write(tmp.path().join("a.bin"), b"version-b-longer").unwrap();
    add(&repo, &[PathBuf::from("a.bin")], &NoopProgress).unwrap();
    commit_all(tmp.path(), "version b");
    let oid_b = gat_io::LockStore::load_repository(&layout(tmp.path()))
        .unwrap()
        .entries[0]
        .oid;
    assert_ne!(oid_a, oid_b);

    let remote_dir = tempfile::tempdir().unwrap();
    let url = test_support_git::file_remote_url(remote_dir.path());
    remote_add_with_default(&repo, "origin", url).unwrap();

    let selection = HistorySelection::new(
        vec![HistoryRoot::Revision("HEAD~1".to_string().into())],
        HistoryTraversal::Ancestors { per_root: None },
    );
    let outcome =
        push_with_history(&repo, &Selection::root(), None, &selection, &NoopProgress).unwrap();
    assert_eq!(outcome.total, 1);
    assert!(outcome.skipped.is_empty());

    assert!(
        remote_dir
            .path()
            .join(storage::object_key_oid(&oid_a))
            .exists(),
        "the historically selected (older) object should be on the remote"
    );
    assert!(
        !remote_dir
            .path()
            .join(storage::object_key_oid(&oid_b))
            .exists(),
        "current state should not be pushed by an explicit historical selection"
    );
}

#[test]
fn shared_content_credits_files_only_after_the_object_is_available() {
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
    // Include a reference after the first scheduling window has retired.
    let files = u64::try_from(ExecutionLimits::default().transfer.in_flight.get()).unwrap() + 1;
    for n in 0..files {
        std::fs::write(tmp.path().join(format!("{n:04}.bin")), b"one object").unwrap();
    }
    add(&repo, &[PathBuf::from("*.bin")], &NoopProgress).unwrap();
    std::fs::remove_dir_all(cache_path(&repo)).unwrap();

    let check = |progress: &RecordingProgress, operation, position| {
        let task = progress.only(operation);
        assert_eq!(task.unit, Some(gat_core::progress::ProgressUnit::Files));
        assert_eq!(task.position, position);
        assert_eq!(progress.max_active_tasks(), 1);
    };
    let progress = RecordingProgress::new();
    assert!(fetch_current(&repo, &Selection::root(), None, &progress).is_err());
    check(&progress, ProgressOperation::Fetching, 0);

    let progress = RecordingProgress::new();
    let restored = pull_current(&repo, Selection::root(), None, &progress).unwrap();
    assert_eq!(restored.changes().recovered, 1);
    assert_eq!(restored.fetched, 0);
    check(&progress, ProgressOperation::Pulling, files);

    let progress = RecordingProgress::new();
    let status =
        gat_command::remote_status(&repo, gat_command::TransferRequest::default(), &progress)
            .unwrap();
    assert_eq!(status.checked, 1);
    assert_eq!(status.missing.len(), 1);
    check(&progress, ProgressOperation::RemoteStatus, files);

    let progress = RecordingProgress::new();
    let published = push(&repo, None, None, &progress).unwrap();
    assert_eq!(published.destinations["origin"].uploaded, 1);
    check(&progress, ProgressOperation::Pushing, files);

    std::fs::remove_dir_all(cache_path(&repo)).unwrap();
    for expected in [1, 0] {
        let progress = RecordingProgress::new();
        let result = fetch_current(&repo, &Selection::root(), None, &progress).unwrap();
        assert_eq!(result.fetched, expected);
        check(&progress, ProgressOperation::Fetching, files);
    }
}

#[test]
fn duplicate_oids_are_pushed_only_once() {
    common::enter_remote_runtime!();
    let tmp = test_repo();
    let repo = ::test_support::repository(tmp.path());

    std::fs::write(tmp.path().join("a.bin"), b"same-bytes").unwrap();
    std::fs::write(tmp.path().join("b.bin"), b"same-bytes").unwrap();
    add(
        &repo,
        &[PathBuf::from("a.bin"), PathBuf::from("b.bin")],
        &NoopProgress,
    )
    .unwrap();

    let remote_dir = tempfile::tempdir().unwrap();
    let url = test_support_git::file_remote_url(remote_dir.path());
    remote_add_with_default(&repo, "origin", url).unwrap();

    let outcome = push(&repo, None, None, &NoopProgress).unwrap();
    assert_eq!(outcome.total, 1);
    assert!(outcome.skipped.is_empty());
}

#[test]
fn historical_fetch_selects_the_old_object_not_current_state() {
    common::enter_remote_runtime!();
    let tmp = test_repo();
    let repo = ::test_support::repository(tmp.path());

    std::fs::write(tmp.path().join("a.bin"), b"version-a").unwrap();
    add(&repo, &[PathBuf::from("a.bin")], &NoopProgress).unwrap();
    commit_all(tmp.path(), "version a");
    let oid_a = gat_io::LockStore::load_repository(&layout(tmp.path()))
        .unwrap()
        .entries[0]
        .oid;

    let remote_dir = tempfile::tempdir().unwrap();
    let url = test_support_git::file_remote_url(remote_dir.path());
    remote_add_with_default(&repo, "origin", url).unwrap();
    // Push once per commit, since push always uploads whatever's
    // currently the desired content, so the remote ends up with both.
    push(&repo, None, None, &NoopProgress).unwrap();

    std::fs::write(tmp.path().join("a.bin"), b"version-b-longer").unwrap();
    add(&repo, &[PathBuf::from("a.bin")], &NoopProgress).unwrap();
    commit_all(tmp.path(), "version b");
    let oid_b = gat_io::LockStore::load_repository(&layout(tmp.path()))
        .unwrap()
        .entries[0]
        .oid;
    push(&repo, None, None, &NoopProgress).unwrap();

    std::fs::remove_dir_all(cache_path(&repo)).unwrap();

    let selection = HistorySelection::new(
        vec![HistoryRoot::Revision("HEAD~1".to_string().into())],
        HistoryTraversal::Ancestors { per_root: None },
    );
    let outcome =
        fetch_history(&repo, &Selection::root(), None, &selection, &NoopProgress).unwrap();
    assert_eq!(outcome.fetched, 1);
    assert!(!outcome.shallow);
    assert!(cache_root(&repo).presence().contains(&oid_a));
    assert!(!cache_root(&repo).presence().contains(&oid_b));
}

#[test]
fn fetch_uses_the_first_selected_paths_route_for_duplicate_oids() {
    common::enter_remote_runtime!();
    let tmp = test_repo();
    let repo = ::test_support::repository(tmp.path());

    std::fs::write(tmp.path().join("a.bin"), b"shared-bytes").unwrap();
    std::fs::write(tmp.path().join("b.bin"), b"shared-bytes").unwrap();
    add(
        &repo,
        &[PathBuf::from("a.bin"), PathBuf::from("b.bin")],
        &NoopProgress,
    )
    .unwrap();
    let oid = gat_io::LockStore::load_repository(&layout(tmp.path()))
        .unwrap()
        .entries[0]
        .oid;

    let origin_dir = tempfile::tempdir().unwrap();
    let backup_dir = tempfile::tempdir().unwrap();
    remote_add_with_default(
        &repo,
        "origin",
        test_support_git::file_remote_url(origin_dir.path()),
    )
    .unwrap();
    remote_add_with_default(
        &repo,
        "backup",
        test_support_git::file_remote_url(backup_dir.path()),
    )
    .unwrap();
    let mut cfg = repo.load_config().unwrap();
    cfg.routes.by_name.insert(
        gat_core::name::RouteName::from_string("b.bin".to_string()),
        RouteConfig {
            path: gp("b.bin"),
            remote: gat_core::name::RemoteName::from_string("backup".to_string()),
        },
    );
    repo.write_config_fixture(&cfg).unwrap();

    let origin = RemoteName::from_string("origin".to_string());
    push(&repo, None, Some(&origin), &NoopProgress).unwrap();

    std::fs::remove_dir_all(cache_path(&repo)).unwrap();
    let outcome = fetch_current(&repo, &Selection::root(), None, &NoopProgress).unwrap();
    assert_eq!(outcome.fetched, 1);
    assert!(cache_root(&repo).presence().contains(&oid));
    assert!(
        !backup_dir
            .path()
            .join(storage::object_key_oid(&oid))
            .exists(),
        "the later routed path must not trigger a second remote fetch or fallback"
    );
}

#[test]
fn fetch_does_not_fall_back_to_a_later_paths_remote_when_the_first_route_is_missing() {
    common::enter_remote_runtime!();
    let tmp = test_repo();
    let repo = ::test_support::repository(tmp.path());

    std::fs::write(tmp.path().join("a.bin"), b"shared-bytes").unwrap();
    std::fs::write(tmp.path().join("b.bin"), b"shared-bytes").unwrap();
    add(
        &repo,
        &[PathBuf::from("a.bin"), PathBuf::from("b.bin")],
        &NoopProgress,
    )
    .unwrap();

    let origin_dir = tempfile::tempdir().unwrap();
    let backup_dir = tempfile::tempdir().unwrap();
    remote_add_with_default(
        &repo,
        "origin",
        test_support_git::file_remote_url(origin_dir.path()),
    )
    .unwrap();
    remote_add_with_default(
        &repo,
        "backup",
        test_support_git::file_remote_url(backup_dir.path()),
    )
    .unwrap();
    let mut cfg = repo.load_config().unwrap();
    cfg.routes.by_name.insert(
        gat_core::name::RouteName::from_string("a.bin".to_string()),
        RouteConfig {
            path: gp("a.bin"),
            remote: gat_core::name::RemoteName::from_string("backup".to_string()),
        },
    );
    repo.write_config_fixture(&cfg).unwrap();

    let origin = RemoteName::from_string("origin".to_string());
    push(&repo, None, Some(&origin), &NoopProgress).unwrap();

    std::fs::remove_dir_all(cache_path(&repo)).unwrap();
    let err = fetch_current(&repo, &Selection::root(), None, &NoopProgress).unwrap_err();
    let message = format!("{err:#}");
    assert!(message.contains("remote `backup` via route `a.bin`"));
    assert!(message.contains("selected by `a.bin`"));
}

#[test]
fn fetch_leaves_a_corrupt_local_object_in_place_until_the_download_is_verified() {
    common::enter_remote_runtime!();
    let tmp = test_repo();
    let repo = ::test_support::repository(tmp.path());
    std::fs::write(tmp.path().join("big.bin"), b"payload").unwrap();
    add(&repo, &[PathBuf::from("big.bin")], &NoopProgress).unwrap();

    let oid = gat_io::LockStore::load_repository(&layout(tmp.path()))
        .unwrap()
        .entries[0]
        .oid;
    let cache_root = cache_root(&repo);
    let path = cache_root.object_path_for_test(&oid);
    cache_root.make_object_writable_for_test(&oid).unwrap();
    std::fs::write(&path, b"corrupt-old!").unwrap();

    let remote_dir = tempfile::tempdir().unwrap();
    let key = storage::object_key_oid(&oid);
    let remote_path = remote_dir.path().join(&key);
    std::fs::create_dir_all(remote_path.parent().unwrap()).unwrap();
    std::fs::write(&remote_path, b"wrong-remote-bytes").unwrap();
    let url = test_support_git::file_remote_url(remote_dir.path());
    remote_add_with_default(&repo, "origin", url).unwrap();

    let err = fetch_current(&repo, &Selection::root(), None, &NoopProgress).unwrap_err();
    assert!(matches!(
        err,
        gat_command::FetchError::Download(gat_engine::ReceiveError::HashMismatch { .. })
    ));
    assert_eq!(std::fs::read(&path).unwrap(), b"corrupt-old!");
}

#[test]
fn pull_fetches_mount_owned_paths_from_their_routed_remote() {
    common::enter_remote_runtime!();
    let tmp = test_repo();
    let repo = ::test_support::repository(tmp.path());

    std::fs::create_dir_all(tmp.path().join("vendor/models")).unwrap();
    std::fs::write(tmp.path().join("vendor/models/model.bin"), b"payload").unwrap();
    add(
        &repo,
        &[PathBuf::from("vendor/models/model.bin")],
        &NoopProgress,
    )
    .unwrap();
    commit_all(tmp.path(), "add mount-owned file");

    let origin_dir = tempfile::tempdir().unwrap();
    let backup_dir = tempfile::tempdir().unwrap();
    remote_add_with_default(
        &repo,
        "origin",
        test_support_git::file_remote_url(origin_dir.path()),
    )
    .unwrap();
    remote_add_with_default(
        &repo,
        "backup",
        test_support_git::file_remote_url(backup_dir.path()),
    )
    .unwrap();
    let mut cfg = repo.load_config().unwrap();
    cfg.mounts.by_name.insert(
        gat_core::name::MountName::from_string("models".to_string()),
        mount_config("vendor/models"),
    );
    cfg.routes.by_name.insert(
        gat_core::name::RouteName::from_string("vendor/models".to_string()),
        RouteConfig {
            path: gp("vendor/models"),
            remote: gat_core::name::RemoteName::from_string("backup".to_string()),
        },
    );
    cfg.sync.trust_state = Some(false);
    repo.write_config_fixture(&cfg).unwrap();

    let selection = scoped_selection(Path::new("vendor/models"));
    push(&repo, Some(&selection), None, &NoopProgress).unwrap();

    std::fs::remove_file(tmp.path().join("vendor/models/model.bin")).unwrap();
    std::fs::remove_dir_all(cache_path(&repo)).unwrap();
    pull_current(&repo, Selection::root(), None, &NoopProgress).unwrap();
    assert_eq!(
        std::fs::read(tmp.path().join("vendor/models/model.bin")).unwrap(),
        b"payload"
    );
}

#[test]
fn history_aware_pull_still_materializes_current_desired_state() {
    common::enter_remote_runtime!();
    let tmp = test_repo();
    let repo = ::test_support::repository(tmp.path());

    std::fs::write(tmp.path().join("a.bin"), b"version-a").unwrap();
    add(&repo, &[PathBuf::from("a.bin")], &NoopProgress).unwrap();
    commit_all(tmp.path(), "version a");
    let oid_a = gat_io::LockStore::load_repository(&layout(tmp.path()))
        .unwrap()
        .entries[0]
        .oid;

    let remote_dir = tempfile::tempdir().unwrap();
    let url = test_support_git::file_remote_url(remote_dir.path());
    remote_add_with_default(&repo, "origin", url).unwrap();
    push(&repo, None, None, &NoopProgress).unwrap();

    std::fs::write(tmp.path().join("a.bin"), b"version-b-longer").unwrap();
    add(&repo, &[PathBuf::from("a.bin")], &NoopProgress).unwrap();
    commit_all(tmp.path(), "version b");
    let oid_b = gat_io::LockStore::load_repository(&layout(tmp.path()))
        .unwrap()
        .entries[0]
        .oid;
    push(&repo, None, None, &NoopProgress).unwrap();

    let mut cfg = repo.load_config().unwrap();
    cfg.sync.trust_state = Some(false);
    repo.write_config_fixture(&cfg).unwrap();

    std::fs::remove_file(tmp.path().join("a.bin")).unwrap();
    std::fs::remove_dir_all(cache_path(&repo)).unwrap();

    let selection = HistorySelection::new(
        vec![HistoryRoot::Revision("HEAD~1".to_string().into())],
        HistoryTraversal::Ancestors { per_root: None },
    );
    let desired_op = DesiredOperation::acquire(&repo, &NoopProgress).unwrap();
    let progress = RecordingProgress::new();
    let outcome = pull_selected(
        desired_op,
        Selection::root(),
        None,
        Some(selection),
        &progress,
    )
    .unwrap();
    assert!(outcome.outcome.is_clean());
    let task = progress.only(ProgressOperation::Pulling);
    assert_eq!(task.unit, Some(gat_core::progress::ProgressUnit::Files));
    assert_eq!(task.position, 1, "history does not count the path twice");

    // The historically selected object was prefetched...
    assert!(cache_root(&repo).presence().contains(&oid_a));
    // ...as was current state's object, via the mandatory union...
    assert!(cache_root(&repo).presence().contains(&oid_b));
    // ...but only current state (B) was materialized, never A.
    assert_eq!(
        std::fs::read(tmp.path().join("a.bin")).unwrap(),
        b"version-b-longer"
    );
}

#[test]
fn path_scope_restricts_historical_push_before_oid_dedup() {
    common::enter_remote_runtime!();
    let tmp = test_repo();
    let repo = ::test_support::repository(tmp.path());

    std::fs::create_dir_all(tmp.path().join("dir")).unwrap();
    std::fs::write(tmp.path().join("a.bin"), b"a-content").unwrap();
    std::fs::write(tmp.path().join("dir/b.bin"), b"b-content").unwrap();
    add(
        &repo,
        &[PathBuf::from("a.bin"), PathBuf::from("dir/b.bin")],
        &NoopProgress,
    )
    .unwrap();
    commit_all(tmp.path(), "two tracked paths");
    let entries = gat_io::LockStore::load_repository(&layout(tmp.path()))
        .unwrap()
        .entries;
    let oid_a = entries.iter().find(|e| e.path == "a.bin").unwrap().oid;
    let oid_b = entries.iter().find(|e| e.path == "dir/b.bin").unwrap().oid;

    let remote_dir = tempfile::tempdir().unwrap();
    let url = test_support_git::file_remote_url(remote_dir.path());
    remote_add_with_default(&repo, "origin", url).unwrap();

    let selection = HistorySelection::new(
        vec![HistoryRoot::Revision("HEAD".to_string().into())],
        HistoryTraversal::Ancestors { per_root: None },
    );
    let outcome = push_with_history(
        &repo,
        &scoped_selection(Path::new("dir")),
        None,
        &selection,
        &NoopProgress,
    )
    .unwrap();
    assert_eq!(outcome.total, 1);

    assert!(
        remote_dir
            .path()
            .join(storage::object_key_oid(&oid_b))
            .exists(),
        "the in-scope historical object should be pushed"
    );
    assert!(
        !remote_dir
            .path()
            .join(storage::object_key_oid(&oid_a))
            .exists(),
        "the out-of-scope historical object should not be pushed"
    );
}

/// `repair_corrupted` must deduplicate a corrupted oid across the
/// *entire* operation, so an oid referenced at both the very first and very
/// last position of a long corrupted list is still repaired exactly once.
#[test]
fn repair_corrupted_dedups_the_same_oid_across_the_whole_list() {
    common::enter_remote_runtime!();
    let tmp = test_repo();
    let repo = ::test_support::repository(tmp.path());

    let remote_dir = tempfile::tempdir().unwrap();
    let url = test_support_git::file_remote_url(remote_dir.path());
    remote_add_with_default(&repo, "origin", url).unwrap();

    std::fs::write(tmp.path().join("shared.bin"), b"shared").unwrap();
    add(&repo, &[PathBuf::from("shared.bin")], &NoopProgress).unwrap();
    commit_all(tmp.path(), "add shared.bin");
    push(&repo, None, None, &NoopProgress).unwrap();
    let oid = gat_io::LockStore::load_repository(&layout(tmp.path()))
        .unwrap()
        .entries[0]
        .oid;

    let mut operation =
        gat_engine::acquire_operation_without_desired_state(&repo, &NoopProgress).unwrap();

    // The shared oid at index 0 and again after `REPAIR_FILLERS` distinct
    // filler oids (which don't exist on the remote, so they fail --
    // irrelevant to what this test proves).
    let mut corrupted: Vec<(gat_core::lexical_path::GatPath, gat_core::oid::Oid)> =
        vec![(gp("shared.bin"), oid)];
    for i in 0..REPAIR_FILLERS {
        corrupted.push((
            gp(&format!("filler-{i}.bin")),
            gat_core::oid::Oid::from_hex(&format!("{i:064x}")).unwrap(),
        ));
    }
    corrupted.push((gp("shared-again.bin"), oid));

    let progress = RecordingProgress::new();
    let repair_task = progress.begin(ProgressSpec::items(
        ProgressOperation::Synchronizing,
        gat_core::progress::ProgressUnit::Entries,
        Some(corrupted.len() as u64),
    ));
    let resolutions_before = gat_engine::test_support::remote_route_resolutions();
    let outcome = repair_corrupted(&mut operation, None, &corrupted, &repair_task.handle());

    // Each resolved route becomes exactly one repair attempt, so this also
    // proves the shared OID is attempted once although two distant paths
    // reference it.
    assert_eq!(
        gat_engine::test_support::remote_route_resolutions() - resolutions_before,
        REPAIR_FILLERS + 1,
        "route resolution must run once per distinct object"
    );
    let recorded = progress.only(ProgressOperation::Synchronizing);
    assert_eq!(recorded.position, corrupted.len() as u64);

    assert_eq!(
        outcome.repaired, 2,
        "both paths sharing the deduplicated oid must be reported as repaired"
    );
    // Repair is deliberately best-effort, not fail-fast: every filler oid
    // fails (it references no real object), and every failure is recorded
    // rather than aborting the whole repair.
    assert_eq!(
        outcome.failures.len(),
        REPAIR_FILLERS,
        "every filler oid must be reported as a failure"
    );
}

#[test]
fn repair_continues_after_missing_and_mismatched_objects_with_one_transfer_slot() {
    common::enter_remote_runtime!();
    for in_flight in [1, 3, 4] {
        let tmp = test_repo();
        let repo = ::test_support::repository(tmp.path());
        let remote_dir = tempfile::tempdir().unwrap();
        remote_add_with_default(
            &repo,
            "origin",
            test_support_git::file_remote_url(remote_dir.path()),
        )
        .unwrap();

        let hash = |bytes: &[u8]| gat_core::oid::Oid::from_bytes(*blake3::hash(bytes).as_bytes());
        let wrong_bytes = vec![41; 2 * gat_io::TRANSFER_CHUNK_SIZE + 17];
        let tiny_bytes = b"valid tiny object".to_vec();
        let large_bytes = vec![42; 3 * gat_io::TRANSFER_CHUNK_SIZE + 17];
        let oids = [
            hash(b"missing"),
            hash(b"expected replacement"),
            hash(&tiny_bytes),
            hash(&large_bytes),
        ];
        for (oid, bytes) in [
            (oids[1], wrong_bytes.as_slice()),
            (oids[2], tiny_bytes.as_slice()),
            (oids[3], large_bytes.as_slice()),
        ] {
            let path = remote_dir.path().join(gat_io::object_key_oid(&oid));
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, bytes).unwrap();
        }
        let corrupted = ["missing.bin", "mismatch.bin", "tiny.bin", "large.bin"]
            .into_iter()
            .zip(oids)
            .map(|(path, oid)| (gp(path), oid))
            .collect::<Vec<_>>();
        // One slot forces failures to finish before the valid objects start.
        let limits = ExecutionLimits::for_test(in_flight, 4096, 1, 1);
        let desired = DesiredOperation::acquire_with_limits(&repo, &NoopProgress, limits).unwrap();
        let progress = RecordingProgress::new();
        let task = progress.begin(ProgressSpec::items(
            ProgressOperation::Synchronizing,
            gat_core::progress::ProgressUnit::Entries,
            Some(4),
        ));
        let mut operation = desired.finish_selection();
        let outcome = repair_corrupted(&mut operation, None, &corrupted, &task.handle());
        drop(task);
        assert_eq!(outcome.repaired, 2);
        assert_eq!(outcome.failures.len(), 2);
        for (failure, (path, oid)) in outcome.failures.iter().zip(&corrupted[..2]) {
            assert_eq!(&failure.path, path);
            assert_eq!(&failure.oid, oid);
        }
        assert!(matches!(
            outcome.failures[0].error.as_ref(),
            gat_command::RepairError::DataPlane(gat_engine::ReceiveError::RemoteRead {
                kind: gat_engine::RemoteErrorClass::NotFound,
                ..
            })
        ));
        assert!(matches!(
            outcome.failures[1].error.as_ref(),
            gat_command::RepairError::DataPlane(gat_engine::ReceiveError::HashMismatch {
                expected, actual, ..
            }) if *expected == oids[1] && *actual == hash(&wrong_bytes)
        ));
        assert_eq!(progress.only(ProgressOperation::Synchronizing).position, 4);
        let root = cache_root(&repo);
        let cache = root.open_client();
        for oid in [oids[0], oids[1], hash(&wrong_bytes)] {
            assert_eq!(
                cache.verify(&oid).unwrap(),
                gat_io::ObjectVerification::Missing
            );
        }
        for oid in &oids[2..] {
            assert_eq!(
                cache.verify(oid).unwrap(),
                gat_io::ObjectVerification::Valid
            );
        }
    }
}

#[test]
fn repair_route_failures_do_not_open_the_cache() {
    common::enter_remote_runtime!();
    let tmp = test_repo();
    let repo = ::test_support::repository(tmp.path());
    let mut operation =
        gat_engine::acquire_operation_without_desired_state(&repo, &NoopProgress).unwrap();
    let corrupted = vec![(gp("unrouted.bin"), gat_core::oid::Oid::from_bytes([7; 32]))];
    let cache_db_opens_before = gat_io::cache_proof_test_support::snapshot().cache_db_opens;
    let repair_task = NoopProgress.begin(ProgressSpec::indeterminate(
        ProgressOperation::Synchronizing,
    ));

    let outcome = repair_corrupted(&mut operation, None, &corrupted, &repair_task.handle());

    assert_eq!(outcome.repaired, 0);
    assert_eq!(outcome.failures.len(), 1);
    assert_eq!(
        gat_io::cache_proof_test_support::snapshot().cache_db_opens,
        cache_db_opens_before
    );
}

/// Repairing several *distinct* corrupted oids that all resolve
/// to the same effective remote must initialize that remote's
/// operator exactly once (`RemoteSession` reuse, not once per oid), and a
/// second, configured-but-never-routed-to remote must never be
/// initialized at all.
#[test]
fn repair_corrupted_opens_the_shared_remote_once_for_several_distinct_oids_and_never_opens_an_unused_remote()
 {
    common::enter_remote_runtime!();
    let tmp = test_repo();
    let repo = ::test_support::repository(tmp.path());

    let remote_dir = tempfile::tempdir().unwrap();
    let url = test_support_git::file_remote_url(remote_dir.path());
    remote_add_with_default(&repo, "origin", url).unwrap();
    let unused_remote_dir = tempfile::tempdir().unwrap();
    let unused_url = test_support_git::file_remote_url(unused_remote_dir.path());
    remote_add_with_default(&repo, "unused", unused_url).unwrap();

    std::fs::write(tmp.path().join("a.bin"), b"a-content").unwrap();
    std::fs::write(tmp.path().join("b.bin"), b"b-content").unwrap();
    std::fs::write(tmp.path().join("c.bin"), b"c-content").unwrap();
    add(
        &repo,
        &[
            PathBuf::from("a.bin"),
            PathBuf::from("b.bin"),
            PathBuf::from("c.bin"),
        ],
        &NoopProgress,
    )
    .unwrap();
    commit_all(tmp.path(), "add a.bin, b.bin, and c.bin");
    push(&repo, None, None, &NoopProgress).unwrap();

    let lock = gat_io::LockStore::load_repository(&layout(tmp.path())).unwrap();
    let mut corrupted: Vec<(gat_core::lexical_path::GatPath, gat_core::oid::Oid)> = Vec::new();
    for path in ["a.bin", "b.bin", "c.bin"] {
        let oid = lock.entries.iter().find(|e| e.path == path).unwrap().oid;
        let cache_root = cache_root(&repo);
        let obj = cache_root.object_path_for_test(&oid);
        cache_root.make_object_writable_for_test(&oid).unwrap();
        std::fs::write(&obj, b"corrupted").unwrap();
        corrupted.push((gp(path), oid));
    }

    let mut operation =
        gat_engine::acquire_operation_without_desired_state(&repo, &NoopProgress).unwrap();
    let remote_opens_before = gat_engine::test_support::remote_opens();
    let repair_task = NoopProgress.begin(ProgressSpec::indeterminate(
        ProgressOperation::Synchronizing,
    ));
    let outcome = repair_corrupted(&mut operation, None, &corrupted, &repair_task.handle());

    assert_eq!(
        outcome.repaired, 3,
        "all three distinct corrupted objects should repair"
    );
    assert!(outcome.failures.is_empty());
    assert_eq!(
        gat_engine::test_support::remote_opens() - remote_opens_before,
        1,
        "three distinct corrupted oids routed to the same remote must \
             initialize that remote's operator exactly once, and the unused \
             second remote must never be opened"
    );
}

/// When two paths sharing the same corrupted oid resolve to
/// *different* effective remotes (one routed, one not), the
/// first-occurrence-in-`corrupted`-order rule must pick the
/// representative's remote deterministically -- and that choice must
/// not depend on which side of a `REPAIR_FILLERS` boundary either path
/// happens to land on.
#[test]
fn repair_corrupted_resolves_the_same_oid_different_route_representative_deterministically_across_fillers()
 {
    common::enter_remote_runtime!();
    let tmp = test_repo();
    let repo = ::test_support::repository(tmp.path());

    let default_remote_dir = tempfile::tempdir().unwrap();
    let default_url = test_support_git::file_remote_url(default_remote_dir.path());
    remote_add_with_default(&repo, "origin", default_url).unwrap();
    let routed_remote_dir = tempfile::tempdir().unwrap();
    let routed_url = test_support_git::file_remote_url(routed_remote_dir.path());
    remote_add_with_default(&repo, "alt", routed_url).unwrap();

    // Only the first path for the shared OID selects its download source.
    // The later duplicate's route cannot affect the repair outcome.
    // Both need `origin` (the current default) reachable to push, so
    // the default is only cleared below, once pushing is done.
    route_add(&repo, "routed.bin", "alt", "routed.bin").unwrap();

    std::fs::write(tmp.path().join("routed.bin"), b"shared").unwrap();
    std::fs::write(tmp.path().join("plain.bin"), b"shared").unwrap();
    add(
        &repo,
        &[PathBuf::from("routed.bin"), PathBuf::from("plain.bin")],
        &NoopProgress,
    )
    .unwrap();
    commit_all(tmp.path(), "add routed.bin and plain.bin");
    push(&repo, None, None, &NoopProgress).unwrap();

    // Clear the repository default remote now that pushing is done:
    // every filler path below is unrouted, so with no default to fall
    // back to it fails to resolve *without* opening any remote
    // operator, keeping the `origin`/`alt` open counts asserted below
    // attributable solely to the one shared oid this test is about.
    {
        let mut cfg = repo
            .load_config_scoped(gat_core::config::ConfigScope::Project)
            .unwrap();
        cfg.remotes.default = None;
        repo.write_scoped_config_fixture(&cfg, gat_core::config::ConfigScope::Project)
            .unwrap();
    }

    let oid = gat_io::LockStore::load_repository(&layout(tmp.path()))
        .unwrap()
        .entries[0]
        .oid;

    // First variant: the `alt`-routed path is the first occurrence in
    // `corrupted`'s order, with more than `REPAIR_FILLERS` filler oids
    // (which don't exist on either remote, so they simply fail --
    // irrelevant to what this test proves) separating it from the
    // default-routed path, so the two are far apart in the input.
    let mut operation =
        gat_engine::acquire_operation_without_desired_state(&repo, &NoopProgress).unwrap();
    let mut corrupted = vec![(gp("routed.bin"), oid)];
    for i in 0..REPAIR_FILLERS {
        corrupted.push((
            gp(&format!("filler-{i}.bin")),
            gat_core::oid::Oid::from_hex(&format!("{i:064x}")).unwrap(),
        ));
    }
    corrupted.push((gp("plain.bin"), oid));

    let route_resolutions_before = gat_engine::test_support::remote_route_resolutions();
    let remote_opens_before = gat_engine::test_support::remote_opens();
    let alt_opens_before = gat_engine::test_support::remote_open_count_for("alt");
    let origin_opens_before = gat_engine::test_support::remote_open_count_for("origin");
    let corrupted_len = corrupted.len();
    let repair_task = NoopProgress.begin(ProgressSpec::indeterminate(
        ProgressOperation::Synchronizing,
    ));
    let outcome = repair_corrupted(&mut operation, None, &corrupted, &repair_task.handle());

    assert_eq!(
        outcome.repaired, 2,
        "both paths sharing the deduplicated oid must be reported as repaired"
    );
    assert_eq!(
        gat_engine::test_support::remote_route_resolutions() - route_resolutions_before,
        corrupted_len - 1,
        "resolve only the first representative of each distinct object"
    );
    assert_eq!(
        gat_engine::test_support::remote_open_count_for("alt") - alt_opens_before,
        1,
        "the first-occurrence path routes to `alt`, so it -- not the \
             default `origin` remote -- must be opened to repair the \
             shared oid"
    );
    assert_eq!(
        gat_engine::test_support::remote_open_count_for("origin") - origin_opens_before,
        0,
        "the default `origin` remote must never be opened when the \
             first-occurrence representative routes to `alt`"
    );
    assert_eq!(
        gat_engine::test_support::remote_opens() - remote_opens_before,
        1,
        "only one remote operator (the first occurrence's resolved \
             remote) may be opened for the shared oid, regardless of how \
             many differently routed paths reference it"
    );

    // Second variant: same paths, same oid, but with the default-
    // routed path now first and the alt-routed path pushed past the
    // fillers instead -- the resolved remote must flip to
    // `origin` accordingly, proving the rule tracks `corrupted`'s own
    // order rather than being pinned to one particular remote.
    route_add(&repo, "plain.bin", "origin", "plain.bin").unwrap();
    let cache_root = cache_root(&repo);
    let obj = cache_root.object_path_for_test(&oid);
    cache_root.make_object_writable_for_test(&oid).unwrap();
    std::fs::write(&obj, b"corrupted").unwrap();
    let mut operation2 =
        gat_engine::acquire_operation_without_desired_state(&repo, &NoopProgress).unwrap();
    let mut corrupted2 = vec![(gp("plain.bin"), oid)];
    for i in 0..REPAIR_FILLERS {
        corrupted2.push((
            gp(&format!("filler2-{i}.bin")),
            gat_core::oid::Oid::from_hex(&format!("{i:064x}")).unwrap(),
        ));
    }
    corrupted2.push((gp("routed.bin"), oid));

    let alt_opens_before_2 = gat_engine::test_support::remote_open_count_for("alt");
    let origin_opens_before_2 = gat_engine::test_support::remote_open_count_for("origin");
    let route_resolutions_before_2 = gat_engine::test_support::remote_route_resolutions();
    let second_corrupted_len = corrupted2.len();
    let repair_task = NoopProgress.begin(ProgressSpec::indeterminate(
        ProgressOperation::Synchronizing,
    ));
    let outcome2 = repair_corrupted(&mut operation2, None, &corrupted2, &repair_task.handle());
    assert_eq!(outcome2.repaired, 2);
    assert_eq!(
        gat_engine::test_support::remote_route_resolutions() - route_resolutions_before_2,
        second_corrupted_len - 1,
        "reversing path order must still resolve only distinct objects"
    );
    assert_eq!(
        gat_engine::test_support::remote_open_count_for("origin") - origin_opens_before_2,
        1,
        "with plain.bin (routed to `origin`) as the first occurrence \
             this time, `origin` -- not `alt` -- must be the remote \
             opened to repair the shared oid"
    );
    assert_eq!(
        gat_engine::test_support::remote_open_count_for("alt") - alt_opens_before_2,
        0,
        "the `alt` remote must never be opened when the \
             first-occurrence representative routes to the default remote"
    );
}

/// One top-level `gat push` invocation must construct
/// exactly one repository snapshot (one effective-config load) regardless
/// of how many objects/paths it selects, rather than reloading config
/// once for selection resolution and again for remote/cache access.
#[test]
fn push_invocation_loads_effective_config_exactly_once() {
    common::enter_remote_runtime!();
    let tmp = test_repo();
    let repo = ::test_support::repository(tmp.path());
    std::fs::write(tmp.path().join("a.bin"), b"payload").unwrap();
    std::fs::write(tmp.path().join("b.bin"), b"other").unwrap();
    add(
        &repo,
        &[PathBuf::from("a.bin"), PathBuf::from("b.bin")],
        &NoopProgress,
    )
    .unwrap();
    let remote_dir = tempfile::tempdir().unwrap();
    remote_add_with_default(
        &repo,
        "origin",
        test_support_git::file_remote_url(remote_dir.path()),
    )
    .unwrap();

    let config_loads_before = gat_engine::test_support::config_loads();
    push(&repo, None, None, &NoopProgress).unwrap();

    assert_eq!(
        gat_engine::test_support::config_loads() - config_loads_before,
        1,
        "one `gat push` invocation must load effective config exactly once"
    );
}

/// As [`push_invocation_loads_effective_config_exactly_once`], but for
/// `gat fetch`.
#[test]
fn fetch_invocation_loads_effective_config_exactly_once() {
    common::enter_remote_runtime!();
    let tmp = test_repo();
    let repo = ::test_support::repository(tmp.path());
    std::fs::write(tmp.path().join("a.bin"), b"payload").unwrap();
    add(&repo, &[PathBuf::from("a.bin")], &NoopProgress).unwrap();
    let remote_dir = tempfile::tempdir().unwrap();
    remote_add_with_default(
        &repo,
        "origin",
        test_support_git::file_remote_url(remote_dir.path()),
    )
    .unwrap();
    push(&repo, None, None, &NoopProgress).unwrap();
    std::fs::remove_dir_all(cache_path(&repo)).unwrap();

    let config_loads_before = gat_engine::test_support::config_loads();
    fetch_current(&repo, &Selection::root(), None, &NoopProgress).unwrap();

    assert_eq!(
        gat_engine::test_support::config_loads() - config_loads_before,
        1,
        "one `gat fetch` invocation must load effective config exactly once"
    );
}

/// Retained push-obligation metadata must never exceed the configured
/// `transfer.in_flight` bound, even for a selection many times larger.
#[test]
fn push_never_retains_more_than_the_in_flight_limit_of_obligation_metadata() {
    use gat_engine::ExecutionLimits;

    common::enter_remote_runtime!();
    let tmp = test_repo();
    let repo = ::test_support::repository(tmp.path());
    let remote_dir = tempfile::tempdir().unwrap();
    remote_add_with_default(
        &repo,
        "origin",
        test_support_git::file_remote_url(remote_dir.path()),
    )
    .unwrap();

    let limits = ExecutionLimits::tiny();
    let in_flight = limits.transfer.in_flight.get();
    let count = in_flight * 5 + 1;
    let mut paths = Vec::new();
    for i in 0..count {
        let path = format!("obj-{i}.bin");
        std::fs::write(tmp.path().join(&path), format!("payload-{i}").as_bytes()).unwrap();
        paths.push(PathBuf::from(path));
    }
    add(&repo, &paths, &NoopProgress).unwrap();

    gat_engine::test_support::reset_transfer_in_flight_high_water();
    let ctx = DesiredOperation::acquire_with_limits(&repo, &NoopProgress, limits).unwrap();
    let outcome = push_selected(ctx, None, &NoopProgress).unwrap();
    let high_water = gat_engine::test_support::transfer_in_flight_high_water();
    assert_eq!(outcome.total, count);
    assert!(
        (1..=in_flight).contains(&high_water),
        "push must never retain more than transfer.in_flight obligations, saw {high_water}"
    );
}

/// Push must stream: every unique object is admitted while the selection
/// visitor still produces later rows, and the pipeline refills many times
/// for a selection several times the in-flight limit.
#[test]
fn push_streams_a_selection_larger_than_the_in_flight_limit() {
    use gat_engine::ExecutionLimits;

    common::enter_remote_runtime!();
    let tmp = test_repo();
    let repo = ::test_support::repository(tmp.path());
    let remote_dir = tempfile::tempdir().unwrap();
    remote_add_with_default(
        &repo,
        "origin",
        test_support_git::file_remote_url(remote_dir.path()),
    )
    .unwrap();

    let limits = ExecutionLimits::tiny();
    let in_flight = limits.transfer.in_flight.get();
    let count = in_flight * 3 + 1;
    let mut paths = Vec::new();
    for i in 0..count {
        let path = format!("obj-{i}.bin");
        std::fs::write(tmp.path().join(&path), format!("payload-{i}").as_bytes()).unwrap();
        paths.push(PathBuf::from(path));
    }
    add(&repo, &paths, &NoopProgress).unwrap();

    gat_engine::test_support::reset_transfer_in_flight_high_water();
    let before = gat_engine::test_support::transfer_admissions();
    let ctx = DesiredOperation::acquire_with_limits(&repo, &NoopProgress, limits).unwrap();
    push_selected(ctx, None, &NoopProgress).unwrap();
    let admitted = gat_engine::test_support::transfer_admissions() - before;
    let high_water = gat_engine::test_support::transfer_in_flight_high_water();
    assert_eq!(
        admitted, count,
        "every unique object is admitted exactly once"
    );
    assert!(
        high_water <= in_flight,
        "admission must wait for retirement instead of buffering the selection: \
         {high_water} > {in_flight}"
    );
}

/// The same push `(remote, oid)` key selected more than twice the
/// in-flight limit apart must still create exactly one publication
/// obligation/remote-presence check for that key.
#[test]
fn push_global_dedup_pushes_a_repeated_oid_exactly_once_beyond_the_in_flight_limit() {
    use gat_engine::ExecutionLimits;

    common::enter_remote_runtime!();
    let tmp = test_repo();
    let repo = ::test_support::repository(tmp.path());
    let remote_dir = tempfile::tempdir().unwrap();
    remote_add_with_default(
        &repo,
        "origin",
        test_support_git::file_remote_url(remote_dir.path()),
    )
    .unwrap();

    let limits = ExecutionLimits::tiny();
    let in_flight = limits.transfer.in_flight.get();
    // Shared oid at the very first and very last path (alphabetically
    // first/last so a and z are separated by twice the in-flight limit
    // of filler paths with distinct content in between), same content everywhere.
    std::fs::write(tmp.path().join("a-shared.bin"), b"shared-bytes").unwrap();
    let mut paths = vec![PathBuf::from("a-shared.bin")];
    for i in 0..(in_flight * 2) {
        let path = format!("m-filler-{i:04}.bin");
        std::fs::write(tmp.path().join(&path), format!("filler-{i}").as_bytes()).unwrap();
        paths.push(PathBuf::from(path));
    }
    std::fs::write(tmp.path().join("z-shared.bin"), b"shared-bytes").unwrap();
    paths.push(PathBuf::from("z-shared.bin"));
    add(&repo, &paths, &NoopProgress).unwrap();

    let ctx = DesiredOperation::acquire_with_limits(&repo, &NoopProgress, limits).unwrap();
    let progress = RecordingProgress::new();
    let outcome = push_selected(ctx, None, &progress).unwrap();
    // in_flight*2 fillers + 1 shared oid = the unique oid count; the shared
    // oid across a-shared.bin/z-shared.bin collapses to one obligation.
    assert_eq!(outcome.total, in_flight * 2 + 1);
    assert_eq!(
        progress.only(ProgressOperation::Pushing).position,
        paths.len() as u64
    );

    let lock = gat_io::LockStore::load_repository(&layout(tmp.path())).unwrap();
    let shared_oid = lock
        .entries
        .iter()
        .find(|e| e.path == "a-shared.bin")
        .unwrap()
        .oid;
    let uploaded = remote_dir.path().join(storage::object_key_oid(&shared_oid));
    assert!(
        uploaded.exists(),
        "the shared oid must have been uploaded regardless of its distance in the selection"
    );
}

/// One oid selected through paths routed to two
/// distinct remotes must retain two publication obligations (one per
/// remote), while local cache verification for that oid is shared. The
/// file counter advances twice on both the initial upload and a repeat
/// push, even though `PushOutcome.total` reports one OID.
#[test]
fn push_multi_remote_creates_one_obligation_per_remote_for_the_same_oid() {
    common::enter_remote_runtime!();
    let tmp = test_repo();
    let repo = ::test_support::repository(tmp.path());

    std::fs::write(tmp.path().join("a.bin"), b"shared-bytes").unwrap();
    std::fs::write(tmp.path().join("b.bin"), b"shared-bytes").unwrap();
    add(
        &repo,
        &[PathBuf::from("a.bin"), PathBuf::from("b.bin")],
        &NoopProgress,
    )
    .unwrap();
    let oid = gat_io::LockStore::load_repository(&layout(tmp.path()))
        .unwrap()
        .entries[0]
        .oid;

    let origin_dir = tempfile::tempdir().unwrap();
    let backup_dir = tempfile::tempdir().unwrap();
    remote_add_with_default(
        &repo,
        "origin",
        test_support_git::file_remote_url(origin_dir.path()),
    )
    .unwrap();
    remote_add_with_default(
        &repo,
        "backup",
        test_support_git::file_remote_url(backup_dir.path()),
    )
    .unwrap();
    let mut cfg = repo.load_config().unwrap();
    cfg.routes.by_name.insert(
        gat_core::name::RouteName::from_string("b.bin".to_string()),
        RouteConfig {
            path: gp("b.bin"),
            remote: gat_core::name::RemoteName::from_string("backup".to_string()),
        },
    );
    repo.write_config_fixture(&cfg).unwrap();

    let progress = RecordingProgress::new();
    let outcome = push(&repo, None, None, &progress).unwrap();
    let task = progress.only(ProgressOperation::Pushing);
    assert_eq!(task.unit, Some(gat_core::progress::ProgressUnit::Files));
    assert_eq!(task.position, 2);

    let progress = RecordingProgress::new();
    push(&repo, None, None, &progress).unwrap();
    let task = progress.only(ProgressOperation::Pushing);
    assert_eq!(task.position, 2);
    // Local verification is shared by oid: only one unique object is
    // reported, even though it was published to two remotes.
    assert_eq!(outcome.total, 1);
    assert!(
        origin_dir
            .path()
            .join(storage::object_key_oid(&oid))
            .exists(),
        "the oid must be published to the first routed remote"
    );
    assert!(
        backup_dir
            .path()
            .join(storage::object_key_oid(&oid))
            .exists(),
        "the oid must be published to the second routed remote"
    );
}

#[test]
fn push_reports_one_cache_skip_per_object_across_remotes() {
    common::enter_remote_runtime!();
    let temp = test_repo();
    let repo = ::test_support::repository(temp.path());
    let origin = tempfile::tempdir().unwrap();
    let backup = tempfile::tempdir().unwrap();
    for (name, remote) in [("origin", &origin), ("backup", &backup)] {
        remote_add_with_default(
            &repo,
            name,
            test_support_git::file_remote_url(remote.path()),
        )
        .unwrap();
    }

    let paths = ["first.bin", "second.bin"].map(PathBuf::from);
    for path in &paths {
        std::fs::write(temp.path().join(path), b"shared bytes").unwrap();
    }
    add(&repo, &paths, &NoopProgress).unwrap();
    let mut config = repo.load_config().unwrap();
    config.routes.by_name.insert(
        "backup".into(),
        RouteConfig {
            path: gp("second.bin"),
            remote: "backup".into(),
        },
    );
    repo.write_config_fixture(&config).unwrap();

    let oid = gat_core::oid::Oid::from_bytes(*blake3::hash(b"shared bytes").as_bytes());
    let cache = cache_root(&repo);
    cache.make_object_writable_for_test(&oid).unwrap();
    std::fs::remove_file(cache.object_path_for_test(&oid)).unwrap();

    for path in &paths {
        std::fs::remove_file(temp.path().join(path)).unwrap();
    }
    for in_flight in [1, 2] {
        let progress = RecordingProgress::new();
        let limits = ExecutionLimits::for_test(in_flight, 4096, 8, 4);
        let desired = DesiredOperation::acquire_with_limits(&repo, &progress, limits).unwrap();
        let outcome = push_selected(desired, None, &progress).unwrap();
        assert_eq!(outcome.total, 1);
        assert!(!outcome.is_complete());
        assert_eq!(outcome.destinations.len(), 2);
        for counts in outcome.destinations.values() {
            assert_eq!(counts.unpublished, 1);
        }
        assert_eq!(
            outcome.skipped,
            [gat_command::PushSkip {
                path: gp("first.bin"),
                reason: gat_command::PushSkipReason::CacheMissing { oid },
            }]
        );
        assert_eq!(progress.only(ProgressOperation::Pushing).position, 2);
    }
}

/// Push output must not depend on the in-flight limit: skipped objects are
/// reported identically, in selection order, and a failure reports the
/// lowest-index failing object, for a limit of one, two, a few, and more
/// than the whole selection.
#[test]
fn push_skips_and_errors_are_identical_for_every_in_flight_limit() {
    common::enter_remote_runtime!();
    let temp = test_repo();
    let repo = ::test_support::repository(temp.path());
    let remote = tempfile::tempdir().unwrap();
    remote_add_with_default(
        &repo,
        "origin",
        test_support_git::file_remote_url(remote.path()),
    )
    .unwrap();
    let count = 12;
    let paths: Vec<_> = (0..count)
        .map(|i| PathBuf::from(format!("obj-{i:02}.bin")))
        .collect();
    for (i, path) in paths.iter().enumerate() {
        std::fs::write(temp.path().join(path), format!("payload-{i}")).unwrap();
    }
    add(&repo, &paths, &NoopProgress).unwrap();
    let oid_of = |i: usize| {
        gat_core::oid::Oid::from_bytes(*blake3::hash(format!("payload-{i}").as_bytes()).as_bytes())
    };
    let cache = cache_root(&repo);
    for i in [2, 7] {
        std::fs::write(temp.path().join(&paths[i]), b"local edit").unwrap();
        cache.make_object_writable_for_test(&oid_of(i)).unwrap();
        std::fs::remove_file(cache.object_path_for_test(&oid_of(i))).unwrap();
    }
    for i in [4, 9] {
        cache.make_object_writable_for_test(&oid_of(i)).unwrap();
        std::fs::write(
            cache.object_path_for_test(&oid_of(i)),
            b"corrupt cache bytes",
        )
        .unwrap();
    }
    let reason = |i: usize| match i {
        2 | 7 => gat_command::PushSkipReason::CacheMissing { oid: oid_of(i) },
        _ => gat_command::PushSkipReason::CacheCorrupt { oid: oid_of(i) },
    };
    let expected: Vec<_> = [2, 4, 7, 9]
        .into_iter()
        .map(|i| gat_command::PushSkip {
            path: gp(&format!("obj-{i:02}.bin")),
            reason: reason(i),
        })
        .collect();
    let limits = [1, 2, 3, count + 1];
    for in_flight in limits {
        std::fs::remove_dir_all(remote.path()).unwrap();
        std::fs::create_dir(remote.path()).unwrap();
        let limits = ExecutionLimits::for_test(in_flight, 4096, 8, 4);
        let desired = DesiredOperation::acquire_with_limits(&repo, &NoopProgress, limits).unwrap();
        let outcome = push_selected(desired, None, &NoopProgress).unwrap();
        assert_eq!(outcome.total, count, "in-flight limit {in_flight}");
        assert_eq!(outcome.skipped, expected, "in-flight limit {in_flight}");
    }

    // Two later objects route to a broken remote; the earlier one is the
    // reported failure whatever the limit and completion order.
    let not_a_dir = temp.path().join("not-a-directory");
    std::fs::write(&not_a_dir, b"not a directory").unwrap();
    remote_add_with_default(&repo, "bad", test_support_git::file_remote_url(&not_a_dir)).unwrap();
    route_add(&repo, "bad-5", "bad", "obj-05.bin").unwrap();
    route_add(&repo, "bad-10", "bad", "obj-10.bin").unwrap();
    let errors: Vec<_> = limits
        .into_iter()
        .map(|in_flight| {
            let limits = ExecutionLimits::for_test(in_flight, 4096, 8, 4);
            let desired =
                DesiredOperation::acquire_with_limits(&repo, &NoopProgress, limits).unwrap();
            push_selected(desired, None, &NoopProgress)
                .unwrap_err()
                .to_string()
        })
        .collect();
    assert!(errors[0].contains("obj-05.bin"), "{}", errors[0]);
    assert!(
        errors.iter().all(|error| *error == errors[0]),
        "the lowest-index failure is reported for every limit: {errors:?}"
    );
}

/// An earlier object's transfer failure takes precedence over a later walk
/// failure, and an earlier walk failure over the transfer failure of a
/// later object, for push and fetch at every in-flight limit.
#[test]
fn push_and_fetch_report_the_earlier_of_a_walk_and_a_transfer_failure() {
    common::enter_remote_runtime!();
    let transfer_first = ["a-bad.bin", "b-good.bin", "m-unrouted.bin"];
    let walk_first = ["b-good.bin", "m-unrouted.bin", "z-bad.bin"];
    for in_flight in [1, 8] {
        let limits = || ExecutionLimits::for_test(in_flight, 4096, 8, 4);
        let push = |fixture: &common::PrecedenceRepo| {
            let desired =
                DesiredOperation::acquire_with_limits(&fixture.repo, &NoopProgress, limits())
                    .unwrap();
            push_selected(desired, None, &NoopProgress)
                .unwrap_err()
                .to_string()
        };
        let fetch = |fixture: &common::PrecedenceRepo| {
            let mut desired =
                DesiredOperation::acquire_with_limits(&fixture.repo, &NoopProgress, limits())
                    .unwrap();
            fetch_selected(&mut desired, &Selection::root(), None, &NoopProgress)
                .unwrap_err()
                .to_string()
        };

        let fixture = common::precedence_repo(&transfer_first);
        let error = push(&fixture);
        assert!(
            error.contains("bad") && !error.contains("m-unrouted.bin"),
            "push, limit {in_flight}: {error}"
        );
        // Fetch reaches the broken remote only for an object missing locally.
        let cache = cache_root(&fixture.repo);
        let lock = gat_io::LockStore::load_repository(&layout(fixture.tmp.path())).unwrap();
        let bad = lock
            .entries
            .iter()
            .find(|e| e.path == "a-bad.bin")
            .unwrap()
            .oid;
        cache.make_object_writable_for_test(&bad).unwrap();
        std::fs::remove_file(cache.object_path_for_test(&bad)).unwrap();
        let error = fetch(&fixture);
        assert!(
            error.contains("bad") && !error.contains("m-unrouted.bin"),
            "fetch, limit {in_flight}: {error}"
        );

        let fixture = common::precedence_repo(&walk_first);
        let error = push(&fixture);
        assert!(
            error.contains("m-unrouted.bin"),
            "push, limit {in_flight}: {error}"
        );
        let error = fetch(&fixture);
        assert!(
            error.contains("m-unrouted.bin"),
            "fetch, limit {in_flight}: {error}"
        );
    }
}

/// A transfer failure reports the uploads that completed before it, exactly
/// as a walk failure does.
#[test]
fn a_failed_push_counts_the_uploads_that_completed() {
    common::enter_remote_runtime!();
    for in_flight in [1, 8] {
        let fixture = common::precedence_repo(&["a-good.bin", "z-bad.bin"]);
        let limits = ExecutionLimits::for_test(in_flight, 4096, 8, 4);
        let push = || {
            let desired =
                DesiredOperation::acquire_with_limits(&fixture.repo, &NoopProgress, limits)
                    .unwrap();
            push_selected(desired, None, &NoopProgress).unwrap_err()
        };
        let gat_command::PushError::Partial { uploaded, source } = push() else {
            panic!("expected a partial push, limit {in_flight}");
        };
        assert_eq!(uploaded.get(), 1, "limit {in_flight}");
        assert!(source.to_string().contains("z-bad.bin"), "{source}");
        // The copy now exists, so a repeat uploads nothing new.
        assert!(!matches!(push(), gat_command::PushError::Partial { .. }));
    }
}

/// A cache read failure that verification reports for a whole batch is
/// attributed to the lowest affected object, whatever the in-flight limit
/// and therefore whatever the batch composition, for both push and fetch.
#[cfg(unix)]
#[test]
fn batch_cache_failures_are_attributed_identically_for_every_in_flight_limit() {
    common::enter_remote_runtime!();
    let temp = test_repo();
    let repo = ::test_support::repository(temp.path());
    let remote = tempfile::tempdir().unwrap();
    remote_add_with_default(
        &repo,
        "origin",
        test_support_git::file_remote_url(remote.path()),
    )
    .unwrap();
    let count = 12;
    let paths: Vec<_> = (0..count)
        .map(|i| PathBuf::from(format!("obj-{i:02}.bin")))
        .collect();
    for (i, path) in paths.iter().enumerate() {
        std::fs::write(temp.path().join(path), format!("payload-{i}")).unwrap();
    }
    add(&repo, &paths, &NoopProgress).unwrap();
    let oid_of = |i: usize| {
        gat_core::oid::Oid::from_bytes(*blake3::hash(format!("payload-{i}").as_bytes()).as_bytes())
    };
    // Replacing two objects' fan-out directories with files makes reading
    // them fail with "not a directory", which verification reports for the
    // batch rather than as a missing or corrupt object.
    let cache = cache_root(&repo);
    let fan_out = |i: usize| {
        cache
            .object_path_for_test(&oid_of(i))
            .parent()
            .unwrap()
            .to_owned()
    };
    let broken = [fan_out(5), fan_out(9)];
    let lowest = (0..count).find(|i| broken.contains(&fan_out(*i))).unwrap();
    for directory in &broken {
        for entry in std::fs::read_dir(directory).unwrap() {
            let path = entry.unwrap().path();
            let mut permissions = std::fs::metadata(&path).unwrap().permissions();
            #[allow(clippy::permissions_set_readonly_false)]
            permissions.set_readonly(false);
            std::fs::set_permissions(&path, permissions).unwrap();
        }
        std::fs::remove_dir_all(directory).unwrap();
        std::fs::write(directory, b"not a directory").unwrap();
    }
    let limits = [1, 2, 3, count + 1];
    let expected = format!("obj-{lowest:02}.bin");
    let pushes: Vec<_> = limits
        .into_iter()
        .map(|in_flight| {
            let limits = ExecutionLimits::for_test(in_flight, 4096, 8, 4);
            let desired =
                DesiredOperation::acquire_with_limits(&repo, &NoopProgress, limits).unwrap();
            push_selected(desired, None, &NoopProgress)
                .unwrap_err()
                .to_string()
        })
        .collect();
    assert!(pushes[0].contains(&expected), "{}", pushes[0]);
    assert!(
        pushes.iter().all(|error| *error == pushes[0]),
        "push reports the lowest affected object for every limit: {pushes:?}"
    );
    let fetches: Vec<_> = limits
        .into_iter()
        .map(|in_flight| {
            let limits = ExecutionLimits::for_test(in_flight, 4096, 8, 4);
            let mut desired =
                DesiredOperation::acquire_with_limits(&repo, &NoopProgress, limits).unwrap();
            gat_command::test_support::fetch_with_desired_operation(
                &mut desired,
                gat_command::TransferRequest {
                    selection: Selection::root().into(),
                    ..gat_command::TransferRequest::default()
                },
                &NoopProgress,
            )
            .unwrap_err()
            .to_string()
        })
        .collect();
    assert!(fetches[0].contains(&expected), "{}", fetches[0]);
    assert!(
        fetches.iter().all(|error| *error == fetches[0]),
        "fetch reports the lowest affected object for every limit: {fetches:?}"
    );
}

/// The same oid, selected through two distinct routed paths more than the
/// in-flight limit apart, so the first obligation retired before the second
/// is admitted, must still verify local cache state for that oid exactly
/// once for the whole operation: push verifies through the cache session's
/// memo, so the later obligation reuses the earlier verified status rather
/// than re-hashing the same bytes. Every configured remote must still
/// receive the publication, and `PushOutcome.total` must count the one
/// unique oid, not the two remote-fan-out obligations.
#[test]
fn push_verifies_a_distant_fanned_out_oid_exactly_once() {
    use gat_engine::ExecutionLimits;

    common::enter_remote_runtime!();
    let tmp = test_repo();
    let repo = ::test_support::repository(tmp.path());

    let origin_dir = tempfile::tempdir().unwrap();
    let backup_dir = tempfile::tempdir().unwrap();
    remote_add_with_default(
        &repo,
        "origin",
        test_support_git::file_remote_url(origin_dir.path()),
    )
    .unwrap();
    remote_add_with_default(
        &repo,
        "backup",
        test_support_git::file_remote_url(backup_dir.path()),
    )
    .unwrap();

    let limits = ExecutionLimits::tiny();
    let in_flight = limits.transfer.in_flight.get();
    // "a-shared.bin" (routed to backup) and "z-shared.bin" (default
    // remote) share one oid; twice the in-flight limit of filler paths in between
    // retires the first obligation before the second is admitted.
    std::fs::write(tmp.path().join("a-shared.bin"), b"shared-bytes").unwrap();
    let mut paths = vec![PathBuf::from("a-shared.bin")];
    for i in 0..(in_flight * 2) {
        let path = format!("m-filler-{i:04}.bin");
        std::fs::write(tmp.path().join(&path), format!("filler-{i}").as_bytes()).unwrap();
        paths.push(PathBuf::from(path));
    }
    std::fs::write(tmp.path().join("z-shared.bin"), b"shared-bytes").unwrap();
    paths.push(PathBuf::from("z-shared.bin"));
    add(&repo, &paths, &NoopProgress).unwrap();

    let mut cfg = repo.load_config().unwrap();
    cfg.routes.by_name.insert(
        gat_core::name::RouteName::from_string("a-shared.bin".to_string()),
        RouteConfig {
            path: gp("a-shared.bin"),
            remote: gat_core::name::RemoteName::from_string("backup".to_string()),
        },
    );
    repo.write_config_fixture(&cfg).unwrap();

    let before = gat_io::cache_proof_test_support::snapshot().fs_verifications;
    let ctx = DesiredOperation::acquire_with_limits(&repo, &NoopProgress, limits).unwrap();
    let outcome = push_selected(ctx, None, &NoopProgress).unwrap();
    let after = gat_io::cache_proof_test_support::snapshot().fs_verifications;

    assert_eq!(outcome.total, in_flight * 2 + 1);
    assert_eq!(
        after - before,
        in_flight * 2 + 1,
        "each unique oid (including the fanned-out shared oid) \
         must be filesystem-verified exactly once for the whole push"
    );

    let lock = gat_io::LockStore::load_repository(&layout(tmp.path())).unwrap();
    let shared_oid = lock
        .entries
        .iter()
        .find(|e| e.path == "a-shared.bin")
        .unwrap()
        .oid;
    assert!(
        backup_dir
            .path()
            .join(storage::object_key_oid(&shared_oid))
            .exists(),
        "the shared oid must be published to its routed remote"
    );
    assert!(
        origin_dir
            .path()
            .join(storage::object_key_oid(&shared_oid))
            .exists(),
        "the shared oid must be published to the default remote via the other path"
    );
}

/// The whole streaming push must always
/// produce exactly one logical `Pushing` task with the same final
/// normalized position/finished state, whatever the in-flight limit. The
/// limit is an internal implementation detail and must never leak into the
/// reported logical progress.
#[test]
fn push_progress_is_invariant_across_in_flight_limits() {
    use gat_engine::ExecutionLimits;

    let object_count = 7usize;
    let mut final_positions = Vec::new();
    common::enter_remote_runtime!();
    let tmp = test_repo();
    let repo = ::test_support::repository(tmp.path());
    let remote_dir = tempfile::tempdir().unwrap();
    remote_add_with_default(
        &repo,
        "origin",
        test_support_git::file_remote_url(remote_dir.path()),
    )
    .unwrap();

    let mut paths = Vec::new();
    for i in 0..object_count {
        let path = format!("obj-{i}.bin");
        std::fs::write(tmp.path().join(&path), format!("payload-{i}").as_bytes()).unwrap();
        paths.push(PathBuf::from(path));
    }
    add(&repo, &paths, &NoopProgress).unwrap();

    for in_flight in [1usize, 2, 4096] {
        // A fresh remote inventory forces every case to upload all objects,
        // while the repository and local immutable cache remain reusable.
        std::fs::remove_dir_all(remote_dir.path()).unwrap();
        std::fs::create_dir(remote_dir.path()).unwrap();

        let limits = ExecutionLimits::for_test(in_flight, 4096, 8, 4);
        let progress = RecordingProgress::new();
        let ctx = DesiredOperation::acquire_with_limits(&repo, &NoopProgress, limits).unwrap();
        let outcome = push_selected(ctx, None, &progress).unwrap();
        assert_eq!(outcome.total, object_count);
        assert!(outcome.skipped.is_empty());
        for i in 0..object_count {
            let content = format!("payload-{i}");
            let oid = gat_core::oid::Oid::from_bytes(*blake3::hash(content.as_bytes()).as_bytes());
            assert_eq!(
                std::fs::read(remote_dir.path().join(gat_io::object_key_oid(&oid))).unwrap(),
                content.as_bytes(),
                "in-flight limit {in_flight} must upload every object into the cleared remote"
            );
        }

        assert_eq!(
            progress.count_of(ProgressOperation::Pushing),
            1,
            "in-flight limit {in_flight} must still produce exactly one logical Pushing task"
        );
        let task = progress.only(ProgressOperation::Pushing);
        assert!(task.finished);
        assert_eq!(
            task.total, None,
            "the whole obligation count is not known before streaming begins, \
             so no in-flight limit may expose a determinate total"
        );
        final_positions.push(task.position);
    }

    assert!(
        final_positions.iter().all(|&p| p == final_positions[0]),
        "final logical position must be identical regardless of the in-flight limit: {final_positions:?}"
    );
    assert_eq!(final_positions[0], object_count as u64);
}

// These progress tests need desired rows and real object bytes, but no
// worktree or materialized-state history. Seed a cold object namespace
// directly so their setup does not run the add/push workflows under test elsewhere.
fn seed_progress_objects(repo: &Repo, object_root: &Path, count: usize) {
    let entries = (0..count)
        .map(|i| {
            let content = format!("payload-{i}");
            let oid = gat_core::oid::Oid::from_bytes(*blake3::hash(content.as_bytes()).as_bytes());
            let object = object_root.join(gat_io::object_key_oid(&oid));
            std::fs::create_dir_all(object.parent().unwrap()).unwrap();
            std::fs::write(object, content).unwrap();
            gat_core::lock::Entry {
                path: gat_core::lexical_path::GatPath::parse_canonical(&format!("obj-{i:04}.bin"))
                    .unwrap(),
                oid,
            }
        })
        .collect();
    repo.publish_lock_fixture(&gat_core::lock::Lock { entries })
        .unwrap();
}

/// Pushing many objects concurrently
/// (well beyond the in-flight limit) must still produce exactly one
/// `Pushing` task/row -- worker/object count must never create O(N)
/// logical progress tasks.
#[test]
fn push_high_concurrency_never_creates_more_than_one_pushing_task() {
    use gat_engine::ExecutionLimits;

    common::enter_remote_runtime!();
    let tmp = test_repo();
    let repo = ::test_support::repository(tmp.path());
    let remote_dir = tempfile::tempdir().unwrap();
    remote_add_with_default(
        &repo,
        "origin",
        test_support_git::file_remote_url(remote_dir.path()),
    )
    .unwrap();

    let limits = ExecutionLimits::for_test(4, 4096, 8, 4);
    let count = limits.transfer.in_flight.get() * 20;
    seed_progress_objects(&repo, &cache_path(&repo), count);
    let oids: Vec<_> = gat_io::LockStore::load_repository(&layout(tmp.path()))
        .unwrap()
        .entries
        .into_iter()
        .map(|entry| entry.oid)
        .collect();
    // Match an add-populated cache: establish all proofs in one batch so
    // small verification batches do not each pay a cold-proof database
    // commit.
    let statuses = cache_root(&repo).open_client().verify_many(&oids).unwrap();
    assert!(
        statuses
            .iter()
            .all(|status| *status == gat_io::ObjectVerification::Valid)
    );

    let progress = RecordingProgress::new();
    let ctx = DesiredOperation::acquire_with_limits(&repo, &NoopProgress, limits).unwrap();
    let outcome = push_selected(ctx, None, &progress).unwrap();
    assert_eq!(outcome.total, count);
    assert!(outcome.skipped.is_empty());
    for oid in &oids {
        assert!(
            remote_dir
                .path()
                .join(gat_io::object_key_oid(oid))
                .is_file()
        );
    }

    assert_eq!(progress.count_of(ProgressOperation::Pushing), 1);
    let task = progress.only(ProgressOperation::Pushing);
    assert_eq!(task.position, count as u64);
    // At most one logical progress task may be active at any instant,
    // regardless of the in-flight limit or worker concurrency.
    assert_eq!(progress.max_active_tasks(), 1);
}

/// The whole streaming fetch must always
/// produce exactly one logical `Fetching` task, regardless of the
/// in-flight limit, with an equivalent final normalized position.
#[test]
fn fetch_progress_is_invariant_across_in_flight_limits() {
    use gat_engine::ExecutionLimits;

    let object_count = 7usize;
    let mut final_positions = Vec::new();
    common::enter_remote_runtime!();
    let tmp = test_repo();
    let repo = ::test_support::repository(tmp.path());
    let remote_dir = tempfile::tempdir().unwrap();
    remote_add_with_default(
        &repo,
        "origin",
        test_support_git::file_remote_url(remote_dir.path()),
    )
    .unwrap();

    let mut paths = Vec::new();
    for i in 0..object_count {
        let path = format!("obj-{i}.bin");
        std::fs::write(tmp.path().join(&path), format!("payload-{i}").as_bytes()).unwrap();
        paths.push(PathBuf::from(path));
    }
    add(&repo, &paths, &NoopProgress).unwrap();
    push(&repo, None, None, &NoopProgress).unwrap();
    for in_flight in [1usize, 2, 4096] {
        // Drop both objects and verification proofs before each case. The
        // operation from the previous iteration has already been dropped.
        std::fs::remove_dir_all(cache_path(&repo)).unwrap();

        let limits = ExecutionLimits::for_test(in_flight, 4096, 8, 4);
        let progress = RecordingProgress::new();
        let mut desired_op =
            DesiredOperation::acquire_with_limits(&repo, &NoopProgress, limits).unwrap();
        let outcome = fetch_selected(&mut desired_op, &Selection::root(), None, &progress).unwrap();
        assert_eq!(outcome.fetched, object_count, "in-flight limit {in_flight}");

        assert_eq!(
            progress.count_of(ProgressOperation::Fetching),
            1,
            "in-flight limit {in_flight} must still produce exactly one logical Fetching task"
        );
        let task = progress.only(ProgressOperation::Fetching);
        assert!(task.finished);
        final_positions.push(task.position);
        drop(desired_op);
        let warm = RecordingProgress::new();
        fetch_current(&repo, &Selection::root(), None, &warm).unwrap();
        let task = warm.only(ProgressOperation::Fetching);
        assert_eq!(
            task.position, object_count as u64,
            "verified cache hits count once"
        );
    }

    assert!(
        final_positions.iter().all(|&p| p == final_positions[0]),
        "final logical position must be identical regardless of the in-flight limit: {final_positions:?}"
    );
    assert_eq!(final_positions[0], object_count as u64);
}

/// Fetching many objects (well beyond the
/// in-flight limit) must still produce exactly one `Fetching`
/// task/row -- worker/object count must never create O(N) logical
/// progress tasks.
#[test]
fn fetch_high_concurrency_never_creates_more_than_one_fetching_task() {
    use gat_engine::ExecutionLimits;

    common::enter_remote_runtime!();
    let tmp = test_repo();
    let repo = ::test_support::repository(tmp.path());
    let remote_dir = tempfile::tempdir().unwrap();
    remote_add_with_default(
        &repo,
        "origin",
        test_support_git::file_remote_url(remote_dir.path()),
    )
    .unwrap();

    let limits = ExecutionLimits::for_test(4, 4096, 8, 4);
    let count = limits.transfer.in_flight.get() * 20;
    seed_progress_objects(&repo, remote_dir.path(), count);

    let progress = RecordingProgress::new();
    let mut desired_op =
        DesiredOperation::acquire_with_limits(&repo, &NoopProgress, limits).unwrap();
    let outcome = fetch_selected(&mut desired_op, &Selection::root(), None, &progress).unwrap();
    assert_eq!(outcome.fetched, count);

    assert_eq!(progress.count_of(ProgressOperation::Fetching), 1);
    let task = progress.only(ProgressOperation::Fetching);
    assert_eq!(task.position, count as u64);
    // At most one logical progress task may be active at any instant,
    // regardless of the in-flight limit or worker concurrency.
    assert_eq!(progress.max_active_tasks(), 1);
}

/// One oid selected through paths routed to two
/// distinct remotes, more than the in-flight limit apart, must still
/// resolve to exactly one download using the *first* selected path's
/// route -- the distance and a later, differently-routed
/// reference to the same oid must never trigger a second download or
/// change the chosen source.
#[test]
fn fetch_distant_dedup_uses_the_first_selected_paths_route_once() {
    use gat_engine::ExecutionLimits;

    common::enter_remote_runtime!();
    let tmp = test_repo();
    let repo = ::test_support::repository(tmp.path());

    let origin_dir = tempfile::tempdir().unwrap();
    let backup_dir = tempfile::tempdir().unwrap();
    remote_add_with_default(
        &repo,
        "origin",
        test_support_git::file_remote_url(origin_dir.path()),
    )
    .unwrap();
    remote_add_with_default(
        &repo,
        "backup",
        test_support_git::file_remote_url(backup_dir.path()),
    )
    .unwrap();

    let limits = ExecutionLimits::tiny();
    let in_flight = limits.transfer.in_flight.get();
    // Shared oid at the very first (default-routed) and very last
    // (explicitly re-routed to "backup") path, with enough filler paths
    // of distinct content between them to exceed the in-flight limit twice.
    std::fs::write(tmp.path().join("a-shared.bin"), b"shared-bytes").unwrap();
    let mut paths = vec![PathBuf::from("a-shared.bin")];
    for i in 0..(in_flight * 2) {
        let path = format!("m-filler-{i:04}.bin");
        std::fs::write(tmp.path().join(&path), format!("filler-{i}").as_bytes()).unwrap();
        paths.push(PathBuf::from(path));
    }
    std::fs::write(tmp.path().join("z-shared.bin"), b"shared-bytes").unwrap();
    paths.push(PathBuf::from("z-shared.bin"));
    add(&repo, &paths, &NoopProgress).unwrap();

    let mut cfg = repo.load_config().unwrap();
    cfg.routes.by_name.insert(
        gat_core::name::RouteName::from_string("z-shared.bin".to_string()),
        RouteConfig {
            path: gp("z-shared.bin"),
            remote: gat_core::name::RemoteName::from_string("backup".to_string()),
        },
    );
    repo.write_config_fixture(&cfg).unwrap();

    push(&repo, None, None, &NoopProgress).unwrap();

    let shared_oid = gat_io::LockStore::load_repository(&layout(tmp.path()))
        .unwrap()
        .entries
        .iter()
        .find(|e| e.path == "a-shared.bin")
        .unwrap()
        .oid;
    // Remove the object from backup (the *later* selected path's route):
    // if fetch ever fell back to z-shared.bin's route instead of using
    // a-shared.bin's first-selected route, this fetch would fail.
    std::fs::remove_file(backup_dir.path().join(storage::object_key_oid(&shared_oid))).unwrap();

    std::fs::remove_dir_all(cache_path(&repo)).unwrap();
    let mut desired_op =
        DesiredOperation::acquire_with_limits(&repo, &NoopProgress, limits).unwrap();
    let fetched = fetch_selected(&mut desired_op, &Selection::root(), None, &NoopProgress)
        .unwrap()
        .fetched;
    // in_flight*2 fillers + 1 shared oid.
    assert_eq!(fetched, in_flight * 2 + 1);
    assert!(cache_root(&repo).presence().contains(&shared_oid));
}

/// A fetch whose selected objects are
/// already valid, proof-backed cache entries must resolve routes (a
/// cheap local policy lookup) but never open any remote operator at all
/// -- verification runs before route/remote resolution decides which
/// objects actually need a download, and every object here verifies
/// `Valid` before any operator would be opened.
#[test]
fn warm_fetch_opens_zero_remote_operators() {
    let tmp = test_repo();
    let repo = ::test_support::repository(tmp.path());
    let remote_dir = tempfile::tempdir().unwrap();
    remote_add_with_default(
        &repo,
        "origin",
        test_support_git::file_remote_url(remote_dir.path()),
    )
    .unwrap();

    std::fs::write(tmp.path().join("a.bin"), b"payload").unwrap();
    add(&repo, &[PathBuf::from("a.bin")], &NoopProgress).unwrap();
    // Objects are already cached locally and proof-verified from `add`.
    // Fetching them requires neither remote initialization nor a Tokio runtime.
    let remote_opens_before = gat_engine::test_support::remote_opens();
    let outcome = fetch_current(&repo, &Selection::root(), None, &NoopProgress).unwrap();

    assert_eq!(
        outcome.fetched, 0,
        "an already-cached object must not be re-downloaded"
    );
    assert_eq!(
        gat_engine::test_support::remote_opens(),
        remote_opens_before,
        "a warm fetch whose objects are all already valid must never \
         initialize a remote operator"
    );
}

/// Fetch must associate every status of a verification batch with the object
/// it belongs to, so a mixed valid/missing batch downloads exactly the intended
/// objects.
#[test]
fn fetch_aligns_verification_statuses_within_a_mixed_batch() {
    use gat_engine::ExecutionLimits;

    common::enter_remote_runtime!();
    let tmp = test_repo();
    let repo = ::test_support::repository(tmp.path());
    let remote_dir = tempfile::tempdir().unwrap();
    remote_add_with_default(
        &repo,
        "origin",
        test_support_git::file_remote_url(remote_dir.path()),
    )
    .unwrap();

    // An in-flight limit that lets one verification batch hold every object.
    let mut limits = ExecutionLimits::tiny();
    limits.transfer.in_flight = std::num::NonZeroUsize::new(20).unwrap();

    // 10 objects: every 3rd object (by selection order) will be "missing"
    // locally after removal below.
    let count = 10;
    let mut paths = Vec::with_capacity(count);
    for i in 0..count {
        let path = format!("obj-{i:02}.bin");
        std::fs::write(tmp.path().join(&path), format!("payload-{i}").as_bytes()).unwrap();
        paths.push(PathBuf::from(path));
    }
    add(&repo, &paths, &NoopProgress).unwrap();
    push(&repo, None, None, &NoopProgress).unwrap();

    // Remove every 3rd object's cache entry (by lexical path order, which
    // matches current-state selection order here) so it must be
    // re-downloaded; leave the rest valid.
    let lock = gat_io::LockStore::load_repository(&layout(tmp.path())).unwrap();
    let mut entries: Vec<_> = lock.entries.iter().collect();
    entries.sort_by(|a, b| a.path.cmp(&b.path));
    let mut removed_oids = Vec::new();
    for (i, entry) in entries.iter().enumerate() {
        if i % 3 == 0 {
            let cache_root = cache_root(&repo);
            let cache_path = cache_root.object_path_for_test(&entry.oid);
            let _ = cache_root.make_object_writable_for_test(&entry.oid);
            std::fs::remove_file(&cache_path).unwrap();
            removed_oids.push(entry.oid);
        }
    }

    let opens = gat_engine::test_support::remote_open_count_for("origin");
    let mut desired_op =
        DesiredOperation::acquire_with_limits(&repo, &NoopProgress, limits).unwrap();
    let fetched = fetch_selected(&mut desired_op, &Selection::root(), None, &NoopProgress)
        .unwrap()
        .fetched;
    assert_eq!(
        fetched,
        removed_oids.len(),
        "exactly the objects removed from the local cache must be \
         redownloaded"
    );
    assert_eq!(
        gat_engine::test_support::remote_open_count_for("origin") - opens,
        1
    );
    for oid in &removed_oids {
        assert!(
            cache_root(&repo).presence().contains(oid),
            "removed object {oid} must be present again after fetch"
        );
    }
}

/// When the first admitted obligation's remote work fails (not merely a
/// resolution error before admission), the selection producer must stop
/// within one in-flight limit -- later rows must never be admitted, and the
/// original failure must surface directly rather than being replaced by a
/// later traversal error.
#[test]
fn push_stops_admitting_after_the_first_obligation_fails() {
    use gat_engine::ExecutionLimits;

    common::enter_remote_runtime!();
    let tmp = test_repo();
    let repo = ::test_support::repository(tmp.path());

    let not_a_dir = tmp.path().join("not-a-directory");
    std::fs::write(&not_a_dir, b"not a directory").unwrap();
    // "good" is added first so it becomes the repository default remote;
    // "bad" is only ever reached via the explicit routes below.
    let good_dir = tempfile::tempdir().unwrap();
    remote_add_with_default(
        &repo,
        "good",
        test_support_git::file_remote_url(good_dir.path()),
    )
    .unwrap();
    remote_add_with_default(&repo, "bad", test_support_git::file_remote_url(&not_a_dir)).unwrap();

    // The first two paths are routed to the broken remote, so their
    // remote-presence checks fail.
    route_add(&repo, "bad-route", "bad", "aaa-bad-0.bin").unwrap();
    route_add(&repo, "bad-route-1", "bad", "aaa-bad-1.bin").unwrap();
    std::fs::write(tmp.path().join("aaa-bad-0.bin"), b"bad-0").unwrap();
    std::fs::write(tmp.path().join("aaa-bad-1.bin"), b"bad-1").unwrap();

    // Several in-flight limits' worth of otherwise-valid paths, routed to
    // the working remote by default -- if traversal continued after the
    // failure, these would be admitted.
    let limits = ExecutionLimits::tiny();
    let in_flight = limits.transfer.in_flight.get();
    let mut later_paths = Vec::new();
    for i in 0..(in_flight * 4) {
        let path = format!("zzz-good-{i}.bin");
        std::fs::write(tmp.path().join(&path), format!("payload-{i}").as_bytes()).unwrap();
        later_paths.push(PathBuf::from(path));
    }
    add(
        &repo,
        &[
            PathBuf::from("aaa-bad-0.bin"),
            PathBuf::from("aaa-bad-1.bin"),
        ],
        &NoopProgress,
    )
    .unwrap();
    add(&repo, &later_paths, &NoopProgress).unwrap();

    let before = gat_engine::test_support::transfer_admissions();
    let ctx = DesiredOperation::acquire_with_limits(&repo, &NoopProgress, limits).unwrap();
    let err = push_selected(ctx, None, &NoopProgress).unwrap_err();
    let admitted = gat_engine::test_support::transfer_admissions() - before;

    // The failing first obligation never retires, so admission stops within
    // one in-flight limit; later rows are never visited after the failure.
    assert!(
        admitted <= in_flight,
        "push must stop admitting at the first failure, admitted {admitted} of {}",
        in_flight * 4 + 2
    );
    // Assert the typed remote identity; backend error wording varies by OS.
    assert!(matches!(
        err,
        gat_command::PushError::Upload(
            gat_engine::UploadError::FileWrite { remote_name, .. }
            | gat_engine::UploadError::RemoteWrite { remote_name, .. }
        ) | gat_command::PushError::Presence(
            gat_engine::RemotePresenceError::RemoteOpen { remote_name, .. }
            | gat_engine::RemotePresenceError::PresenceCheck { remote_name, .. }
        ) if remote_name.as_ref() == "bad"
    ));
}

/// `status --remote` must stream: it starts remote checks while the
/// selection visitor still produces later rows and never retains more than
/// `transfer.in_flight` obligations, instead of materializing the whole
/// selection before any remote check runs.
#[test]
fn status_remote_streams_bounded_presence_checks_instead_of_materializing_the_whole_selection() {
    use gat_engine::ExecutionLimits;

    common::enter_remote_runtime!();
    let tmp = test_repo();
    let repo = ::test_support::repository(tmp.path());
    let remote_dir = tempfile::tempdir().unwrap();
    remote_add_with_default(
        &repo,
        "origin",
        test_support_git::file_remote_url(remote_dir.path()),
    )
    .unwrap();

    let limits = ExecutionLimits::tiny();
    let in_flight = limits.transfer.in_flight.get();
    let count = in_flight * 3 + 1;
    let mut paths = Vec::new();
    for i in 0..count {
        let path = format!("obj-{i:04}.bin");
        std::fs::write(tmp.path().join(&path), format!("payload-{i}").as_bytes()).unwrap();
        paths.push(PathBuf::from(path));
    }
    add(&repo, &paths, &NoopProgress).unwrap();
    // deliberately no push: every object is missing from the remote.

    gat_engine::test_support::reset_transfer_in_flight_high_water();
    let before = gat_engine::test_support::transfer_admissions();
    let mut desired_op = gat_engine::ObservedOperation::observe_with_limits(&repo, limits).unwrap();
    let outcome = gat_command::test_support::remote_status_with_operation(
        &mut desired_op,
        gat_command::TransferRequest {
            selection: Selection::root().into(),
            ..gat_command::TransferRequest::default()
        },
        &NoopProgress,
    )
    .unwrap();

    assert_eq!(outcome.checked, count);
    assert_eq!(outcome.missing.len(), count);

    assert_eq!(
        gat_engine::test_support::transfer_admissions() - before,
        count,
        "every unique object is checked exactly once"
    );
    let high_water = gat_engine::test_support::transfer_in_flight_high_water();
    assert!(
        (1..=in_flight).contains(&high_water),
        "remote status must never retain more than transfer.in_flight ({in_flight}) \
         obligations, saw {high_water}"
    );
}

/// A composite fetch -> repair -> sync sequence,
/// deliberately driven through the *same* `Operation` end to end
/// (`DesiredOperation::acquire` -> `gat_command::test_support::fetch_with_desired_operation` ->
/// `finish_selection` -> `repair_corrupted` -> engine sync),
/// must share exactly one proof
/// database session, and must observe repair's just-applied proof delta
/// on its very next verification without reopening `cache.sqlite3` --
/// i.e. no phase along the way ever reopens its own independent cache.
#[test]
fn fetch_then_repair_then_sync_share_one_proof_session() {
    common::enter_remote_runtime!();
    let tmp = test_repo();
    let repo = ::test_support::repository(tmp.path());

    let remote_dir = tempfile::tempdir().unwrap();
    let url = test_support_git::file_remote_url(remote_dir.path());
    remote_add_with_default(&repo, "origin", url).unwrap();

    std::fs::write(tmp.path().join("shared.bin"), b"shared").unwrap();
    add(&repo, &[PathBuf::from("shared.bin")], &NoopProgress).unwrap();
    commit_all(tmp.path(), "add shared.bin");
    // This setup push runs under its own, separate operation -- only the
    // fetch/repair/mutate sequence below is the one operation under test.
    push(&repo, None, None, &NoopProgress).unwrap();
    let oid = gat_io::LockStore::load_repository(&layout(tmp.path()))
        .unwrap()
        .entries[0]
        .oid;

    let cache_db_opens_before = gat_io::cache_proof_test_support::snapshot().cache_db_opens;

    let mut desired_op = DesiredOperation::acquire(&repo, &NoopProgress).unwrap();
    // Fetch phase: repo is already fully up to date after the setup push
    // above, so this fetches nothing new, but it still exercises this
    // operation's own `CacheSession` for verification.
    let fetched = fetch_selected(&mut desired_op, &Selection::root(), None, &NoopProgress)
        .unwrap()
        .fetched;
    assert_eq!(fetched, 0);

    // Explicit desired-capability lifetime boundary: the
    // desired reader is dropped here, before the repair/mutate phases
    // below, which need no desired rows at all.
    let mut operation = desired_op.finish_selection();

    // Repair phase, sharing the same `Operation`/`CacheSession`.
    let corrupted = vec![(gp("shared.bin"), oid)];
    let repair_task = NoopProgress.begin(ProgressSpec::indeterminate(
        ProgressOperation::Synchronizing,
    ));
    let repair = repair_corrupted(&mut operation, None, &corrupted, &repair_task.handle());
    assert_eq!(repair.repaired, 1, "the one corrupted oid must be repaired");
    assert!(
        repair.failures.is_empty(),
        "repair must not report any failure: {:?}",
        repair.failures
    );

    // Authoritative sync phase, sharing the same opaque Operation/session.
    // The engine owns mutation admission and the guard's lock lifetime.
    gat_engine::test_support::sync_from_snapshot(
        &mut operation,
        &gat_engine::SyncOptions::default(),
        None,
    )
    .unwrap();

    let cache_db_opens_after = gat_io::cache_proof_test_support::snapshot().cache_db_opens;
    assert_eq!(
        cache_db_opens_after - cache_db_opens_before,
        1,
        "one proof database session must be shared by fetch and repair, \
         not reopened per phase"
    );

    // Correct proof invalidation after repair: a semantic download through
    // the same operation must recognize the just-repaired object as valid
    // without downloading or opening a second cache session.
    let path = gp("shared.bin");
    let remote = operation.policy().resolved_remote_for_path(&path).unwrap();
    let outcome = operation
        .downloader(repair_task.handle())
        .unwrap()
        .download(gat_engine::ReceiveObject::new(oid, path, remote))
        .unwrap()
        .finish()
        .unwrap();
    assert_eq!(
        outcome.downloaded, 0,
        "the repaired oid must verify through the authoritative download service"
    );
    assert_eq!(
        gat_io::cache_proof_test_support::snapshot().cache_db_opens - cache_db_opens_before,
        1,
        "post-repair verification must reuse the already-open proof session, not reopen it"
    );
}

/// A push whose selection is several times the in-flight limit, resolved
/// entirely through the *default* remote (no explicit `--remote`), must
/// still initialize that remote's operator exactly once for the whole
/// operation and must never initialize a second, configured-but-unrouted
/// remote at all. Complements `gat-engine`'s unit-level
/// `operator_is_reused_across_many_sequential_opens` test (which drives
/// `RemoteSession` directly) by proving the same guarantee end to end, and
/// complements [`push_never_opens_a_configured_remote_that_no_object_routes_to`]
/// with a selection far beyond the in-flight limit.
#[test]
fn push_beyond_the_in_flight_limit_to_the_default_remote_opens_its_operator_exactly_once() {
    use gat_engine::ExecutionLimits;

    common::enter_remote_runtime!();
    let tmp = test_repo();
    let repo = ::test_support::repository(tmp.path());

    // `origin` is added first, so it (not `unused`) becomes the implicit
    // default remote every unrouted path resolves to.
    let origin_dir = tempfile::tempdir().unwrap();
    let unused_dir = tempfile::tempdir().unwrap();
    remote_add_with_default(
        &repo,
        "origin",
        test_support_git::file_remote_url(origin_dir.path()),
    )
    .unwrap();
    remote_add_with_default(
        &repo,
        "unused",
        test_support_git::file_remote_url(unused_dir.path()),
    )
    .unwrap();

    let limits = ExecutionLimits::tiny();
    let in_flight = limits.transfer.in_flight.get();
    let count = in_flight * 5 + 1;
    let mut paths = Vec::new();
    for i in 0..count {
        let path = format!("obj-{i}.bin");
        std::fs::write(tmp.path().join(&path), format!("payload-{i}").as_bytes()).unwrap();
        paths.push(PathBuf::from(path));
    }
    add(&repo, &paths, &NoopProgress).unwrap();

    let origin_opens_before = gat_engine::test_support::remote_open_count_for("origin");
    let unused_opens_before = gat_engine::test_support::remote_open_count_for("unused");

    // No explicit `--remote`: every object resolves through the default
    // route.
    let ctx = DesiredOperation::acquire_with_limits(&repo, &NoopProgress, limits).unwrap();
    let outcome = push_selected(ctx, None, &NoopProgress).unwrap();

    assert_eq!(
        outcome.total, count,
        "the whole selection must have been pushed"
    );
    assert_eq!(
        gat_engine::test_support::remote_open_count_for("origin") - origin_opens_before,
        1,
        "the default remote must be initialized exactly once for the whole \
         push"
    );
    assert_eq!(
        gat_engine::test_support::remote_open_count_for("unused") - unused_opens_before,
        0,
        "a configured-but-unrouted remote must never be initialized"
    );
    let lock = gat_io::LockStore::load_repository(&layout(tmp.path())).unwrap();
    for entry in &lock.entries {
        assert!(
            origin_dir
                .path()
                .join(storage::object_key_oid(&entry.oid))
                .exists(),
            "every object must actually have been published to the resolved default remote"
        );
    }
}

/// An end-to-end `gat pull`, driven under
/// deliberately tiny positive `ExecutionLimits` over a selection large
/// enough to exceed the in-flight limit several times, must still fetch and
/// materialize every single path correctly -- proving fetch's bounded
/// streaming and sync's dirty-row/merge-batch windowing compose within one
/// coherent `DesiredOperation`.
#[test]
fn pull_with_tiny_limits_fetches_and_materializes_every_path() {
    use gat_engine::ExecutionLimits;

    common::enter_remote_runtime!();
    let tmp = test_repo();
    let repo = ::test_support::repository(tmp.path());
    let remote_dir = tempfile::tempdir().unwrap();
    remote_add_with_default(
        &repo,
        "origin",
        test_support_git::file_remote_url(remote_dir.path()),
    )
    .unwrap();

    let limits = ExecutionLimits::tiny();
    let in_flight = limits.transfer.in_flight.get();
    let count = in_flight * 3 + 1;
    let mut paths = Vec::new();
    for i in 0..count {
        let path = format!("obj-{i}.bin");
        std::fs::write(tmp.path().join(&path), format!("payload-{i}").as_bytes()).unwrap();
        paths.push(PathBuf::from(path));
    }
    add(&repo, &paths, &NoopProgress).unwrap();
    commit_all(tmp.path(), "add many files");
    push(&repo, None, None, &NoopProgress).unwrap();

    // Simulate a fresh clone: no local objects, no working files.
    for i in 0..count {
        std::fs::remove_file(tmp.path().join(format!("obj-{i}.bin"))).unwrap();
    }
    std::fs::remove_dir_all(cache_path(&repo)).unwrap();

    let desired_op = DesiredOperation::acquire_with_limits(&repo, &NoopProgress, limits).unwrap();
    let outcome = pull_selected(desired_op, Selection::root(), None, None, &NoopProgress).unwrap();

    assert_eq!(
        outcome.fetched, count,
        "every object must have been fetched under tiny limits"
    );
    assert_eq!(
        outcome.outcome.materialized, count,
        "every path must be materialized under tiny limits"
    );
    for i in 0..count {
        assert_eq!(
            std::fs::read(tmp.path().join(format!("obj-{i}.bin"))).unwrap(),
            format!("payload-{i}").as_bytes(),
            "obj-{i}.bin must have been correctly fetched and restored"
        );
    }
}

/// Builds the typed selection produced by a plain `--rev X`. The private
/// CLI-to-domain conversion itself is covered beside `app`; these workflows
/// verify that transfer commands honor the resulting public contract.
fn rev_history_selection(rev: &str) -> HistorySelection {
    HistorySelection::new(
        vec![HistoryRoot::Revision(rev.to_string().into())],
        HistoryTraversal::Tips,
    )
}

#[test]
fn push_rev_flag_selects_only_that_snapshot_not_its_ancestry() {
    common::enter_remote_runtime!();
    let tmp = test_repo();
    let repo = ::test_support::repository(tmp.path());

    std::fs::write(tmp.path().join("a.bin"), b"version-1").unwrap();
    add(&repo, &[PathBuf::from("a.bin")], &NoopProgress).unwrap();
    commit_all(tmp.path(), "version 1");
    let oid_1 = gat_io::LockStore::load_repository(&layout(tmp.path()))
        .unwrap()
        .entries[0]
        .oid;

    std::fs::write(tmp.path().join("a.bin"), b"version-2-mid").unwrap();
    add(&repo, &[PathBuf::from("a.bin")], &NoopProgress).unwrap();
    commit_all(tmp.path(), "version 2");
    let oid_mid = gat_io::LockStore::load_repository(&layout(tmp.path()))
        .unwrap()
        .entries[0]
        .oid;

    std::fs::write(tmp.path().join("a.bin"), b"version-3-head-longer").unwrap();
    add(&repo, &[PathBuf::from("a.bin")], &NoopProgress).unwrap();
    commit_all(tmp.path(), "version 3");
    let oid_head = gat_io::LockStore::load_repository(&layout(tmp.path()))
        .unwrap()
        .entries[0]
        .oid;

    assert_ne!(oid_1, oid_mid);
    assert_ne!(oid_mid, oid_head);
    assert_ne!(oid_1, oid_head);

    let remote_dir = tempfile::tempdir().unwrap();
    let url = test_support_git::file_remote_url(remote_dir.path());
    remote_add_with_default(&repo, "origin", url).unwrap();

    // `--rev HEAD~1` selects the middle snapshot only: an `Ancestors`
    // traversal would also walk back to `oid_1`.
    let selection = rev_history_selection("HEAD~1");
    let outcome =
        push_with_history(&repo, &Selection::root(), None, &selection, &NoopProgress).unwrap();
    assert_eq!(outcome.total, 1);

    assert!(
        remote_dir
            .path()
            .join(storage::object_key_oid(&oid_mid))
            .exists(),
        "the explicitly selected revision's object must be pushed"
    );
    assert!(
        !remote_dir
            .path()
            .join(storage::object_key_oid(&oid_1))
            .exists(),
        "`--rev` alone must not walk ancestry: the selected revision's \
         ancestor object must not be pushed"
    );
    assert!(
        !remote_dir
            .path()
            .join(storage::object_key_oid(&oid_head))
            .exists(),
        "current/head state must not be implicitly unioned into an \
         explicit `--rev` selection"
    );
}

#[test]
fn fetch_rev_flag_selects_only_that_snapshot_not_its_ancestry() {
    common::enter_remote_runtime!();
    let tmp = test_repo();
    let repo = ::test_support::repository(tmp.path());

    std::fs::write(tmp.path().join("a.bin"), b"version-1").unwrap();
    add(&repo, &[PathBuf::from("a.bin")], &NoopProgress).unwrap();
    commit_all(tmp.path(), "version 1");
    let oid_1 = gat_io::LockStore::load_repository(&layout(tmp.path()))
        .unwrap()
        .entries[0]
        .oid;

    let remote_dir = tempfile::tempdir().unwrap();
    let url = test_support_git::file_remote_url(remote_dir.path());
    remote_add_with_default(&repo, "origin", url).unwrap();
    push(&repo, None, None, &NoopProgress).unwrap();

    std::fs::write(tmp.path().join("a.bin"), b"version-2-mid").unwrap();
    add(&repo, &[PathBuf::from("a.bin")], &NoopProgress).unwrap();
    commit_all(tmp.path(), "version 2");
    let oid_mid = gat_io::LockStore::load_repository(&layout(tmp.path()))
        .unwrap()
        .entries[0]
        .oid;
    push(&repo, None, None, &NoopProgress).unwrap();

    std::fs::write(tmp.path().join("a.bin"), b"version-3-head-longer").unwrap();
    add(&repo, &[PathBuf::from("a.bin")], &NoopProgress).unwrap();
    commit_all(tmp.path(), "version 3");
    let oid_head = gat_io::LockStore::load_repository(&layout(tmp.path()))
        .unwrap()
        .entries[0]
        .oid;
    push(&repo, None, None, &NoopProgress).unwrap();

    std::fs::remove_dir_all(cache_path(&repo)).unwrap();

    let selection = rev_history_selection("HEAD~1");
    let outcome =
        fetch_history(&repo, &Selection::root(), None, &selection, &NoopProgress).unwrap();
    assert_eq!(outcome.fetched, 1);
    assert!(!outcome.shallow);
    assert!(
        cache_root(&repo).presence().contains(&oid_mid),
        "the explicitly selected revision's object must be fetched"
    );
    assert!(
        !cache_root(&repo).presence().contains(&oid_1),
        "`--rev` alone must not walk ancestry: the selected revision's \
         ancestor object must not be fetched"
    );
    assert!(
        !cache_root(&repo).presence().contains(&oid_head),
        "current/head state must not be implicitly unioned into an \
         explicit `--rev` selection"
    );
}

#[test]
fn pull_rev_flag_prefetches_only_that_snapshot_alongside_current_state() {
    common::enter_remote_runtime!();
    let tmp = test_repo();
    let repo = ::test_support::repository(tmp.path());

    std::fs::write(tmp.path().join("a.bin"), b"version-1").unwrap();
    add(&repo, &[PathBuf::from("a.bin")], &NoopProgress).unwrap();
    commit_all(tmp.path(), "version 1");
    let oid_1 = gat_io::LockStore::load_repository(&layout(tmp.path()))
        .unwrap()
        .entries[0]
        .oid;

    let remote_dir = tempfile::tempdir().unwrap();
    let url = test_support_git::file_remote_url(remote_dir.path());
    remote_add_with_default(&repo, "origin", url).unwrap();
    push(&repo, None, None, &NoopProgress).unwrap();

    std::fs::write(tmp.path().join("a.bin"), b"version-2-mid").unwrap();
    add(&repo, &[PathBuf::from("a.bin")], &NoopProgress).unwrap();
    commit_all(tmp.path(), "version 2");
    let oid_mid = gat_io::LockStore::load_repository(&layout(tmp.path()))
        .unwrap()
        .entries[0]
        .oid;
    push(&repo, None, None, &NoopProgress).unwrap();

    std::fs::write(tmp.path().join("a.bin"), b"version-3-head-longer").unwrap();
    add(&repo, &[PathBuf::from("a.bin")], &NoopProgress).unwrap();
    commit_all(tmp.path(), "version 3");
    let oid_head = gat_io::LockStore::load_repository(&layout(tmp.path()))
        .unwrap()
        .entries[0]
        .oid;
    push(&repo, None, None, &NoopProgress).unwrap();

    let mut cfg = repo.load_config().unwrap();
    cfg.sync.trust_state = Some(false);
    repo.write_config_fixture(&cfg).unwrap();

    std::fs::remove_file(tmp.path().join("a.bin")).unwrap();
    std::fs::remove_dir_all(cache_path(&repo)).unwrap();

    let selection = rev_history_selection("HEAD~1");
    let desired_op = DesiredOperation::acquire(&repo, &NoopProgress).unwrap();
    let outcome = pull_selected(
        desired_op,
        Selection::root(),
        None,
        Some(selection),
        &NoopProgress,
    )
    .unwrap();
    assert!(outcome.outcome.is_clean());

    // The explicitly selected revision's object was prefetched...
    assert!(cache_root(&repo).presence().contains(&oid_mid));
    // ...as was current (head) state's object, via the mandatory union...
    assert!(cache_root(&repo).presence().contains(&oid_head));
    // ...but `--rev` alone must not have walked ancestry to prefetch the
    // selected revision's own ancestor.
    assert!(!cache_root(&repo).presence().contains(&oid_1));
    // Only current (head) state was materialized to the worktree.
    assert_eq!(
        std::fs::read(tmp.path().join("a.bin")).unwrap(),
        b"version-3-head-longer"
    );
}

#[test]
fn remote_status_rev_flag_checks_only_that_snapshot_not_its_ancestry() {
    common::enter_remote_runtime!();
    let tmp = test_repo();
    let repo = ::test_support::repository(tmp.path());

    std::fs::write(tmp.path().join("a.bin"), b"version-1").unwrap();
    add(&repo, &[PathBuf::from("a.bin")], &NoopProgress).unwrap();
    commit_all(tmp.path(), "version 1");
    let oid_1 = gat_io::LockStore::load_repository(&layout(tmp.path()))
        .unwrap()
        .entries[0]
        .oid;

    std::fs::write(tmp.path().join("a.bin"), b"version-2-mid").unwrap();
    add(&repo, &[PathBuf::from("a.bin")], &NoopProgress).unwrap();
    commit_all(tmp.path(), "version 2");
    let oid_mid = gat_io::LockStore::load_repository(&layout(tmp.path()))
        .unwrap()
        .entries[0]
        .oid;

    std::fs::write(tmp.path().join("a.bin"), b"version-3-head-longer").unwrap();
    add(&repo, &[PathBuf::from("a.bin")], &NoopProgress).unwrap();
    commit_all(tmp.path(), "version 3");
    let oid_head = gat_io::LockStore::load_repository(&layout(tmp.path()))
        .unwrap()
        .entries[0]
        .oid;
    assert_ne!(oid_1, oid_mid);
    assert_ne!(oid_mid, oid_head);

    let remote_dir = tempfile::tempdir().unwrap();
    let url = test_support_git::file_remote_url(remote_dir.path());
    remote_add_with_default(&repo, "origin", url).unwrap();
    // Nothing has ever been pushed, so every reachable object is
    // "missing" from the remote; `--rev` must still narrow which objects
    // get checked/reported down to just the selected revision's, not its
    // full ancestry.
    let selection = rev_history_selection("HEAD~1");
    let outcome = gat_command::remote_status(
        &repo,
        gat_command::TransferRequest {
            selection: Selection::root().into(),
            remote: None,
            history: Some(selection),
        },
        &NoopProgress,
    )
    .unwrap();

    assert_eq!(outcome.checked, 1);
    let missing_oids: Vec<gat_core::oid::Oid> = outcome.missing.iter().map(|obj| obj.oid).collect();
    assert!(
        missing_oids.contains(&oid_mid),
        "the explicitly selected revision's object must be checked/reported"
    );
    assert!(
        !missing_oids.contains(&oid_1),
        "`--rev` alone must not walk ancestry: the selected revision's \
         ancestor object must not be checked"
    );
    assert!(
        !missing_oids.contains(&oid_head),
        "current/head state must not be implicitly unioned into an \
         explicit `--rev` selection"
    );
}

/// Builds the typed selection produced by `--rev X --ancestors`.
fn rev_with_ancestors_history_selection(rev: &str) -> HistorySelection {
    HistorySelection::new(
        vec![HistoryRoot::Revision(rev.to_string().into())],
        HistoryTraversal::Ancestors { per_root: None },
    )
}

/// Builds the typed selection produced by `--rev X --depth N`.
fn rev_with_depth_history_selection(rev: &str, depth: usize) -> HistorySelection {
    HistorySelection::new(
        vec![HistoryRoot::Revision(rev.to_string().into())],
        HistoryTraversal::Ancestors {
            per_root: std::num::NonZeroUsize::new(depth),
        },
    )
}

/// Builds the typed selection produced by `--all-history`.
fn all_history_selection() -> HistorySelection {
    HistorySelection::new(
        vec![HistoryRoot::AllRefs],
        HistoryTraversal::Ancestors { per_root: None },
    )
}

#[test]
fn push_rev_with_ancestors_flag_walks_full_ancestry_but_not_head() {
    // `--rev X --ancestors` must select `X` and everything reachable
    // from it, but never anything only reachable from `HEAD` when `X`
    // isn't `HEAD` itself -- ancestry is walked backwards from the named
    // revision, not unioned with current state.
    common::enter_remote_runtime!();
    let tmp = test_repo();
    let repo = ::test_support::repository(tmp.path());

    std::fs::write(tmp.path().join("a.bin"), b"version-1").unwrap();
    add(&repo, &[PathBuf::from("a.bin")], &NoopProgress).unwrap();
    commit_all(tmp.path(), "version 1");
    let oid_1 = gat_io::LockStore::load_repository(&layout(tmp.path()))
        .unwrap()
        .entries[0]
        .oid;

    std::fs::write(tmp.path().join("a.bin"), b"version-2-mid").unwrap();
    add(&repo, &[PathBuf::from("a.bin")], &NoopProgress).unwrap();
    commit_all(tmp.path(), "version 2");
    let oid_mid = gat_io::LockStore::load_repository(&layout(tmp.path()))
        .unwrap()
        .entries[0]
        .oid;

    std::fs::write(tmp.path().join("a.bin"), b"version-3-head-longer").unwrap();
    add(&repo, &[PathBuf::from("a.bin")], &NoopProgress).unwrap();
    commit_all(tmp.path(), "version 3");
    let oid_head = gat_io::LockStore::load_repository(&layout(tmp.path()))
        .unwrap()
        .entries[0]
        .oid;
    assert_ne!(oid_1, oid_mid);
    assert_ne!(oid_mid, oid_head);

    let remote_dir = tempfile::tempdir().unwrap();
    let url = test_support_git::file_remote_url(remote_dir.path());
    remote_add_with_default(&repo, "origin", url).unwrap();

    // `--rev HEAD~1 --ancestors` selects the middle snapshot and its
    // ancestor (the first commit's snapshot), but not the (newer) head
    // snapshot.
    let selection = rev_with_ancestors_history_selection("HEAD~1");
    let outcome =
        push_with_history(&repo, &Selection::root(), None, &selection, &NoopProgress).unwrap();
    assert_eq!(outcome.total, 2);

    assert!(
        remote_dir
            .path()
            .join(storage::object_key_oid(&oid_1))
            .exists(),
        "an ancestor of the selected revision must be pushed under --ancestors"
    );
    assert!(
        remote_dir
            .path()
            .join(storage::object_key_oid(&oid_mid))
            .exists(),
        "the selected revision itself must be pushed"
    );
    assert!(
        !remote_dir
            .path()
            .join(storage::object_key_oid(&oid_head))
            .exists(),
        "--ancestors walks backwards from the named revision only, never \
         forwards to HEAD"
    );
}

#[test]
fn fetch_rev_with_depth_flag_bounds_the_walked_ancestry() {
    // `--rev HEAD --depth 2` must fetch HEAD and HEAD~1's objects but
    // never reach HEAD~2 or earlier.
    common::enter_remote_runtime!();
    let tmp = test_repo();
    let repo = ::test_support::repository(tmp.path());

    std::fs::write(tmp.path().join("a.bin"), b"version-1").unwrap();
    add(&repo, &[PathBuf::from("a.bin")], &NoopProgress).unwrap();
    commit_all(tmp.path(), "version 1");
    let oid_1 = gat_io::LockStore::load_repository(&layout(tmp.path()))
        .unwrap()
        .entries[0]
        .oid;

    let remote_dir = tempfile::tempdir().unwrap();
    let url = test_support_git::file_remote_url(remote_dir.path());
    remote_add_with_default(&repo, "origin", url).unwrap();
    push(&repo, None, None, &NoopProgress).unwrap();

    std::fs::write(tmp.path().join("a.bin"), b"version-2-mid").unwrap();
    add(&repo, &[PathBuf::from("a.bin")], &NoopProgress).unwrap();
    commit_all(tmp.path(), "version 2");
    let oid_mid = gat_io::LockStore::load_repository(&layout(tmp.path()))
        .unwrap()
        .entries[0]
        .oid;
    push(&repo, None, None, &NoopProgress).unwrap();

    std::fs::write(tmp.path().join("a.bin"), b"version-3-head-longer").unwrap();
    add(&repo, &[PathBuf::from("a.bin")], &NoopProgress).unwrap();
    commit_all(tmp.path(), "version 3");
    let oid_head = gat_io::LockStore::load_repository(&layout(tmp.path()))
        .unwrap()
        .entries[0]
        .oid;
    push(&repo, None, None, &NoopProgress).unwrap();

    std::fs::remove_dir_all(cache_path(&repo)).unwrap();

    let selection = rev_with_depth_history_selection("HEAD", 2);
    let outcome =
        fetch_history(&repo, &Selection::root(), None, &selection, &NoopProgress).unwrap();
    assert_eq!(outcome.fetched, 2);
    assert!(!outcome.shallow);
    assert!(cache_root(&repo).presence().contains(&oid_head));
    assert!(cache_root(&repo).presence().contains(&oid_mid));
    assert!(
        !cache_root(&repo).presence().contains(&oid_1),
        "--depth 2 must never reach HEAD~2"
    );
}

fn head_commit(dir: &Path) -> String {
    let output = test_support_git::run_git(dir, &["rev-parse", "HEAD"]);
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

#[test]
fn push_all_history_includes_a_commit_only_reachable_via_a_custom_ref() {
    // `--all-history` must protect any commit-bearing ref, not just the
    // currently checked-out branch -- a commit reachable only through a
    // custom ref must still be pushed.
    common::enter_remote_runtime!();
    let tmp = test_repo();
    let repo = ::test_support::repository(tmp.path());
    let layout = layout(tmp.path());

    std::fs::write(tmp.path().join("branch.bin"), b"branch").unwrap();
    add(&repo, &[PathBuf::from("branch.bin")], &NoopProgress).unwrap();
    commit_all(tmp.path(), "add branch.bin");
    let branch_oid = gat_io::LockStore::load_repository(&layout).unwrap().entries[0].oid;
    let branch_tip = head_commit(tmp.path());

    std::fs::write(tmp.path().join("custom.bin"), b"custom").unwrap();
    add(&repo, &[PathBuf::from("custom.bin")], &NoopProgress).unwrap();
    commit_all(tmp.path(), "add custom.bin");
    let custom_oid = gat_io::LockStore::load_repository(&layout)
        .unwrap()
        .entries
        .iter()
        .find(|e| e.path == "custom.bin")
        .unwrap()
        .oid;
    let custom_tip = head_commit(tmp.path());
    test_support_git::run_git(
        tmp.path(),
        &["update-ref", "refs/gat-tests/kept", &custom_tip],
    );
    // Detach the branch from `custom_tip` so `custom.bin`'s commit is
    // reachable *only* via the custom ref, never a branch tip.
    test_support_git::run_git(tmp.path(), &["reset", "--hard", &branch_tip]);

    let remote_dir = tempfile::tempdir().unwrap();
    let url = test_support_git::file_remote_url(remote_dir.path());
    remote_add_with_default(&repo, "origin", url).unwrap();

    let selection = all_history_selection();
    push_with_history(&repo, &Selection::root(), None, &selection, &NoopProgress).unwrap();

    assert!(
        remote_dir
            .path()
            .join(storage::object_key_oid(&branch_oid))
            .exists()
    );
    assert!(
        remote_dir
            .path()
            .join(storage::object_key_oid(&custom_oid))
            .exists(),
        "a commit only reachable via a custom (non-branch, non-tag) ref \
         must still be pushed under --all-history"
    );
}

/// Writes a dangling ref (syntactically valid target OID that was never
/// written to the object database) directly into `.git/refs`, bypassing
/// `git update-ref`'s own validation that the target exists --
/// mirroring what an interrupted transfer or a corrupted repository can
/// leave behind in practice. Shared by the `--all-history` fail-closed
/// regression tests below for `push`/`fetch`/`pull`/`gat status
/// --remote`.
fn write_dangling_ref(dir: &std::path::Path, name: &str) {
    let fake_oid = "0123456789abcdef0123456789abcdef01234567";
    let ref_path = dir.join(".git").join("refs").join(name);
    std::fs::create_dir_all(ref_path.parent().unwrap())
        .unwrap_or_else(|e| panic!("creating parent dir for dangling ref {name}: {e}"));
    std::fs::write(&ref_path, format!("{fake_oid}\n"))
        .unwrap_or_else(|e| panic!("writing dangling ref {name}: {e}"));
}

/// `--all-history` resolves `HistoryRoot::AllRefs`, so a dangling ref
/// (its target object was never written -- e.g. a corrupted repo or an
/// interrupted transfer) must make `push --all-history` fail outright
/// rather than silently pushing only what the *other* refs' history
/// happens to reach, which could under-report what actually needs
/// pushing.
#[test]
fn push_with_all_history_fails_closed_on_a_dangling_ref() {
    common::enter_remote_runtime!();
    let tmp = test_repo();
    let repo = ::test_support::repository(tmp.path());

    std::fs::write(tmp.path().join("a.bin"), b"a").unwrap();
    add(&repo, &[PathBuf::from("a.bin")], &NoopProgress).unwrap();
    commit_all(tmp.path(), "add a.bin");

    let remote_dir = tempfile::tempdir().unwrap();
    let url = test_support_git::file_remote_url(remote_dir.path());
    remote_add_with_default(&repo, "origin", url).unwrap();

    write_dangling_ref(tmp.path(), "custom/dangling");

    let selection = all_history_selection();
    let result = push_with_history(&repo, &Selection::root(), None, &selection, &NoopProgress);
    assert!(
        matches!(
            result,
            Err(gat_command::PushError::Setup(
                gat_command::TransferSetupError::History(_)
            ))
        ),
        "push --all-history must fail closed on a dangling ref instead \
         of silently pushing an incomplete selection"
    );
}

/// As [`push_with_all_history_fails_closed_on_a_dangling_ref`], but for
/// `fetch --all-history`.
#[test]
fn fetch_with_all_history_fails_closed_on_a_dangling_ref() {
    common::enter_remote_runtime!();
    let tmp = test_repo();
    let repo = ::test_support::repository(tmp.path());

    std::fs::write(tmp.path().join("a.bin"), b"a").unwrap();
    add(&repo, &[PathBuf::from("a.bin")], &NoopProgress).unwrap();
    commit_all(tmp.path(), "add a.bin");

    let remote_dir = tempfile::tempdir().unwrap();
    let url = test_support_git::file_remote_url(remote_dir.path());
    remote_add_with_default(&repo, "origin", url).unwrap();
    push(&repo, None, None, &NoopProgress).unwrap();

    write_dangling_ref(tmp.path(), "custom/dangling");

    let selection = all_history_selection();
    let result = fetch_history(&repo, &Selection::root(), None, &selection, &NoopProgress);
    assert!(
        matches!(
            result,
            Err(gat_command::FetchError::Setup(
                gat_command::TransferSetupError::History(_)
            ))
        ),
        "fetch --all-history must fail closed on a dangling ref instead \
         of silently fetching an incomplete selection"
    );
}

/// As [`push_with_all_history_fails_closed_on_a_dangling_ref`], but for
/// `pull --all-history`'s historical-prefetch phase.
#[test]
fn pull_with_all_history_fails_closed_on_a_dangling_ref() {
    common::enter_remote_runtime!();
    let tmp = test_repo();
    let repo = ::test_support::repository(tmp.path());

    std::fs::write(tmp.path().join("a.bin"), b"a").unwrap();
    add(&repo, &[PathBuf::from("a.bin")], &NoopProgress).unwrap();
    commit_all(tmp.path(), "add a.bin");

    let remote_dir = tempfile::tempdir().unwrap();
    let url = test_support_git::file_remote_url(remote_dir.path());
    remote_add_with_default(&repo, "origin", url).unwrap();
    push(&repo, None, None, &NoopProgress).unwrap();

    write_dangling_ref(tmp.path(), "custom/dangling");

    let selection = all_history_selection();
    let desired_op = DesiredOperation::acquire(&repo, &NoopProgress).unwrap();
    let result = pull_selected(
        desired_op,
        Selection::root(),
        None,
        Some(selection),
        &NoopProgress,
    );
    assert!(
        matches!(
            result,
            Err(gat_command::SyncError::Fetch(ref fetch))
                if matches!(**fetch, gat_command::FetchError::Setup(gat_command::TransferSetupError::History(_)))
        ),
        "pull --all-history must fail closed on a dangling ref instead \
         of silently prefetching an incomplete selection"
    );
}

/// As [`push_with_all_history_fails_closed_on_a_dangling_ref`], but for
/// `gat status --remote --all-history`.
#[test]
fn remote_status_with_all_history_fails_closed_on_a_dangling_ref() {
    common::enter_remote_runtime!();
    let tmp = test_repo();
    let repo = ::test_support::repository(tmp.path());

    std::fs::write(tmp.path().join("a.bin"), b"a").unwrap();
    add(&repo, &[PathBuf::from("a.bin")], &NoopProgress).unwrap();
    commit_all(tmp.path(), "add a.bin");

    let remote_dir = tempfile::tempdir().unwrap();
    let url = test_support_git::file_remote_url(remote_dir.path());
    remote_add_with_default(&repo, "origin", url).unwrap();

    write_dangling_ref(tmp.path(), "custom/dangling");

    let selection = all_history_selection();
    let result = gat_command::remote_status(
        &repo,
        gat_command::TransferRequest {
            selection: Selection::root().into(),
            remote: None,
            history: Some(selection),
        },
        &NoopProgress,
    );
    assert!(
        matches!(
            result,
            Err(gat_command::RemoteStatusError::Setup(
                gat_command::TransferSetupError::History(_)
            ))
        ),
        "status --remote --all-history must fail closed on a dangling \
         ref instead of silently reporting an incomplete selection"
    );
}

#[test]
fn fetch_reports_remote_open_failure_without_counting_a_download() {
    common::enter_remote_runtime!();
    let tmp = test_repo();
    let repo = ::test_support::repository(tmp.path());
    std::fs::write(
        tmp.path().join("gat.yaml"),
        "remotes:\n  default: origin\n  origin:\n    url: '${GAT_TEST_UNSET_REMOTE}'\n",
    )
    .unwrap();
    std::fs::write(tmp.path().join("object.bin"), b"payload").unwrap();
    add(&repo, &[PathBuf::from("object.bin")], &NoopProgress).unwrap();
    std::fs::remove_dir_all(cache_path(&repo)).unwrap();

    let progress = RecordingProgress::new();
    assert!(fetch_current(&repo, &Selection::root(), None, &progress).is_err());
    let task = progress.only(ProgressOperation::Fetching);
    assert_eq!(task.position, 0);
}
