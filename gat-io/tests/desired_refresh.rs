//! Refreshing the desired mirror from lock files that Git may have replaced.

use gat_core::lexical_path::GatPath;
use gat_core::lock::{Entry, Lock, LockShardId, LockShardLevels, VERSION};
use gat_core::oid::Oid;
use gat_core::selection::Selection;
use gat_io::{CheckoutRow, DesiredRefreshError, LockError, RepoLock, RepositoryLayout, StateStore};
use std::path::Path;

mod common;

fn repo() -> (tempfile::TempDir, RepositoryLayout) {
    let temp = tempfile::tempdir().unwrap();
    let layout = RepositoryLayout::at(temp.path().to_path_buf());
    (temp, layout)
}

fn levels(depth: u8) -> LockShardLevels {
    LockShardLevels::new(depth).unwrap()
}

fn entry(path: &str, content: &str) -> Entry {
    Entry {
        path: GatPath::parse_canonical(path).unwrap(),
        oid: Oid::from_bytes(*blake3::hash(content.as_bytes()).as_bytes()),
    }
}

fn lock(entries: impl IntoIterator<Item = Entry>) -> Lock {
    let mut lock = Lock::default();
    for entry in entries {
        lock.upsert(entry.path, entry.oid);
    }
    lock.entries.sort_by(|a, b| a.path.cmp(&b.path));
    lock
}

/// Replace the live lock as a Git checkout would, leaving the mirror alone.
fn checkout(layout: &RepositoryLayout, lock: &Lock, depth: u8) {
    gat_io::lock_test_support::write_lock_externally(layout, lock, levels(depth)).unwrap();
}

fn shard_path(root: &Path, path: &str, depth: u8) -> std::path::PathBuf {
    let path = GatPath::parse_canonical(path).unwrap();
    root.join(LockShardId::for_path(&path, levels(depth)).to_string())
}

fn write_shard(root: &Path, path: &str, content: &str, depth: u8) {
    let shard = shard_path(root, path, depth);
    std::fs::create_dir_all(shard.parent().unwrap()).unwrap();
    std::fs::write(shard, lock([entry(path, content)]).to_string()).unwrap();
}

fn database(root: &Path) -> std::path::PathBuf {
    root.join(".gat/state/state.sqlite3")
}

#[test]
fn a_new_flat_lock_becomes_one_reusable_dirty_shard() {
    let (_temp, layout) = repo();
    let desired = lock([entry("a.bin", "hello")]);
    checkout(&layout, &desired, 0);
    let mut store = StateStore::open(&layout).unwrap();

    let refreshed = store.refresh_desired_state(&layout).unwrap();

    assert_eq!(refreshed.shard_levels(), LockShardLevels::FLAT);
    assert_eq!(store.load_desired_as_lock().unwrap(), desired);
    let (_, reusable) = gat_io::state_shard_observation_for_test(&store, LockShardId::flat())
        .unwrap()
        .unwrap();
    assert!(reusable, "one coherent read must suffice for a proof");
    let rows = store.dirty_rows(&Selection::root()).unwrap();
    assert!(matches!(
        rows.as_slice(),
        [CheckoutRow::Desired { entry, prior: None }] if entry.path == "a.bin"
    ));
}

/// The stored identity and rows must describe the same bytes.
#[test]
fn a_changed_shard_replaces_its_identity_and_rows_together() {
    let (temp, layout) = repo();
    checkout(&layout, &lock([entry("a.bin", "hello")]), 0);
    let mut store = StateStore::open(&layout).unwrap();
    store.refresh_desired_state(&layout).unwrap();

    let updated = lock([entry("a.bin", "updated"), entry("b.bin", "new")]);
    checkout(&layout, &updated, 0);
    store.refresh_desired_state(&layout).unwrap();

    let bytes = std::fs::read(temp.path().join("gat.lock")).unwrap();
    let (identity, _) = gat_io::state_shard_observation_for_test(&store, LockShardId::flat())
        .unwrap()
        .unwrap();
    assert_eq!(identity, gat_io::lock_hash_shard_bytes(&bytes));
    assert_eq!(store.load_desired_as_lock().unwrap(), updated);
}

/// Neither a refresh nor a publication leaves work for the next refresh:
/// it reads no shard, and a blocked writer cannot delay it.
#[test]
fn an_unchanged_lock_is_neither_read_nor_rewritten() {
    for published in [false, true] {
        for depth in [0, 1] {
            let (temp, layout) = repo();
            let desired = lock([entry("a.bin", "hello")]);
            let mut store = StateStore::open(&layout).unwrap();
            if published {
                common::publish(&layout, &desired, levels(depth)).unwrap();
            } else {
                checkout(&layout, &desired, depth);
                store.refresh_desired_state(&layout).unwrap();
            }
            assert_eq!(store.load_desired_as_lock().unwrap(), desired);

            let shard = shard_path(temp.path(), "a.bin", depth);
            let _unread = gat_io::lock_race_test_hooks::install(shard, |_| {
                panic!("an unchanged shard must not be read");
            });
            let _blocker = gat_io::state_test_support::block_writes(&database(temp.path()));
            let refreshed = store.refresh_desired_state(&layout).unwrap();
            assert_eq!(refreshed.shard_levels(), levels(depth));
        }
    }
}

