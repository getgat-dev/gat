use crate::{gp, layout, matching_lock_shape};
use ::test_support::add;
#[cfg(unix)]
use gat_core::lock::Lock;
use gat_core::lock::{LockShardId, LockShardLevels};
use gat_core::progress::NoopProgress;
use gat_engine::Repository as Repo;
use std::path::{Path, PathBuf};
use test_support::git_repo_with_initial_commit as test_repo;

type MoveError = gat_command::MoveError;
type MoveOutcome = gat_command::MoveOutcome;
type Result<T> = std::result::Result<T, MoveError>;

fn mv(repo: &Repo, src: &Path, dst: &Path, force: bool) -> Result<MoveOutcome> {
    mv_with_progress(repo, src, dst, force, &NoopProgress)
}

fn mv_with_progress(
    repo: &Repo,
    src: &Path,
    dst: &Path,
    force: bool,
    progress: &dyn gat_core::progress::ProgressReporter,
) -> Result<MoveOutcome> {
    gat_command::move_path(
        repo,
        gat_command::MoveRequest {
            src: gat_core::lexical_path::GatPath::normalize(src).expect("valid source path"),
            dst: gat_core::lexical_path::GatPath::normalize(dst).expect("valid destination path"),
            force,
        },
        progress,
    )
}

#[test]
fn mv_rejects_infrastructure_before_touching_the_worktree_or_lock() {
    let tmp = test_repo();
    let repo = ::test_support::repository(tmp.path());
    let src = Path::new("a.bin");
    std::fs::write(tmp.path().join(src), b"payload").unwrap();
    add(&repo, &[src.to_owned()], &NoopProgress).unwrap();
    let read = |name: &str| std::fs::read(tmp.path().join(name)).unwrap();
    let ignore = read(".gitignore");
    let lock = read("gat.lock");

    for dst in [
        ".gitignore",
        ".GITIGNORE",
        "Gat.Lock/ab.tsv",
        ".gatignore",
        "gat.lock/46.tsv",
        "gat.yaml",
        ".git/config",
        "vendor/.GiT/config",
        ".gat/state",
    ] {
        for force in [false, true] {
            assert!(
                matches!(
                    mv(&repo, src, Path::new(dst), force),
                    Err(MoveError::Path(
                        gat_engine::WorktreePathError::ForbiddenInfrastructurePath { .. }
                    ))
                ),
                "{dst} force={force}"
            );
        }
    }
    assert_eq!(read("a.bin"), b"payload");
    assert_eq!(read(".gitignore"), ignore);
    assert_eq!(read("gat.lock"), lock);
}

#[test]
fn mv_cannot_move_infrastructure_named_in_an_existing_lock() {
    let tmp = test_repo();
    let repo = ::test_support::repository(tmp.path());
    let ignore = tmp.path().join(".gitignore");
    std::fs::write(&ignore, b"# user settings\n").unwrap();
    let mut lock = gat_core::lock::Lock::default();
    lock.upsert(gp(".gitignore"), gat_core::oid::Oid::from_bytes([1; 32]));
    repo.publish_lock_fixture(&lock).unwrap();

    let result = mv(&repo, Path::new(".gitignore"), Path::new("other"), true);
    assert!(matches!(
        result,
        Err(MoveError::Path(
            gat_engine::WorktreePathError::ForbiddenInfrastructurePath { .. }
        ))
    ));
    assert_eq!(std::fs::read(ignore).unwrap(), b"# user settings\n");
    assert!(!tmp.path().join("other").exists());
    assert_eq!(
        gat_io::LockStore::load_repository(&layout(tmp.path()))
            .unwrap()
            .entries,
        lock.entries
    );
}

#[test]
fn mv_gitignore_failure_reports_completed_move_and_retry_cannot_resume() {
    let tmp = test_repo();
    let repo = ::test_support::repository(tmp.path());
    std::fs::write(tmp.path().join("a.bin"), b"payload").unwrap();
    add(&repo, &[PathBuf::from("a.bin")], &NoopProgress).unwrap();
    let gitignore = tmp.path().join(".gitignore");
    std::fs::remove_file(&gitignore).unwrap();
    std::fs::create_dir(&gitignore).unwrap();

    let error = mv(&repo, Path::new("a.bin"), Path::new("b.bin"), false).unwrap_err();
    assert!(matches!(error, MoveError::Published { source, .. }
        if matches!(*source, gat_engine::RepositoryMutationError::ReconcileGitIgnore { .. })));
    assert!(!tmp.path().join("a.bin").exists());
    assert_eq!(std::fs::read(tmp.path().join("b.bin")).unwrap(), b"payload");
    let lock = gat_io::LockStore::load_repository(&layout(tmp.path())).unwrap();
    assert_eq!(lock.entries.len(), 1);
    assert_eq!(lock.entries[0].path, "b.bin");
    let materialized = gat_engine::test_support::load_materialized_for_test(&repo).unwrap();
    assert_eq!(materialized.entries.len(), 1);
    assert_eq!(materialized.entries[0].path, "b.bin");
    assert!(matches!(
        mv(&repo, Path::new("a.bin"), Path::new("b.bin"), false),
        Err(MoveError::SourceNotTracked { .. })
    ));
    assert!(gitignore.is_dir());
}

