use gat_core::lexical_path::GatPath;
use gat_core::lock::{Entry, Lock, LockShardLevels};
use gat_core::oid::Oid;
use gat_io::{LiveLockOids, LiveLockState, LockStore, RepositoryLayout};

mod common;
use common::publish;

fn entry(path: &str, byte: u8) -> Entry {
    Entry {
        path: GatPath::parse_canonical(path).unwrap(),
        oid: Oid::from_bytes([byte; 32]),
    }
}

fn sample_lock() -> Lock {
    Lock {
        entries: vec![
            entry("alpha/a.bin", 1),
            entry("alpha/b.bin", 2),
            entry("beta/c.bin", 3),
        ],
    }
}

fn shapes() -> [LockShardLevels; 2] {
    [LockShardLevels::FLAT, LockShardLevels::new(1).unwrap()]
}

fn semantic_entries(lock: &Lock) -> std::collections::BTreeMap<&str, Oid> {
    lock.entries
        .iter()
        .map(|entry| (entry.path.as_str(), entry.oid))
        .collect()
}

fn assert_same_lock(actual: &Lock, expected: &Lock) {
    assert_eq!(semantic_entries(actual), semantic_entries(expected));
}

fn assert_shape(layout: &RepositoryLayout, expected: Option<LockShardLevels>) {
    let (report, lock) = LockStore::inspect_repository(layout).unwrap();
    let lock = lock.unwrap();
    match (report.live, expected) {
        (LiveLockState::Missing, None) => assert!(lock.is_empty()),
        (
            LiveLockState::Valid {
                shard_levels,
                entries,
            },
            Some(expected),
        ) => {
            assert_eq!(shard_levels, expected);
            assert_eq!(lock.len(), entries);
        }
        (actual, expected) => panic!("expected shape {expected:?}, got {actual:?}"),
    }
}

fn reshape(
    layout: &RepositoryLayout,
    target: LockShardLevels,
) -> Option<gat_io::CompletedLockReshape> {
    LockStore::begin_repository_reshape(layout, target)
        .unwrap()
        .map(|reshape| reshape.apply().unwrap())
}

#[test]
fn oid_visit_preserves_shared_content_across_lock_shapes() {
    for levels in shapes() {
        let temp = tempfile::tempdir().unwrap();
        let layout = RepositoryLayout::at(temp.path().to_path_buf());
        let mut lock = sample_lock();
        lock.entries.push(entry("gamma/d.bin", 1));
        publish(&layout, &lock, levels).unwrap();

        let mut actual = Vec::new();
        LiveLockOids::new(&layout)
            .visit(|oid| actual.push(oid))
            .unwrap();
        actual.sort_unstable();
        assert_eq!(actual, [1, 1, 2, 3].map(|byte| Oid::from_bytes([byte; 32])));
    }
}

#[test]
fn validated_lock_reuses_the_same_input_for_selection_and_ownership() {
    use gat_core::lexical_path::GatSubpath;
    use gat_core::selection::Selection;

    let selection =
        Selection::from_scope_patterns(GatSubpath::normalize("data").unwrap(), vec![], vec![]);
    let expected = Lock {
        entries: vec![
            entry("data/a\t.bin", 1),
            entry("data/b.bin", 2),
            entry("data/sub/c.bin", 1),
            entry("other.bin", 1),
        ],
    };
    for levels in shapes() {
        let temp = tempfile::tempdir().unwrap();
        let layout = RepositoryLayout::at(temp.path().to_path_buf());
        assert!(LockStore::read_repository(&layout).unwrap().is_empty());
        publish(&layout, &expected, levels).unwrap();
        let lock = LockStore::read_repository(&layout).unwrap();
        publish(&layout, &sample_lock(), levels).unwrap();

        assert_eq!(lock.len(), expected.entries.len());
        assert!(
            lock.ordered_entries(Some(&selection))
                .eq(expected.entries[..3].iter().map(Entry::as_borrowed))
        );
        assert!(
            lock.ordered_entries(None)
                .eq(expected.entries.iter().map(Entry::as_borrowed))
        );
        let in_order = |i: usize| expected.entries[i].as_borrowed();
        assert_eq!(
            lock.copies_by_oid(Some(&selection)),
            [0, 2, 1].map(in_order)
        );
        assert_eq!(lock.copies_by_oid(None), [0, 2, 3, 1].map(in_order));
        for copy in lock.copies_by_oid(Some(&Selection::root())) {
            let original = lock.entries().find(|row| row.path == copy.path).unwrap();
            assert!(std::ptr::eq(copy.path.as_str(), original.path.as_str()));
        }
        assert_same_lock(&lock.into_lock(), &expected);
    }
}

