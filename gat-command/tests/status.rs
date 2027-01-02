mod common;

#[cfg(unix)]
use common::commit_all;
use common::{RecordingProgress, add_paths, git, repository};
use gat_command::{
    ComparisonError, LsFilesError, RequestedSelection, StatusOutcome, ls_files, status,
};
use gat_core::lexical_path::{GatPath, GatSubpath};
use gat_core::progress::{
    ActivityBackend, NoopProgress, ProgressActivity, ProgressOperation, ProgressReporter,
    ProgressSpec, ProgressTask, ProgressUnit,
};
use gat_core::selection::Selection;
use gat_engine::Repository;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

fn scoped_selection(path: &Path) -> Selection {
    Selection::from_scope_patterns(GatSubpath::normalize(path).unwrap(), Vec::new(), Vec::new())
}

fn run_status(
    repo: &Repository,
    selection: Selection,
    progress: &dyn gat_core::progress::ProgressReporter,
) -> Result<StatusOutcome, ComparisonError> {
    status(repo, &selection.into(), progress)
}

fn run_ls_files(
    repo: &Repository,
    selection: Selection,
    progress: &dyn gat_core::progress::ProgressReporter,
) -> Result<Vec<GatPath>, LsFilesError> {
    let (_, entries) = ls_files(repo, &selection.into(), progress, None)?;
    Ok(entries.entries().map(|row| row.path.to_owned()).collect())
}

/// Cancels the invocation as soon as a task reports finished work.
#[derive(Clone)]
struct CancelOnProgress {
    cancellation: gat_engine::TransferCancellation,
    completed: Arc<AtomicU64>,
}

impl ActivityBackend for CancelOnProgress {
    fn inc(&self, delta: u64) {
        self.completed.fetch_add(delta, Ordering::Relaxed);
        self.cancellation.cancel();
    }

    fn set_activity(&self, _activity: &ProgressActivity) {}

    fn finish(&self) {}
}

impl ProgressReporter for CancelOnProgress {
    fn begin(&self, _spec: ProgressSpec) -> ProgressTask {
        ProgressTask::from_backend(Arc::new(self.clone()))
    }
}

#[test]
fn read_only_reports_stop_at_the_next_entry_after_cancellation() {
    let (temp, repo) = repository();
    let paths = ["a.bin", "b.bin", "c.bin"].map(PathBuf::from);
    for path in &paths {
        std::fs::write(temp.path().join(path), b"payload").unwrap();
    }
    add_paths(&repo, &paths);
    let cancellable = || {
        let invocation = gat_engine::Invocation::from_pairs([] as [(&str, &str); 0]).unwrap();
        let progress = CancelOnProgress {
            cancellation: invocation.cancellation(),
            completed: Arc::default(),
        };
        (invocation.repository_at(temp.path().to_owned()), progress)
    };

    let (repo, progress) = cancellable();
    let error = ls_files(&repo, &RequestedSelection::Configured, &progress, Some(1)).unwrap_err();
    assert!(matches!(
        error,
        LsFilesError::Snapshot(error) if error.kind() == &gat_engine::RepoSnapshotErrorKind::Cancelled
    ));
    assert_eq!(progress.completed.load(Ordering::Relaxed), 1);

    let (repo, progress) = cancellable();
    assert!(matches!(
        status(&repo, &RequestedSelection::Configured, &progress).unwrap_err(),
        ComparisonError::Repository(gat_engine::RepositoryError::Cancelled)
    ));
}

#[test]
fn a_named_selection_is_read_from_the_configuration_the_command_uses() {
    let (temp, repo) = repository();
    for path in ["a.bin", "b.bin"] {
        std::fs::write(temp.path().join(path), path).unwrap();
    }
    add_paths(&repo, &[PathBuf::from("a.bin"), PathBuf::from("b.bin")]);
    std::fs::write(
        temp.path().join("gat.yaml"),
        "selections:\n  one:\n    path: a.bin\n",
    )
    .unwrap();
    let one = RequestedSelection::Named("one".into());
    let loads = gat_engine::test_support::config_loads;

    let before = loads();
    let StatusOutcome::WorkingTree { rows, .. } = status(&repo, &one, &NoopProgress).unwrap()
    else {
        panic!("expected rows")
    };
    assert_eq!(rows.entries().len(), 1);
    assert_eq!(loads() - before, 1);

    let before = loads();
    let (_, listed) = ls_files(&repo, &one, &NoopProgress, None).unwrap();
    assert_eq!(listed.total(), 1);
    assert_eq!(loads() - before, 1);
}