fn tracked(root: &Path) -> Vec<String> {
    let lock = gat_io::LockStore::load_repository(&layout(root)).unwrap();
    let mut paths: Vec<_> = lock
        .entries
        .iter()
        .map(|entry| entry.path.to_string())
        .collect();
    paths.sort_unstable();
    paths
}

/// The source shard already lost its row when the destination shard fails.
#[test]
fn mv_that_fails_between_two_shards_leaves_the_lock_and_the_file_at_the_source() {
    let tmp = test_repo();
    let repo = ::test_support::repository(tmp.path());
    let levels = LockShardLevels::new(1).unwrap();
    let mut config = repo.load_config().unwrap();
    config.lock.shard_levels = Some(levels);
    repo.write_config_fixture(&config).unwrap();
    let shard = |path: &str| LockShardId::for_path(&gp(path), levels);
    let other = |prefix: &str, fits: &dyn Fn(LockShardId) -> bool| {
        (0..1000)
            .map(|n| format!("{prefix}{n}.bin"))
            .find(|path| fits(shard(path)))
            .unwrap()
    };
    let source = shard("a.bin");
    let kept = other("kept", &|id| id == source);
    let dst = other("moved", &|id| id > source);
    for path in ["a.bin", &kept] {
        std::fs::write(tmp.path().join(path), path).unwrap();
        add(&repo, &[PathBuf::from(path)], &NoopProgress).unwrap();
    }

    // One worker renames the shards in order on the thread of the fault.
    let error = rayon::ThreadPoolBuilder::new()
        .num_threads(1)
        .build()
        .unwrap()
        .install(|| {
            let _fault = gat_core::fault::armed(&format!("publishing {}", shard(&dst)));
            mv(&repo, Path::new("a.bin"), Path::new(&dst), false).unwrap_err()
        });
    assert!(matches!(error, MoveError::RolledBack { .. }), "{error:?}");
    assert_eq!(std::fs::read(tmp.path().join("a.bin")).unwrap(), b"a.bin");
    assert!(!tmp.path().join(&dst).exists());
    assert_eq!(tracked(tmp.path()), ["a.bin", &kept]);

    mv(&repo, Path::new("a.bin"), Path::new(&dst), false).unwrap();
    assert_eq!(tracked(tmp.path()), [kept, dst]);
}

#[test]
fn mv_whose_state_commit_fails_leaves_the_lock_and_the_file_at_the_destination() {
    let tmp = test_repo();
    let repo = ::test_support::repository(tmp.path());
    std::fs::write(tmp.path().join("a.bin"), b"payload").unwrap();
    add(&repo, &[PathBuf::from("a.bin")], &NoopProgress).unwrap();
    // Deferred constraints are checked by the commit.
    let state = rusqlite::Connection::open(tmp.path().join(".gat/state/state.sqlite3")).unwrap();
    state
        .execute_batch(
            "CREATE TABLE parent (id INTEGER PRIMARY KEY);
             CREATE TABLE child (id REFERENCES parent DEFERRABLE INITIALLY DEFERRED);
             CREATE TRIGGER reject_commit AFTER DELETE ON state
             BEGIN INSERT INTO child VALUES (1); END;",
        )
        .unwrap();

    let error = mv(&repo, Path::new("a.bin"), Path::new("b.bin"), false).unwrap_err();
    assert!(
        matches!(&error, MoveError::Published { source, .. }
            if source.lock_outcome() == gat_engine::LockOutcome::Published),
        "{error:?}"
    );
    assert!(!tmp.path().join("a.bin").exists());
    assert_eq!(std::fs::read(tmp.path().join("b.bin")).unwrap(), b"payload");
    assert_eq!(tracked(tmp.path()), ["b.bin"]);
}

#[test]
fn mv_renames_a_tracked_file_updating_lock_and_disk() {
    let tmp = test_repo();
    let repo = ::test_support::repository(tmp.path());
    std::fs::write(tmp.path().join("a.bin"), b"payload").unwrap();
    add(&repo, &[PathBuf::from("a.bin")], &NoopProgress).unwrap();

    mv(&repo, Path::new("a.bin"), Path::new("b.bin"), false).unwrap();

    assert!(!tmp.path().join("a.bin").exists());
    assert_eq!(std::fs::read(tmp.path().join("b.bin")).unwrap(), b"payload");
    let lock = gat_io::LockStore::load_repository(&layout(tmp.path())).unwrap();
    assert_eq!(lock.entries.len(), 1);
    assert_eq!(lock.entries[0].path, "b.bin");
    let gitignore = std::fs::read_to_string(tmp.path().join(".gitignore")).unwrap();
    assert!(gitignore.contains("b.bin"));
    assert!(!gitignore.contains("a.bin"));
}