#[test]
fn refreshing_one_changed_shard_leaves_the_other_shard_unread() {
    let (temp, layout) = repo();
    let untouched = "bb/é\tlonger";
    let mut desired = lock([entry("a/file", "old"), entry(untouched, "same")]);
    let shard = |path| shard_path(temp.path(), path, 1);
    assert_ne!(shard("a/file"), shard(untouched));
    checkout(&layout, &desired, 1);
    let mut store = StateStore::open(&layout).unwrap();
    store.refresh_desired_state(&layout).unwrap();

    // Change the byte length too, independent of timestamp granularity.
    let new = entry("a/file", "new");
    std::fs::write(
        shard("a/file"),
        format!("{VERSION}\r\n{}\t{}\r\n", new.oid.to_hex(), new.path),
    )
    .unwrap();
    desired.upsert(new.path, new.oid);
    let _unread = gat_io::lock_race_test_hooks::install(shard(untouched), |_| {
        panic!("an unchanged shard must not be read");
    });
    store.refresh_desired_state(&layout).unwrap();
    assert_eq!(store.load_desired_as_lock().unwrap(), desired);
}

#[test]
fn removing_the_lock_removes_its_shards_and_rows() {
    let (temp, layout) = repo();
    checkout(&layout, &lock([entry("a.bin", "hello")]), 0);
    let mut store = StateStore::open(&layout).unwrap();
    store.refresh_desired_state(&layout).unwrap();

    std::fs::remove_file(temp.path().join("gat.lock")).unwrap();
    store.refresh_desired_state(&layout).unwrap();

    assert!(store.load_desired_as_lock().unwrap().entries.is_empty());
    assert!(gat_io::state_shard_ids_for_test(&store).unwrap().is_empty());
}

/// Added, changed and removed shards reconcile together, with the same
/// result however many workers parse them.
#[test]
fn many_changed_shards_reconcile_on_any_number_of_workers() {
    let row = |i: usize, content: &str| entry(&format!("nested/file-{i}.bin"), content);
    let before = lock((0..24).map(|i| row(i, "before")));
    let after = lock(
        (0..36)
            .filter(|i| i % 10 != 0)
            .map(|i| row(i, if i % 3 == 1 { "after" } else { "before" })),
    );
    for threads in [1, 4] {
        for depth in [1, 2] {
            let (_temp, layout) = repo();
            let mut store = StateStore::open(&layout).unwrap();
            let pool = rayon::ThreadPoolBuilder::new()
                .num_threads(threads)
                .build()
                .unwrap();
            checkout(&layout, &before, 2);
            pool.install(|| store.refresh_desired_state(&layout))
                .unwrap();
            assert_eq!(store.load_desired_as_lock().unwrap(), before);
            checkout(&layout, &after, depth);
            pool.install(|| store.refresh_desired_state(&layout))
                .unwrap();
            assert_eq!(store.load_desired_as_lock().unwrap(), after);
        }
    }
}

#[test]
fn resharding_with_identical_content_produces_no_dirty_rows() {
    let (_temp, layout) = repo();
    let desired = lock((0..20).map(|i| entry(&format!("f{i}.bin"), "same")));
    checkout(&layout, &desired, 0);
    let mut store = StateStore::open(&layout).unwrap();
    store.refresh_desired_state(&layout).unwrap();
    store.upsert_many(&desired.entries).unwrap();
    assert!(!store.has_dirty().unwrap());

    checkout(&layout, &desired, 2);
    store.refresh_desired_state(&layout).unwrap();

    assert!(!store.has_dirty().unwrap());
    assert_eq!(store.load_desired_as_lock().unwrap(), desired);
}

/// A crash between a reshape's two renames leaves the live lock missing.
/// That is not an empty lock, and only explicit recovery may restore it.
#[test]
fn a_pending_reshape_fails_closed_without_repairing_it() {
    let (temp, layout) = repo();
    let desired = lock([entry("a.bin", "hello"), entry("b.bin", "world")]);
    checkout(&layout, &desired, 0);
    gat_io::simulate_lock_crash_after_first_rename(temp.path(), &desired, levels(2)).unwrap();
    assert!(!temp.path().join("gat.lock").exists());

    let mut store = StateStore::open(&layout).unwrap();
    assert!(matches!(
        store.refresh_desired_state(&layout),
        Err(DesiredRefreshError::Lock(LockError::Persistence(
            gat_io::PersistenceError::ReshapeInterruptedLiveMissing { .. }
        )))
    ));
    assert!(!temp.path().join("gat.lock").exists());
}