#[test]
fn complete_publish_and_load_are_representation_independent() {
    for levels in shapes() {
        let temp = tempfile::tempdir().unwrap();
        let layout = RepositoryLayout::at(temp.path().to_path_buf());
        let lock = sample_lock();

        publish(&layout, &lock, levels).unwrap();

        assert_same_lock(&LockStore::load_repository(&layout).unwrap(), &lock);
        assert_shape(&layout, Some(levels));
    }
}

#[test]
fn selected_visits_have_identical_semantics_across_representations() {
    let expected = Lock {
        entries: vec![entry("alpha/a.bin", 1), entry("alpha/b.bin", 2)],
    };

    for levels in shapes() {
        let temp = tempfile::tempdir().unwrap();
        let layout = RepositoryLayout::at(temp.path().to_path_buf());
        publish(&layout, &sample_lock(), levels).unwrap();
        let mut visited = Vec::new();

        LockStore::visit_repository(
            &layout,
            None,
            |path| path.starts_with("alpha/"),
            |entry| {
                visited.push(Entry::from(entry));
                Ok(())
            },
        )
        .unwrap();

        assert_same_lock(&Lock { entries: visited }, &expected);
    }
}

#[test]
fn reshape_in_both_directions_preserves_the_logical_lock() {
    for (source, target) in [
        (LockShardLevels::FLAT, LockShardLevels::new(1).unwrap()),
        (LockShardLevels::new(1).unwrap(), LockShardLevels::FLAT),
    ] {
        let temp = tempfile::tempdir().unwrap();
        let layout = RepositoryLayout::at(temp.path().to_path_buf());
        let lock = sample_lock();
        publish(&layout, &lock, source).unwrap();

        let completed = reshape(&layout, target).expect("shape differs");
        drop(completed);
        assert_same_lock(&LockStore::load_repository(&layout).unwrap(), &lock);
        assert_shape(&layout, Some(target));
        assert!(reshape(&layout, target).is_none());
    }
}

#[test]
fn ensuring_the_current_or_missing_shape_is_a_no_op() {
    let empty = tempfile::tempdir().unwrap();
    let empty_layout = RepositoryLayout::at(empty.path().to_path_buf());
    assert!(reshape(&empty_layout, LockShardLevels::new(1).unwrap()).is_none());
    assert_shape(&empty_layout, None);

    for levels in shapes() {
        let temp = tempfile::tempdir().unwrap();
        let layout = RepositoryLayout::at(temp.path().to_path_buf());
        let lock = sample_lock();
        publish(&layout, &lock, levels).unwrap();

        assert!(reshape(&layout, levels).is_none());
        assert_same_lock(&LockStore::load_repository(&layout).unwrap(), &lock);
    }
}

#[test]
fn later_complete_publication_preserves_requested_shape() {
    for levels in shapes() {
        let temp = tempfile::tempdir().unwrap();
        let layout = RepositoryLayout::at(temp.path().to_path_buf());
        let mut lock = sample_lock();
        publish(&layout, &lock, levels).unwrap();
        lock.entries.push(entry("gamma/d.bin", 4));

        publish(&layout, &lock, levels).unwrap();

        assert_same_lock(&LockStore::load_repository(&layout).unwrap(), &lock);
        assert_shape(&layout, Some(levels));
    }
}