/// A flat `gat.lock` mutation must take the same sparse,
/// touched-shard-scoped pipeline as a sharded one (flat is
/// the degenerate one-shard case, not a separate implementation).
/// Asserts `mv` on a flat repo publishes exactly one shard identity,
/// keyed by the `"gat.lock"` sentinel, and that `gat.lock` stays a
/// plain file rather than becoming a `gat.lock/` directory.
#[test]
fn mv_in_a_flat_repo_uses_the_sparse_pipeline_and_stays_a_single_file() {
    let tmp = test_repo();
    let repo = ::test_support::repository(tmp.path());
    assert!(
        matching_lock_shape(&repo, tmp.path()).unwrap().is_none(),
        "nothing tracked yet"
    );
    std::fs::write(tmp.path().join("a.bin"), b"payload").unwrap();
    add(&repo, &[PathBuf::from("a.bin")], &NoopProgress).unwrap();
    assert_eq!(
        matching_lock_shape(&repo, tmp.path()).unwrap(),
        Some(gat_core::lock::LockShardLevels::FLAT)
    );

    mv(&repo, Path::new("a.bin"), Path::new("b.bin"), false).unwrap();

    assert!(
        tmp.path().join("gat.lock").is_file(),
        "flat mv must publish a single gat.lock file, never a gat.lock/ directory"
    );
    let lock = gat_io::LockStore::load_repository(&layout(tmp.path())).unwrap();
    assert_eq!(lock.entries.len(), 1);
    assert_eq!(lock.entries[0].path, "b.bin");

    let mut store = gat_io::StateStore::open(&layout(tmp.path())).unwrap();
    gat_engine::test_support::refresh_desired_index(&repo, &mut store).unwrap();
    let shard_ids = gat_io::state_shard_ids_for_test(&store).unwrap();
    assert_eq!(
        shard_ids,
        vec![gat_core::lock::LockShardId::flat()],
        "flat desired rows must all share one logical shard id"
    );
    assert_eq!(
        store
            .desired_rows(gat_io::DesiredQuery::all())
            .unwrap()
            .len(),
        1
    );
}

/// `gat mv` must keep materialized state consistent with the new path, or a later `gat sync` would
/// see `(None, Some(prior))` for the old path (spurious removal) and
/// `(Some(desired), None)` for the new one (spurious re-materialize).
#[test]
fn mv_moves_materialized_state_to_the_new_path() {
    let tmp = test_repo();
    let repo = ::test_support::repository(tmp.path());
    std::fs::write(tmp.path().join("a.bin"), b"payload").unwrap();
    add(&repo, &[PathBuf::from("a.bin")], &NoopProgress).unwrap();
    ::test_support::sync(&repo, &NoopProgress).unwrap();

    mv(&repo, Path::new("a.bin"), Path::new("b.bin"), false).unwrap();

    let materialized = gat_engine::test_support::load_materialized_for_test(&repo).unwrap();
    assert!(materialized.entries.iter().all(|e| e.path != "a.bin"));
    assert!(materialized.entries.iter().any(|e| e.path == "b.bin"));

    let outcome = ::test_support::sync(&repo, &NoopProgress).unwrap();
    assert!(
        outcome.outcome.is_clean(),
        "sync after `mv` must be a no-op, not schedule a removal/re-materialize: {outcome:?}"
    );
    assert_eq!(std::fs::read(tmp.path().join("b.bin")).unwrap(), b"payload");
}

#[test]
fn mv_renames_a_tracked_directory_and_all_nested_entries() {
    let tmp = test_repo();
    let repo = ::test_support::repository(tmp.path());
    std::fs::create_dir_all(tmp.path().join("data/nested")).unwrap();
    std::fs::write(tmp.path().join("data/a.bin"), b"a").unwrap();
    std::fs::write(tmp.path().join("data/nested/b.bin"), b"b").unwrap();
    add(&repo, &[PathBuf::from("data")], &NoopProgress).unwrap();

    mv(&repo, Path::new("data"), Path::new("renamed"), false).unwrap();

    assert!(!tmp.path().join("data").exists());
    assert_eq!(
        std::fs::read(tmp.path().join("renamed/a.bin")).unwrap(),
        b"a"
    );
    assert_eq!(
        std::fs::read(tmp.path().join("renamed/nested/b.bin")).unwrap(),
        b"b"
    );
    let mut paths: Vec<String> =
        gat_io::LockStore::load_repository(&gat_io::RepositoryLayout::at(tmp.path().to_path_buf()))
            .unwrap()
            .entries
            .into_iter()
            .map(|e| e.path.to_string())
            .collect();
    paths.sort();
    assert_eq!(paths, vec!["renamed/a.bin", "renamed/nested/b.bin"]);
}