/// Bytes that change between the two stats around a read prove nothing.
/// The refresh must neither record them nor retry on its own.
#[test]
fn a_shard_rewritten_during_its_read_fails_closed() {
    let (temp, layout) = repo();
    checkout(&layout, &lock([entry("a.bin", "before")]), 0);
    let rewritten = lock([entry("a.bin", "before"), entry("b.bin", "after")]);
    let bytes = rewritten.to_string();
    let hook = gat_io::lock_race_test_hooks::install(temp.path().join("gat.lock"), move |path| {
        std::fs::write(path, bytes.as_bytes()).unwrap();
    });
    let mut store = StateStore::open(&layout).unwrap();
    assert!(store.refresh_desired_state(&layout).is_err());
    drop(hook);
    assert!(store.load_desired_as_lock().unwrap().entries.is_empty());

    store.refresh_desired_state(&layout).unwrap();
    assert_eq!(store.load_desired_as_lock().unwrap(), rewritten);
}

/// Shards of two depths can only be an interrupted reshape or a bad merge.
/// A shard that is already indexed must not hide the overlap.
#[test]
fn overlapping_shard_depths_fail_closed() {
    for indexed in [false, true] {
        let (temp, layout) = repo();
        let mut store = StateStore::open(&layout).unwrap();
        write_shard(temp.path(), "shared.bin", "a", 1);
        if indexed {
            store.refresh_desired_state(&layout).unwrap();
        }
        write_shard(temp.path(), "shared.bin", "b", 2);

        let error = store.refresh_desired_state(&layout).unwrap_err();
        let DesiredRefreshError::Lock(LockError::CorruptShard { source, .. }) = error else {
            panic!("expected a corrupt lock, got {error:?}");
        };
        assert!(matches!(
            source.downcast_ref(),
            Some(LockError::MixedShardTopology { .. })
        ));
        let entries = store.load_desired_as_lock().unwrap().entries;
        assert_eq!(entries.len(), usize::from(indexed));
    }
}

/// `foo/0100` sorts first beneath `foo` but leaves with the changed shard.
/// The conflict with `foo/0101` in the unchanged shard still counts.
#[test]
fn a_directory_conflict_is_found_past_a_departing_descendant() {
    let (temp, layout) = repo();
    let shard = |path| shard_path(temp.path(), path, 1);
    assert_eq!(shard("foo"), shard("foo/0100"));
    assert_ne!(shard("foo"), shard("foo/0101"));
    write_shard(temp.path(), "foo/0100", "a", 1);
    write_shard(temp.path(), "foo/0101", "b", 1);
    let mut store = StateStore::open(&layout).unwrap();
    store.refresh_desired_state(&layout).unwrap();

    write_shard(temp.path(), "foo", "replaced", 1);

    assert!(matches!(
        store.refresh_desired_state(&layout),
        Err(DesiredRefreshError::Lock(LockError::Domain(
            gat_io::LockDomainError::DirectoryPrefixConflict { ancestor, descendant }
        ))) if ancestor == "foo" && descendant == "foo/0101"
    ));
}

/// A refresh must wait for a concurrent publication rather than enumerate
/// shards while they are replaced. The hook reports its first attempt at the
/// repository lock, which the holder owns until told to let go.
#[test]
fn refresh_waits_for_the_repository_lock() {
    let (_temp, layout) = repo();
    checkout(&layout, &lock([entry("a.bin", "hello")]), 0);
    let layout = &layout;
    let (held, wait_held) = std::sync::mpsc::channel::<()>();
    let (release, wait_release) = std::sync::mpsc::channel::<()>();
    let (done, wait_done) = std::sync::mpsc::channel::<()>();
    let (attempted, wait_attempted) = std::sync::mpsc::channel::<()>();

    std::thread::scope(|scope| {
        let refresher = scope.spawn(move || {
            wait_held.recv().unwrap();
            let mut store = StateStore::open(layout).unwrap();
            store.refresh_desired_state(layout).unwrap();
            done.send(()).unwrap();
        });
        gat_io::atomic_test_support::with_acquire_attempt_hook(
            refresher.thread().id(),
            attempted,
            || {
                scope.spawn(move || {
                    let guard = RepoLock::acquire_repository(layout).unwrap();
                    held.send(()).unwrap();
                    wait_release.recv().unwrap();
                    drop(guard);
                });
                wait_attempted
                    .recv_timeout(std::time::Duration::from_secs(5))
                    .expect("refresh must reach the repository lock");
                assert!(wait_done.try_recv().is_err());
                release.send(()).unwrap();
                wait_done.recv().unwrap();
            },
        );
    });
}