#[test]
fn malformed_content_fails_closed_at_the_same_public_boundary() {
    let temp = tempfile::tempdir().unwrap();
    let layout = RepositoryLayout::at(temp.path().to_path_buf());
    let path = temp.path().join("gat.lock");
    let malformed = b"not a gat lock\n";
    std::fs::write(&path, malformed).unwrap();

    assert!(LockStore::load_repository(&layout).is_err());
    assert!(LockStore::visit_repository(&layout, None, |_| true, |_| Ok(())).is_err());
    let reshape = LockStore::begin_repository_reshape(&layout, LockShardLevels::new(1).unwrap())
        .unwrap()
        .expect("the flat representation differs from the requested target");
    assert!(reshape.apply().is_err());
    assert_eq!(std::fs::read(path).unwrap(), malformed);
}

#[test]
fn reads_and_refreshes_identify_the_same_invalid_utf8_file() {
    use gat_io::{DesiredRefreshError, LockError, StateStore};

    for levels in shapes() {
        let temp = tempfile::tempdir().unwrap();
        let layout = RepositoryLayout::at(temp.path().to_path_buf());
        let mut store = StateStore::open(&layout).unwrap();
        let row = entry("a", 1);
        let id = gat_core::lock::LockShardId::for_path(&row.path, levels);
        let path = temp.path().join(id.to_string());
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, [0xff]).unwrap();

        let assert_corrupt = |error| {
            let LockError::CorruptShard { path: file, source } = error else {
                panic!("expected invalid UTF-8 to be reported as a corrupt file");
            };
            assert_eq!(path, file);
            assert!(source.is::<std::str::Utf8Error>());
        };
        assert_corrupt(LockStore::read_repository(&layout).unwrap_err());
        assert_corrupt(
            LiveLockOids::new(&layout)
                .visit(|_| unreachable!())
                .unwrap_err(),
        );
        let Err(DesiredRefreshError::Lock(error)) = store.refresh_desired_state(&layout) else {
            panic!("refresh accepted invalid UTF-8 or lost the file error");
        };
        assert_corrupt(error);
    }
}

#[test]
fn invalid_contents_name_their_file_and_reason() {
    use gat_io::{DesiredRefreshError, LockDomainError, LockError, StateStore};

    for levels in shapes() {
        let temp = tempfile::tempdir().unwrap();
        let layout = RepositoryLayout::at(temp.path().to_path_buf());
        let mut store = StateStore::open(&layout).unwrap();
        let id = gat_core::lock::LockShardId::for_path(&entry("a", 1).path, levels);
        let path = temp.path().join(id.to_string());
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "version https://getgat.dev/spec/lock-v2\n").unwrap();

        let assert_unsupported = |error| {
            assert!(matches!(
                error,
                LockError::InvalidShard { shard, source: LockDomainError::UnsupportedVersion { .. } }
                    if shard == id
            ));
        };
        assert_unsupported(LockStore::read_repository(&layout).unwrap_err());
        let Err(DesiredRefreshError::Lock(error)) = store.refresh_desired_state(&layout) else {
            panic!("refresh accepted another format or lost the file error");
        };
        assert_unsupported(error);
    }
}

#[test]
fn malformed_shard_identity_retains_the_physical_path_and_semantic_source() {
    let temp = tempfile::tempdir().unwrap();
    let layout = RepositoryLayout::at(temp.path().to_path_buf());
    let shard = temp.path().join("gat.lock").join("AB.tsv");
    std::fs::create_dir_all(shard.parent().unwrap()).unwrap();
    std::fs::write(&shard, b"").unwrap();

    let error = LockStore::load_repository(&layout).unwrap_err();
    let gat_io::LockError::CorruptShard { path, source } = error else {
        panic!("expected malformed shard identity to be reported as CorruptShard");
    };
    assert_eq!(path, shard);
    assert!(
        source
            .downcast_ref::<gat_core::lock::LockShardIdError>()
            .is_some()
    );
}