#[test]
fn mv_on_an_untracked_path_errors() {
    let tmp = test_repo();
    let repo = ::test_support::repository(tmp.path());
    std::fs::write(tmp.path().join("a.bin"), b"payload").unwrap();
    let err = mv(&repo, Path::new("a.bin"), Path::new("b.bin"), false).unwrap_err();
    assert!(
        matches!(err, MoveError::SourceNotTracked { ref path } if path == "a.bin"),
        "expected MoveError::SourceNotTracked, got: {err:?}"
    );
}

/// Without `--force`, an existing (untracked) destination must cause the
/// whole operation to fail closed, leaving both files' bytes and
/// `gat.lock` untouched -- `std::fs::rename` alone would silently
/// replace `b.bin` on platforms where that's the OS's semantics.
#[test]
fn mv_without_force_refuses_to_replace_an_existing_untracked_destination() {
    let tmp = test_repo();
    let repo = ::test_support::repository(tmp.path());
    std::fs::write(tmp.path().join("a.bin"), b"source").unwrap();
    add(&repo, &[PathBuf::from("a.bin")], &NoopProgress).unwrap();
    std::fs::write(tmp.path().join("b.bin"), b"destination").unwrap();

    let err = mv(&repo, Path::new("a.bin"), Path::new("b.bin"), false).unwrap_err();
    assert!(
        matches!(&err, MoveError::Worktree(error)
            if matches!(**error, gat_engine::WorktreeMoveError::DestinationExists { .. })),
        "expected WorktreeMoveError::DestinationExists, got: {err:?}"
    );

    assert_eq!(std::fs::read(tmp.path().join("a.bin")).unwrap(), b"source");
    assert_eq!(
        std::fs::read(tmp.path().join("b.bin")).unwrap(),
        b"destination"
    );
    let entries = gat_io::LockStore::load_repository(&layout(tmp.path()))
        .unwrap()
        .entries;
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].path, "a.bin");
}

/// `--force` explicitly permits replacing an existing destination
/// file.
#[test]
fn mv_with_force_replaces_an_existing_untracked_destination() {
    let tmp = test_repo();
    let repo = ::test_support::repository(tmp.path());
    std::fs::write(tmp.path().join("a.bin"), b"source").unwrap();
    add(&repo, &[PathBuf::from("a.bin")], &NoopProgress).unwrap();
    std::fs::write(tmp.path().join("b.bin"), b"destination").unwrap();

    mv(&repo, Path::new("a.bin"), Path::new("b.bin"), true).unwrap();

    assert!(!tmp.path().join("a.bin").exists());
    assert_eq!(std::fs::read(tmp.path().join("b.bin")).unwrap(), b"source");
    let entries = gat_io::LockStore::load_repository(&layout(tmp.path()))
        .unwrap()
        .entries;
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].path, "b.bin");
}

/// A collision with an existing Gat-tracked destination must be
/// rejected without `--force`, and cleanly replaced (old row and
/// materialized-state ownership removed, no duplicate/stale rows)
/// under `--force`.
#[test]
fn mv_destination_collision_with_a_tracked_row_requires_force_and_cleans_up_ownership() {
    let tmp = test_repo();
    let repo = ::test_support::repository(tmp.path());
    std::fs::write(tmp.path().join("a.bin"), b"source").unwrap();
    std::fs::write(tmp.path().join("b.bin"), b"destination").unwrap();
    add(
        &repo,
        &[PathBuf::from("a.bin"), PathBuf::from("b.bin")],
        &NoopProgress,
    )
    .unwrap();
    ::test_support::sync(&repo, &NoopProgress).unwrap();

    let err = mv(&repo, Path::new("a.bin"), Path::new("b.bin"), false).unwrap_err();
    let msg = format!("{err:#}");
    assert!(
        msg.contains("already tracked") && msg.contains("--force"),
        "expected an actionable already-tracked/--force error, got: {msg}"
    );
    assert!(
        matches!(err, MoveError::DestinationTracked { .. }),
        "expected MoveError::DestinationTracked, got: {err:?}"
    );
    assert_eq!(std::fs::read(tmp.path().join("a.bin")).unwrap(), b"source");
    assert_eq!(
        std::fs::read(tmp.path().join("b.bin")).unwrap(),
        b"destination"
    );
    let entries = gat_io::LockStore::load_repository(&layout(tmp.path()))
        .unwrap()
        .entries;
    assert_eq!(entries.len(), 2);

    mv(&repo, Path::new("a.bin"), Path::new("b.bin"), true).unwrap();

    assert!(!tmp.path().join("a.bin").exists());
    assert_eq!(std::fs::read(tmp.path().join("b.bin")).unwrap(), b"source");
    let entries = gat_io::LockStore::load_repository(&layout(tmp.path()))
        .unwrap()
        .entries;
    assert_eq!(
        entries.len(),
        1,
        "old b.bin row must not linger: {entries:?}"
    );
    assert_eq!(entries[0].path, "b.bin");
    let materialized = gat_engine::test_support::load_materialized_for_test(&repo).unwrap();
    assert_eq!(
        materialized.entries.len(),
        1,
        "old b.bin materialized ownership must be forgotten: {:?}",
        materialized.entries
    );
    assert_eq!(materialized.entries[0].path, "b.bin");
}