#[cfg(unix)]
#[test]
fn status_reports_a_symlinked_gat_lock_as_a_local_state_error() {
    let (temp, repo) = repository();
    std::fs::write(temp.path().join("a.bin"), b"payload").unwrap();
    add_paths(&repo, &[PathBuf::from("a.bin")]);
    commit_all(temp.path(), "add a.bin");

    let target = tempfile::tempdir().unwrap();
    std::fs::write(target.path().join("gat.lock"), "").unwrap();
    std::fs::remove_file(temp.path().join("gat.lock")).unwrap();
    std::os::unix::fs::symlink(target.path().join("gat.lock"), temp.path().join("gat.lock"))
        .unwrap();

    let error = run_status(&repo, Selection::root(), &NoopProgress).unwrap_err();
    assert!(matches!(
        error,
        ComparisonError::Snapshot(source)
            if matches!(source.kind(), gat_engine::RepoSnapshotErrorKind::Lock(gat_engine::LockFailureKind::UnsupportedFileType))
    ));
}

#[test]
fn status_with_path_filter_restricts_output() {
    let (temp, repo) = repository();
    std::fs::write(temp.path().join("a.bin"), b"a").unwrap();
    std::fs::write(temp.path().join("b.bin"), b"b").unwrap();
    add_paths(&repo, &[PathBuf::from("a.bin"), PathBuf::from("b.bin")]);

    let outcome = run_status(&repo, scoped_selection(Path::new("a.bin")), &NoopProgress).unwrap();
    let StatusOutcome::WorkingTree { rows, .. } = outcome else {
        panic!("expected working tree status");
    };
    assert_eq!(
        rows.entries()
            .map(|row| row.path.to_string())
            .collect::<Vec<_>>(),
        vec!["a.bin"]
    );
}

#[test]
fn ls_files_lists_uncommitted_tracked_files() {
    let (temp, repo) = repository();
    std::fs::write(temp.path().join("big.bin"), b"payload").unwrap();
    add_paths(&repo, &[PathBuf::from("big.bin")]);

    let paths = run_ls_files(&repo, Selection::root(), &NoopProgress).unwrap();
    assert_eq!(paths, vec!["big.bin"]);
}

#[test]
fn ls_files_path_filter_matches_a_tracked_file_missing_on_disk() {
    let (temp, repo) = repository();
    std::fs::create_dir_all(temp.path().join("data")).unwrap();
    std::fs::write(temp.path().join("data/nested.bin"), b"payload").unwrap();
    add_paths(&repo, &[PathBuf::from("data/nested.bin")]);
    std::fs::remove_file(temp.path().join("data/nested.bin")).unwrap();

    let paths = run_ls_files(
        &repo,
        scoped_selection(Path::new("data\\nested.bin")),
        &NoopProgress,
    )
    .unwrap();
    assert_eq!(paths, vec!["data/nested.bin"]);
}

#[test]
fn status_in_a_fresh_clone_reports_all_missing_objects_without_creating_a_cache() {
    let (source, publisher) = repository();
    for path in ["a.bin", "b.bin"] {
        std::fs::write(source.path().join(path), path).unwrap();
    }
    add_paths(
        &publisher,
        &[PathBuf::from("a.bin"), PathBuf::from("b.bin")],
    );
    let (temp, repo) = repository();
    std::fs::copy(source.path().join("gat.lock"), temp.path().join("gat.lock")).unwrap();
    let progress = RecordingProgress::new();

    let outcome = run_status(&repo, Selection::root(), &progress).unwrap();
    let StatusOutcome::WorkingTree { rows, .. } = outcome else {
        panic!("expected working tree status");
    };
    assert_eq!(rows.entries().len(), 2);
    assert!(
        rows.entries()
            .all(|row| row.change.cache_presence() == Some(gat_command::CachePresence::Missing))
    );
    assert_eq!(
        progress.only(ProgressOperation::InspectingCache).position,
        2
    );
    assert!(!temp.path().join(".gat").exists());
}