#[test]
fn a_path_in_two_shards_is_reported_as_misplaced() {
    use gat_io::{DesiredQuery, DesiredRefreshError, LockDomainError, LockError, StateStore};

    let temp = tempfile::tempdir().unwrap();
    let layout = RepositoryLayout::at(temp.path().to_path_buf());
    let mut store = StateStore::open(&layout).unwrap();
    let dir = temp.path().join("gat.lock");
    std::fs::create_dir(&dir).unwrap();
    for (name, byte) in [("00.tsv", 1), ("01.tsv", 2)] {
        let lock = Lock {
            entries: vec![entry("shared.bin", byte)],
        };
        std::fs::write(dir.join(name), lock.to_string()).unwrap();
    }

    let assert_misplaced = |error| {
        assert!(matches!(
            error,
            LockError::Domain(LockDomainError::MisplacedShardRow { path, .. }) if path == "shared.bin"
        ));
    };
    assert_misplaced(LockStore::read_repository(&layout).unwrap_err());
    let Err(DesiredRefreshError::Lock(error)) = store.refresh_desired_state(&layout) else {
        panic!("refresh accepted duplicate rows or reported the wrong error");
    };
    assert_misplaced(error);
    assert!(!store.desired_any(DesiredQuery::all()).unwrap());
}

#[test]
fn directory_conflicts_across_shards_fail_before_visiting_or_refreshing() {
    use gat_core::lock::LockShardId;
    use gat_io::{DesiredQuery, DesiredRefreshError, LockDomainError, LockError, StateStore};

    for (file, child) in [("foo", "foo/bar"), ("é\t", "é\t/x")] {
        for indexed in [false, true] {
            let temp = tempfile::tempdir().unwrap();
            let layout = RepositoryLayout::at(temp.path().to_path_buf());
            let mut store = StateStore::open(&layout).unwrap();
            std::fs::create_dir(temp.path().join("gat.lock")).unwrap();
            let write_shard = |path| {
                let row = entry(path, 1);
                let id = LockShardId::for_path(&row.path, LockShardLevels::new(1).unwrap());
                let shard = temp.path().join(id.to_string());
                assert!(!shard.exists(), "fixture needs distinct shards");
                std::fs::write(shard, Lock { entries: vec![row] }.to_string()).unwrap();
            };
            write_shard(file);
            if indexed {
                store.refresh_desired_state(&layout).unwrap();
            }
            // These two new shards cannot conflict with each other. The
            // parent may already live in the unchanged part of the index.
            write_shard(child);
            write_shard("unrelated");

            let assert_conflict = |error| {
                assert!(matches!(
                    error,
                    LockError::Domain(LockDomainError::DirectoryPrefixConflict {
                        ancestor, descendant
                    }) if ancestor == file && descendant == child
                ));
            };
            assert_conflict(LockStore::load_repository(&layout).unwrap_err());
            assert_conflict(LockStore::read_repository(&layout).unwrap_err());
            assert_conflict(
                LiveLockOids::new(&layout)
                    .visit(|_| panic!("OID before validation"))
                    .unwrap_err(),
            );
            let Err(DesiredRefreshError::Lock(error)) = store.refresh_desired_state(&layout) else {
                panic!("expected the refresh to reject the lock");
            };
            assert_conflict(error);
            assert_eq!(store.desired_any(DesiredQuery::all()).unwrap(), indexed);
        }
    }
}

#[test]
fn escaped_paths_survive_publication_selection_and_reshape() {
    let temp = tempfile::tempdir().unwrap();
    let layout = RepositoryLayout::at(temp.path().to_path_buf());
    let lock = Lock {
        entries: vec![
            entry("a\tfile", 1),
            entry("a\nfile", 2),
            entry("a\rfile", 3),
            entry("a\"file", 4),
            entry("aZfile", 5),
        ],
    };
    publish(&layout, &lock, LockShardLevels::FLAT).unwrap();
    for levels in [LockShardLevels::new(1).unwrap(), LockShardLevels::FLAT] {
        reshape(&layout, levels);
        assert_same_lock(&LockStore::load_repository(&layout).unwrap(), &lock);
        let mut selected = Vec::new();
        LockStore::visit_repository(
            &layout,
            None,
            |path| path.contains('\n'),
            |entry| {
                selected.push(Entry::from(entry));
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(selected, vec![entry("a\nfile", 2)]);
    }
}