#[test]
#[cfg(unix)]
fn mv_in_a_sharded_repo_only_rewrites_the_old_and_new_shard_files() {
    use std::collections::HashMap;

    let tmp = test_repo();
    let repo = ::test_support::repository(tmp.path());
    let mut cfg = repo.load_config().unwrap();
    cfg.lock.shard_levels = Some(gat_core::lock::LockShardLevels::new(2).unwrap());
    repo.write_config_fixture(&cfg).unwrap();
    let mut paths = Vec::new();
    for i in 0..40 {
        let path = format!("file-{i}.bin");
        std::fs::write(tmp.path().join(&path), format!("payload-{i}")).unwrap();
        paths.push(PathBuf::from(path));
    }
    add(&repo, &paths, &NoopProgress).unwrap();

    let io_layout = layout(tmp.path());
    let before: HashMap<_, _> = gat_io::lock_test_support::shard_inodes(&io_layout).unwrap();
    let src = "file-0.bin";
    let src_shard = LockShardId::for_path(&gp(src), LockShardLevels::new(2).unwrap());
    let dst = (0..200)
        .map(|i| format!("renamed-{i}/file-0.bin"))
        .find(|candidate| {
            LockShardId::for_path(&gp(candidate), LockShardLevels::new(2).unwrap()) != src_shard
        })
        .unwrap();
    let dst_shard = LockShardId::for_path(&gp(&dst), LockShardLevels::new(2).unwrap());

    mv(&repo, Path::new(src), Path::new(&dst), false).unwrap();

    for (shard_id, ino_after) in gat_io::lock_test_support::shard_inodes(&io_layout).unwrap() {
        if shard_id == src_shard {
            assert_ne!(before[&shard_id], ino_after);
        } else if shard_id == dst_shard {
            assert!(
                before.get(&shard_id).is_none_or(|ino| *ino != ino_after),
                "destination shard should be new or rewritten"
            );
        } else {
            assert_eq!(before[&shard_id], ino_after);
        }
    }
    let lock = gat_io::LockStore::load_repository(&layout(tmp.path())).unwrap();
    assert!(lock.entries.iter().all(|e| e.path != src));
    assert!(lock.entries.iter().any(|e| e.path == dst));
}

/// Force never introduces implicit Unix-`mv` directory-target
/// semantics: an existing directory at `dst` stays rejected even with
/// `--force`.
#[test]
fn mv_refuses_an_existing_directory_destination_even_with_force() {
    let tmp = test_repo();
    let repo = ::test_support::repository(tmp.path());
    std::fs::write(tmp.path().join("a.bin"), b"payload").unwrap();
    add(&repo, &[PathBuf::from("a.bin")], &NoopProgress).unwrap();
    std::fs::create_dir_all(tmp.path().join("dir")).unwrap();

    let err_no_force = mv(&repo, Path::new("a.bin"), Path::new("dir"), false).unwrap_err();
    let err_force = mv(&repo, Path::new("a.bin"), Path::new("dir"), true).unwrap_err();
    assert!(
        matches!(&err_no_force, MoveError::Worktree(error)
            if matches!(**error, gat_engine::WorktreeMoveError::DestinationIsDirectory { .. })),
        "expected WorktreeMoveError::DestinationIsDirectory, got: {err_no_force:?}"
    );
    assert!(
        matches!(&err_force, MoveError::Worktree(error)
            if matches!(**error, gat_engine::WorktreeMoveError::DestinationIsDirectory { .. })),
        "expected WorktreeMoveError::DestinationIsDirectory even with --force, got: {err_force:?}"
    );
    assert!(tmp.path().join("a.bin").exists());
    assert!(tmp.path().join("dir").is_dir());
}