#[test]
fn status_borrows_mount_names_from_its_own_snapshot() {
    let (temp, repo) = repository();
    std::fs::create_dir(temp.path().join("assets")).unwrap();
    std::fs::write(temp.path().join("assets/a.bin"), b"a").unwrap();
    add_paths(&repo, &[PathBuf::from("assets/a.bin")]);
    let read = || run_status(&repo, Selection::root(), &NoopProgress).unwrap();
    let mount = |target| {
        std::fs::write(
            temp.path().join("gat.yaml"),
            format!("mounts:\n  models:\n    url: ../source\n    target: {target}\n"),
        )
        .unwrap();
    };
    let original = read();
    mount("other");
    assert_eq!(original, read());
    mount("assets");
    let mounted = read();
    mount("another");
    assert_ne!(original, mounted);
    let StatusOutcome::WorkingTree { rows, .. } = mounted else {
        panic!("expected working tree status");
    };
    let path = rows.entries().next().unwrap().path;
    assert_eq!(rows.mount_for_path(path).unwrap().as_str(), "models");
}

#[test]
fn status_preserves_lexical_order_after_parallel_cache_annotation() {
    let (temp, repo) = repository();
    let mut names = (0..64)
        .map(|index| format!("file{index:02}.bin"))
        .collect::<Vec<_>>();
    for name in &names {
        std::fs::write(temp.path().join(name), name.as_bytes()).unwrap();
    }
    let paths = names.iter().map(PathBuf::from).collect::<Vec<_>>();
    add_paths(&repo, &paths);

    let outcome = run_status(&repo, Selection::root(), &NoopProgress).unwrap();
    let StatusOutcome::WorkingTree { rows, .. } = outcome else {
        panic!("expected working tree status");
    };
    let observed = rows
        .entries()
        .map(|row| row.path.to_string())
        .collect::<Vec<_>>();
    names.sort();
    assert_eq!(observed, names);
}

#[test]
fn status_reports_sequential_acquisition_comparison_and_cache_progress() {
    let (temp, repo) = repository();
    std::fs::write(temp.path().join("a.bin"), b"a").unwrap();
    add_paths(&repo, &[PathBuf::from("a.bin")]);
    let progress = RecordingProgress::new();

    run_status(&repo, Selection::root(), &progress).unwrap();

    assert_eq!(
        progress.operations(),
        vec![
            ProgressOperation::LoadingState,
            ProgressOperation::ComparingState,
            ProgressOperation::InspectingCache,
        ]
    );
    for operation in [
        ProgressOperation::LoadingState,
        ProgressOperation::ComparingState,
    ] {
        let task = progress.only(operation);
        assert_eq!(task.total, None);
        assert!(task.finished);
    }
    assert_eq!(progress.max_active_tasks(), 1);
    let task = progress.only(ProgressOperation::InspectingCache);
    assert_eq!(task.unit, Some(ProgressUnit::Entries));
    assert_eq!(task.total, Some(1));
    assert_eq!(task.position, 1);
    assert!(task.finished);
}

#[test]
fn ls_files_advances_one_open_ended_progress_item_per_path() {
    let (temp, repo) = repository();
    for name in ["a.bin", "b.bin", "c.bin"] {
        std::fs::write(temp.path().join(name), name.as_bytes()).unwrap();
    }
    add_paths(
        &repo,
        &[
            PathBuf::from("a.bin"),
            PathBuf::from("b.bin"),
            PathBuf::from("c.bin"),
        ],
    );
    let progress = RecordingProgress::new();

    let paths = run_ls_files(&repo, Selection::root(), &progress).unwrap();

    assert_eq!(paths.len(), 3);
    let task = progress.only(ProgressOperation::LoadingState);
    assert_eq!(task.unit, Some(ProgressUnit::Entries));
    assert_eq!(task.total, None);
    assert_eq!(task.position, 3);
    assert!(task.finished);
}

#[test]
fn status_finishes_comparison_progress_when_staged_lock_validation_fails() {
    let (temp, repo) = repository();
    std::fs::write(temp.path().join("a.bin"), b"a").unwrap();
    add_paths(&repo, &[PathBuf::from("a.bin")]);
    let lock_path = temp.path().join("gat.lock");
    let valid = std::fs::read(&lock_path).unwrap();
    std::fs::write(&lock_path, b"invalid lock\n").unwrap();
    git(temp.path(), &["add", "gat.lock"]);
    std::fs::write(&lock_path, valid).unwrap();
    let progress = RecordingProgress::new();

    let error = run_status(&repo, Selection::root(), &progress).unwrap_err();

    assert!(matches!(error, ComparisonError::Compare(_)));
    assert!(progress.only(ProgressOperation::ComparingState).finished);
    assert!(
        !progress
            .operations()
            .contains(&ProgressOperation::InspectingCache)
    );
    assert_eq!(progress.max_active_tasks(), 1);
}