#[test]
fn mv_refuses_to_touch_a_source_owned_row_or_move_into_a_source_prefix() {
    let tmp = test_repo();
    let repo = ::test_support::repository(tmp.path());
    let mut cfg = repo.load_config().unwrap();
    cfg.mounts.by_name.insert(
        gat_core::name::MountName::from_string("models".to_string()),
        gat_core::config::MountConfig {
            url: "u".to_string().into(),
            target: gp("data/models"),
            path: gat_core::lexical_path::GatSubpath::Root,
            rev: None,
            rev_lock: None,
            include: Vec::new(),
            exclude: Vec::new(),
        },
    );
    repo.write_config_fixture(&cfg).unwrap();

    std::fs::write(tmp.path().join("a.bin"), b"payload").unwrap();
    add(&repo, &[PathBuf::from("a.bin")], &NoopProgress).unwrap();
    // Moving a root-owned file *into* a mount's target must be
    // refused.
    let err = mv(
        &repo,
        Path::new("a.bin"),
        Path::new("data/models/a.bin"),
        false,
    )
    .unwrap_err();
    assert!(
        matches!(err, MoveError::MountOwned(_)),
        "expected MoveError::MountOwned, got: {err:?}"
    );

    // A mount-owned row (as `gat mount pull` would write) must not
    // be movable by `gat mv`.
    let mut lock = gat_io::LockStore::load_repository(&layout(tmp.path())).unwrap();
    lock.upsert(
        gp("data/models/b.bin"),
        gat_core::oid::Oid::from_hex(&"b".repeat(64)).unwrap(),
    );
    repo.publish_lock_fixture(&lock).unwrap();
    let err = mv(
        &repo,
        Path::new("data/models/b.bin"),
        Path::new("c.bin"),
        false,
    )
    .unwrap_err();
    assert!(
        matches!(err, MoveError::MountOwned(_)),
        "expected MoveError::MountOwned, got: {err:?}"
    );
}

#[test]
#[cfg(unix)]
fn mv_refuses_to_move_a_source_through_a_symlinked_ancestor() {
    use std::os::unix::fs::symlink;

    let tmp = test_repo();
    let repo = ::test_support::repository(tmp.path());
    let outside = tempfile::tempdir().unwrap();
    let outside_file = outside.path().join("a.bin");
    std::fs::write(&outside_file, b"outside").unwrap();
    symlink(outside.path(), tmp.path().join("link")).unwrap();

    // Simulate a lock row that points through a symlinked ancestor
    // (e.g. tampered with, or arriving via an untrusted source).
    let mut lock = Lock::default();
    lock.upsert(
        gp("link/a.bin"),
        gat_core::oid::Oid::from_hex(&"a".repeat(64)).unwrap(),
    );
    repo.publish_lock_fixture(&lock).unwrap();

    let err = mv(&repo, Path::new("link/a.bin"), Path::new("b.bin"), false).unwrap_err();
    let msg = format!("{err:#}");
    assert!(
        msg.contains("symlinked ancestor"),
        "expected symlink-ancestor rejection, got: {msg}"
    );
    assert!(
        matches!(err, MoveError::Path(_)),
        "expected MoveError::Path, got: {err:?}"
    );
    assert!(
        outside_file.exists(),
        "file outside the worktree must not be moved"
    );
    assert!(!tmp.path().join("b.bin").exists());
    let entries = gat_io::LockStore::load_repository(&layout(tmp.path()))
        .unwrap()
        .entries;
    assert_eq!(
        entries.len(),
        1,
        "lock must remain untouched since the move failed"
    );
    assert_eq!(entries[0].path, "link/a.bin");
}

#[test]
#[cfg(unix)]
fn mv_refuses_to_move_a_destination_through_a_symlinked_ancestor() {
    use std::os::unix::fs::symlink;

    let tmp = test_repo();
    let repo = ::test_support::repository(tmp.path());
    std::fs::write(tmp.path().join("a.bin"), b"payload").unwrap();
    add(&repo, &[PathBuf::from("a.bin")], &NoopProgress).unwrap();

    let outside = tempfile::tempdir().unwrap();
    symlink(outside.path(), tmp.path().join("link")).unwrap();

    let err = mv(&repo, Path::new("a.bin"), Path::new("link/b.bin"), false).unwrap_err();
    let msg = format!("{err:#}");
    assert!(
        msg.contains("symlinked ancestor"),
        "expected symlink-ancestor rejection, got: {msg}"
    );
    assert!(
        matches!(err, MoveError::Path(_)),
        "expected MoveError::Path, got: {err:?}"
    );
    assert!(
        !outside.path().join("b.bin").exists(),
        "file must not be written outside the worktree via a symlinked destination ancestor"
    );
    assert!(
        tmp.path().join("a.bin").exists(),
        "source file must remain untouched since the move failed"
    );
    let entries = gat_io::LockStore::load_repository(&layout(tmp.path()))
        .unwrap()
        .entries;
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].path, "a.bin");
}

/// Once the filesystem rename
/// has already happened, a failure to persist `gat.lock` must not
/// leave the file at `dst` while `gat.lock` still claims it's at
/// `src` -- `mv` rolls the rename back locally instead. The source
/// and destination live in a subdirectory with its own (writable)
/// permissions so the rollback rename -- which only needs write
/// access to that subdirectory, not the repo root where `gat.lock`
/// lives -- can succeed even while the root is read-only.
#[test]
#[cfg(unix)]
fn mv_rolls_back_the_rename_when_the_lock_write_fails_after_a_successful_rename() {
    if !test_support_git::permission_denial_is_enforced() {
        return;
    }
    use std::os::unix::fs::PermissionsExt;

    for force in [false, true] {
        let tmp = test_repo();
        let repo = ::test_support::repository(tmp.path());
        std::fs::create_dir_all(tmp.path().join("sub")).unwrap();
        std::fs::write(tmp.path().join("sub/a.bin"), b"payload").unwrap();
        add(&repo, &[PathBuf::from("sub/a.bin")], &NoopProgress).unwrap();

        if force {
            std::fs::write(tmp.path().join("sub/b.bin"), b"original destination").unwrap();
        }
        std::fs::set_permissions(tmp.path(), std::fs::Permissions::from_mode(0o555)).unwrap();
        let result = mv(&repo, Path::new("sub/a.bin"), Path::new("sub/b.bin"), force);
        std::fs::set_permissions(tmp.path(), std::fs::Permissions::from_mode(0o755)).unwrap();

        let err = result.unwrap_err();
        assert!(
            matches!(err, MoveError::RolledBack { .. }),
            "expected MoveError::RolledBack, got: {err:?}"
        );
        assert!(
            tmp.path().join("sub/a.bin").exists(),
            "the rename must be rolled back so the file is back at its original path"
        );
        if force {
            assert_eq!(
                std::fs::read(tmp.path().join("sub/b.bin")).unwrap(),
                b"original destination"
            );
        } else {
            assert!(!tmp.path().join("sub/b.bin").exists());
        }
        assert_eq!(
            std::fs::read(tmp.path().join("sub/a.bin")).unwrap(),
            b"payload"
        );
        let entries = gat_io::LockStore::load_repository(&layout(tmp.path()))
            .unwrap()
            .entries;
        assert_eq!(
            entries.len(),
            1,
            "gat.lock must remain unchanged since its write failed"
        );
        assert_eq!(entries[0].path, "sub/a.bin");
    }
}

/// Variant-level coverage for the authoritative worktree rename error: a plain
/// filesystem rename failure (the tracked source is missing from the
/// working tree), reached before any tracked-state mutation, so there's
/// nothing to roll back.
#[test]
fn mv_reports_a_plain_filesystem_rename_failure() {
    let tmp = test_repo();
    let repo = ::test_support::repository(tmp.path());
    std::fs::write(tmp.path().join("a.bin"), b"payload").unwrap();
    add(&repo, &[PathBuf::from("a.bin")], &NoopProgress).unwrap();
    // Planning validates tracked state and confinement only, so the
    // missing file first surfaces at the rename itself.
    std::fs::remove_file(tmp.path().join("a.bin")).unwrap();

    let err = mv(&repo, Path::new("a.bin"), Path::new("b.bin"), false).unwrap_err();
    assert!(
        matches!(
            err,
            MoveError::Worktree(ref source)
                if matches!(source.as_ref(), gat_engine::WorktreeMoveError::Rename { .. })
        ),
        "expected MoveError::Worktree(Rename), got: {err:?}"
    );
}

fn mv_with_threads(
    repo: &Repo,
    src: &Path,
    dst: &Path,
    force: bool,
    threads: usize,
) -> Result<MoveOutcome> {
    rayon::ThreadPoolBuilder::new()
        .num_threads(threads)
        .build()
        .unwrap()
        .install(|| mv(repo, src, dst, force))
}

/// Remapping a large moved subtree's destination paths
/// (non-sharded `lock.entries` rewrite and the sharded `moved_paths`
/// construction) runs across rayon's pool. Single-threaded and
/// default-parallelism runs against identical fixtures must produce
/// the same outcome and the same final `gat.lock` content/order.
#[test]
fn mv_large_directory_matches_single_threaded_and_default_pools() {
    fn run_with_threads(threads: usize) -> (MoveOutcome, Vec<String>) {
        let tmp = test_repo();
        let repo = ::test_support::repository(tmp.path());
        std::fs::create_dir_all(tmp.path().join("bulk")).unwrap();
        let files: Vec<PathBuf> = (0..200)
            .map(|i| PathBuf::from(format!("bulk/file-{i:04}.bin")))
            .collect();
        for file in &files {
            std::fs::write(tmp.path().join(file), file.to_string_lossy().as_bytes()).unwrap();
        }
        add(&repo, &files, &NoopProgress).unwrap();

        let outcome =
            mv_with_threads(&repo, Path::new("bulk"), Path::new("moved"), false, threads).unwrap();
        let mut paths: Vec<String> = gat_io::LockStore::load_repository(
            &gat_io::RepositoryLayout::at(tmp.path().to_path_buf()),
        )
        .unwrap()
        .entries
        .into_iter()
        .map(|e| e.path.to_string())
        .collect();
        paths.sort();
        (outcome, paths)
    }

    let single = run_with_threads(1);
    let default = run_with_threads(rayon::current_num_threads());
    assert_eq!(single, default);
    assert_eq!(single.1.len(), 200);
    assert!(single.1.first().unwrap().starts_with("moved/"));
}

/// The sparse, touched-shard-scoped move pipeline must resolve its whole
/// read/planning phase -- matching, collision-checking, confinement -- under
/// one `ResolvingSelection` task, sequential with and separate from the
/// final `ApplyingChanges` task, never nested and never concurrent with it.
#[test]
fn mv_sparse_never_has_more_than_one_active_progress_task() {
    use crate::common::RecordingProgress;

    let tmp = test_repo();
    let repo = ::test_support::repository(tmp.path());
    std::fs::write(tmp.path().join("a.bin"), b"payload").unwrap();
    add(&repo, &[PathBuf::from("a.bin")], &NoopProgress).unwrap();
    assert_eq!(
        matching_lock_shape(&repo, tmp.path()).unwrap(),
        Some(gat_core::lock::LockShardLevels::FLAT)
    );

    let progress = RecordingProgress::new();
    mv_with_progress(
        &repo,
        Path::new("a.bin"),
        Path::new("b.bin"),
        false,
        &progress,
    )
    .unwrap();

    assert_eq!(
        progress.max_active_tasks(),
        1,
        "the sparse mv pipeline must never have more than one progress task active at once"
    );
}

/// The full-`Lock` fallback path (reached when the on-disk lock shape
/// doesn't match the configured `shard_levels`, i.e. a pending reshape)
/// must uphold the same one-active-task invariant across its
/// matching/collision-checking phase and its separate, later
/// `ApplyingChanges` publish phase.
#[test]
fn mv_full_lock_fallback_never_has_more_than_one_active_progress_task() {
    use crate::common::RecordingProgress;

    let tmp = test_repo();
    let repo = ::test_support::repository(tmp.path());
    std::fs::write(tmp.path().join("a.bin"), b"payload").unwrap();
    add(&repo, &[PathBuf::from("a.bin")], &NoopProgress).unwrap();
    assert_eq!(
        matching_lock_shape(&repo, tmp.path()).unwrap(),
        Some(gat_core::lock::LockShardLevels::FLAT)
    );

    // Force a pending reshape -- bump the configured shard_levels
    // without reshaping on disk yet -- so `mv` must take the
    // full-`Lock` fallback rather than the sparse pipeline.
    let mut cfg = repo.load_config().unwrap();
    cfg.lock.shard_levels = Some(gat_core::lock::LockShardLevels::new(1).unwrap());
    repo.write_config_fixture(&cfg).unwrap();
    assert!(
        matching_lock_shape(&repo, tmp.path()).unwrap().is_none(),
        "a shard_levels change with no reshape yet must force the fallback"
    );

    let progress = RecordingProgress::new();
    mv_with_progress(
        &repo,
        Path::new("a.bin"),
        Path::new("b.bin"),
        false,
        &progress,
    )
    .unwrap();

    assert_eq!(
        progress.max_active_tasks(),
        1,
        "the full-lock mv fallback must never have more than one progress task active at once"
    );
}

/// An error surfaced from
/// inside `ResolvingSelection` (here, an existing untracked
/// destination without `--force`) must never leave more than one task
/// active, and `ApplyingChanges` must never have begun at all --
/// exercising the error path, not only the success path already
/// covered above.
#[test]
fn mv_error_path_never_has_more_than_one_active_progress_task() {
    use crate::common::RecordingProgress;

    let tmp = test_repo();
    let repo = ::test_support::repository(tmp.path());
    std::fs::write(tmp.path().join("a.bin"), b"source").unwrap();
    add(&repo, &[PathBuf::from("a.bin")], &NoopProgress).unwrap();
    std::fs::write(tmp.path().join("b.bin"), b"destination").unwrap();

    let progress = RecordingProgress::new();
    mv_with_progress(
        &repo,
        Path::new("a.bin"),
        Path::new("b.bin"),
        false,
        &progress,
    )
    .unwrap_err();

    assert_eq!(
        progress.max_active_tasks(),
        1,
        "an error inside ResolvingSelection must never leave more than one task active"
    );
    assert_eq!(
        progress.count_of(gat_core::progress::ProgressOperation::ApplyingChanges),
        0,
        "ApplyingChanges must never begin once ResolvingSelection has already failed"
    );
}
