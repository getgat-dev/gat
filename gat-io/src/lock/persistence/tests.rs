use super::*;

/// [`save_with_publication`] for tests that only inspect the files.
pub(super) fn save(lock: &Lock, root: &Path, shard_levels: LockShardLevels) -> Result<()> {
    save_with_publication(lock.ordered_entries(), root, shard_levels).map(drop)
}

fn layout(root: &std::path::Path) -> crate::RepositoryLayout {
    crate::RepositoryLayout::at(root.to_path_buf())
}

/// Publish `lock` in whatever shape is already on disk, using
/// `shard_levels` only when nothing is tracked yet.
fn save_matching_disk_shape(lock: &Lock, root: &Path, shard_levels: LockShardLevels) -> Result<()> {
    match on_disk_shape(root)? {
        None => save(lock, root, shard_levels),
        Some(shape) => {
            save_for_shape_with_publication(lock.ordered_entries(), root, shape).map(drop)
        }
    }
}

#[test]
fn load_file_distinguishes_missing_files_from_read_errors() {
    let temp = tempfile::tempdir().unwrap();
    assert_eq!(
        load_file(&temp.path().join("missing")).unwrap(),
        Lock::default()
    );
    assert!(matches!(load_file(temp.path()), Err(LockError::Io { .. })));
    // Unix reports ENOTDIR here; Windows may report a missing path.
    #[cfg(unix)]
    {
        let blocker = temp.path().join("blocker");
        std::fs::write(&blocker, b"regular file").unwrap();
        assert!(matches!(
            load_file(&blocker.join("gat.lock")),
            Err(LockError::Io { .. })
        ));
    }
}

fn gp(s: &str) -> gat_core::lexical_path::GatPath {
    gat_core::lexical_path::GatPath::parse_canonical(s).unwrap()
}

fn entry(path: &str, oid_hex: &str) -> Entry {
    Entry {
        path: gp(path),
        oid: gat_core::oid::Oid::from_hex(oid_hex).unwrap(),
    }
}

fn insert(lock: &mut Lock, path: &str, oid_hex: impl AsRef<str>) {
    let entry = entry(path, oid_hex.as_ref());
    lock.upsert(entry.path, entry.oid);
}

/// Holds [`race_test_hooks::GATE`], serializing every test that uses the
/// single process-wide hook slot, and clears the hook on drop (including
/// on panic) so it never leaks into a later test.
struct RaceHookGuard {
    _gate: std::sync::MutexGuard<'static, ()>,
}

impl RaceHookGuard {
    fn acquire() -> Self {
        Self {
            _gate: race_test_hooks::GATE.lock().unwrap(),
        }
    }
}

impl Drop for RaceHookGuard {
    fn drop(&mut self) {
        race_test_hooks::clear();
    }
}

fn save_sparse_shards_with_threads(
    root: &Path,
    touched_shard_ids: &BTreeSet<LockShardId>,
    rows_by_shard: &BTreeMap<LockShardId, Vec<Entry>>,
    threads: usize,
) -> Result<SparseShardPublish> {
    rayon::ThreadPoolBuilder::new()
        .num_threads(threads)
        .build()
        .unwrap()
        .install(|| {
            save_sparse_shards(
                &layout(root),
                touched_shard_ids,
                rows_by_shard,
                &BTreeMap::new(),
            )
        })
}

/// The identity
/// [`publish_flat_shard_streaming`] returns must equal
/// `hash_shard_bytes` of the exact bytes it published, even though it
/// never rereads the completed temp file to compute that identity --
/// proving the single-pass incremental hasher agrees with the
/// in-memory canonical primitive over the same final bytes.
#[test]
fn publish_flat_shard_streaming_identity_matches_hash_shard_bytes_of_the_published_file() {
    let tmp = tempfile::tempdir().unwrap();
    let entries = vec![
        entry(
            "a.bin",
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        ),
        entry(
            "b.bin",
            "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
        ),
        entry(
            "c.bin",
            "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc",
        ),
    ];
    let mut rows = entries.into_iter();
    let published = publish_flat_shard_streaming(&layout(tmp.path()), || Ok(rows.next()))
        .unwrap()
        .unwrap();

    let on_disk = std::fs::read(tmp.path().join("gat.lock")).unwrap();
    assert_eq!(published.identity, crate::lock::hash_shard_bytes(&on_disk));
}

#[test]
fn streaming_publication_matches_canonical_bytes_across_blocks() {
    let tmp = tempfile::tempdir().unwrap();
    let mut entries = Vec::new();
    for i in 0..3000 {
        let path = format!(
            "{i:05}/é\t{}\r\n",
            "x".repeat(if i == 1500 { 1024 * 1024 } else { 80 })
        );
        entries.push(Entry {
            path: gat_core::lexical_path::GatPath::parse_canonical(&path).unwrap(),
            oid: gat_core::oid::Oid::from_bytes([u8::try_from(i % 256).unwrap(); 32]),
        });
    }
    let expected = Lock {
        entries: entries.clone(),
    }
    .to_string();
    let mut rows = entries.into_iter();
    let receipt = publish_flat_shard_streaming(&layout(tmp.path()), || Ok(rows.next()))
        .unwrap()
        .unwrap();
    let actual = std::fs::read(tmp.path().join("gat.lock")).unwrap();
    assert_eq!(actual, expected.as_bytes());
    assert_eq!(receipt.identity, crate::lock::hash_shard_bytes(&actual));
}

#[test]
fn streaming_source_failure_preserves_existing_file_and_removes_staging_file() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("gat.lock");
    std::fs::write(&path, b"existing lock").unwrap();
    let mut first = Some(entry("a", &"ab".repeat(32)));
    let result = publish_flat_shard_streaming(&layout(tmp.path()), || {
        first.take().map_or_else(
            || {
                Err(LockError::RowSource(Box::new(std::io::Error::other(
                    "source failed",
                ))))
            },
            |entry| Ok(Some(entry)),
        )
    });
    assert!(matches!(result, Err(LockError::RowSource(_))));
    assert_eq!(std::fs::read(path).unwrap(), b"existing lock");
    assert!(!std::fs::read_dir(tmp.path()).unwrap().any(|entry| {
        entry
            .unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with(".tmp-")
    }));
}

#[test]
fn buffered_hashing_handles_partial_writes_and_propagates_failures() {
    use std::io::{self, BufWriter, Write};
    struct Destination {
        bytes: Vec<u8>,
        limit: usize,
        fail_flush: bool,
    }
    impl Write for Destination {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            if self.bytes.len() == self.limit {
                return Err(io::Error::other("write failed"));
            }
            let n = bytes.len().min(7).min(self.limit - self.bytes.len());
            self.bytes.extend_from_slice(&bytes[..n]);
            Ok(n)
        }
        fn flush(&mut self) -> io::Result<()> {
            if self.fail_flush {
                Err(io::Error::other("flush failed"))
            } else {
                Ok(())
            }
        }
    }
    for size in [1, 63, 64, 65_536, 262_144, 1_048_576] {
        for (limit, fail_flush) in [(usize::MAX, false), (101, false), (usize::MAX, true)] {
            let mut sink = HashingWriter {
                writer: Destination {
                    bytes: Vec::new(),
                    limit,
                    fail_flush,
                },
                hasher: Some(blake3::Hasher::new()),
            };
            let input = vec![b'x'; 4097];
            let result = {
                let mut buffered = BufWriter::with_capacity(size, &mut sink);
                buffered.write_all(&input).and_then(|()| buffered.flush())
            };
            assert_eq!(result.is_ok(), limit == usize::MAX && !fail_flush);
            assert_eq!(
                sink.hasher.unwrap().finalize(),
                blake3::hash(&sink.writer.bytes)
            );
            if result.is_ok() {
                assert_eq!(sink.writer.bytes, input);
            }
        }
    }
}

#[test]
fn empty_flat_publication_removes_either_prior_shape() {
    for streaming in [false, true] {
        for prior in [
            None,
            Some(LockShardLevels::FLAT),
            Some(LockShardLevels::new(2).unwrap()),
        ] {
            let tmp = tempfile::tempdir().unwrap();
            if let Some(levels) = prior {
                save(
                    &Lock {
                        entries: vec![entry("data/a.bin", &"ab".repeat(32))],
                    },
                    tmp.path(),
                    levels,
                )
                .unwrap();
            }
            let evidence = if streaming {
                publish_flat_shard_streaming(&layout(tmp.path()), || Ok(None)).unwrap()
            } else {
                publish_flat_shard(&layout(tmp.path()), &[], None).unwrap()
            };
            assert!(evidence.is_none());
            assert!(!tmp.path().join("gat.lock").exists());
        }
    }
}

#[test]
fn last_row_removal_after_reshape_recovery_retires_the_completed_record() {
    use ReshapeRecoveryChoice::{PromoteStaged, RestoreBackup};

    fn check(
        choice: ReshapeRecoveryChoice,
        remove: impl Fn(&crate::RepositoryLayout, LockShardLevels) -> Result<()>,
    ) {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let repo = layout(root);
        let levels = LockShardLevels::new(1).unwrap();
        let lock = Lock {
            entries: vec![entry("only.bin", &"ab".repeat(32))],
        };
        save(&lock, root, LockShardLevels::FLAT).unwrap();
        simulate_crash_after_first_rename(root, &lock, levels).unwrap();
        let (report, _) = crate::LockStore::inspect_repository(&repo).unwrap();
        let id = &report.transactions[0].id;
        crate::LockStore::recover_repository_reshape(&repo, id, choice).unwrap();

        // Repair leaves the completed record for a later clean. A malformed
        // record must stop deletion while the live lock is still intact.
        let txn = crate::lock::reshape_record::reshape_root(root).join(id);
        let path = txn.join("txn.json");
        let record = std::fs::read(&path).unwrap();
        std::fs::write(&path, "invalid").unwrap();
        assert!(remove(&repo, levels).is_err());
        assert_eq!(load(root).unwrap(), lock);
        std::fs::write(&path, record).unwrap();

        remove(&repo, levels).unwrap();
        assert!(load(root).unwrap().entries.is_empty());
        let (report, view) = crate::LockStore::inspect_repository(&repo).unwrap();
        assert!(report.transactions.is_empty());
        assert!(view.unwrap().is_empty());
    }

    check(RestoreBackup, |repo, _| {
        publish_flat_shard(repo, &[], None).map(drop)
    });
    check(RestoreBackup, |repo, _| {
        publish_flat_shard_streaming(repo, || Ok(None)).map(drop)
    });
    check(PromoteStaged, |repo, levels| {
        let touched = BTreeSet::from([LockShardId::for_path(&gp("only.bin"), levels)]);
        save_sparse_shards(repo, &touched, &BTreeMap::new(), &BTreeMap::new()).map(drop)
    });
    check(PromoteStaged, |repo, levels| {
        publish_complete_with_evidence(repo, Lock::default().ordered_entries(), levels).map(drop)
    });
}

#[cfg(unix)]
#[test]
fn empty_flat_publication_rejects_symlinks_without_removing_the_target() {
    for streaming in [false, true] {
        let tmp = tempfile::tempdir().unwrap();
        let target = tmp.path().join("target");
        std::fs::write(&target, "preserve").unwrap();
        let link = tmp.path().join("gat.lock");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let result = if streaming {
            publish_flat_shard_streaming(&layout(tmp.path()), || Ok(None))
        } else {
            publish_flat_shard(&layout(tmp.path()), &[], None)
        };
        assert!(result.is_err());
        assert!(std::fs::symlink_metadata(&link).unwrap().is_symlink());
        assert_eq!(std::fs::read_to_string(target).unwrap(), "preserve");
    }
}

#[test]
fn exact_sharded_lookup_preserves_directory_fallback_and_full_validation() {
    for levels in [
        LockShardLevels::new(1).unwrap(),
        LockShardLevels::new(2).unwrap(),
    ] {
        let tmp = tempfile::tempdir().unwrap();
        let lock = Lock {
            entries: (0..50)
                .map(|i| entry(&format!("data/{i:04}é\t.bin"), &"ab".repeat(32)))
                .collect(),
        };
        save(&lock, tmp.path(), levels).unwrap();
        let exact = lock.entries[25].path.as_str();
        let mut rows = Vec::new();
        visit_lock_rows_validated(
            tmp.path(),
            Some(exact),
            |_| true,
            |row| {
                rows.push(Entry::from(row));
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(rows, vec![lock.entries[25].clone()]);
        rows.clear();
        visit_lock_rows_validated(
            tmp.path(),
            Some("data"),
            |path| path.starts_with("data/"),
            |row| {
                rows.push(Entry::from(row));
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(rows, lock.entries);
        let owner = LockShardId::for_path(&lock.entries[25].path, levels);
        let other = list_shard_files(tmp.path())
            .unwrap()
            .into_iter()
            .find(|file| file.shard_id != owner)
            .unwrap();
        use std::io::Write;
        std::fs::OpenOptions::new()
            .append(true)
            .open(other.full_path)
            .unwrap()
            .write_all(b"\n")
            .unwrap();
        assert!(visit_oids(tmp.path(), |_| panic!("OID emitted before validation")).is_err());
        assert!(
            visit_lock_rows_validated(
                tmp.path(),
                Some(exact),
                |_| panic!("selection before validation"),
                |_| panic!("emission before validation")
            )
            .is_err()
        );
    }
}

#[test]
fn single_file_visits_validate_before_callbacks() {
    for levels in [LockShardLevels::FLAT, LockShardLevels::new(1).unwrap()] {
        let tmp = tempfile::tempdir().unwrap();
        let lock = Lock {
            entries: vec![entry("data/aé\t.bin", &"ab".repeat(32))],
        };
        save(&lock, tmp.path(), levels).unwrap();
        let files = list_shard_files(tmp.path()).unwrap();
        assert_eq!(files.len(), 1);
        let mut rows = Vec::new();
        visit_lock_rows_validated(
            tmp.path(),
            None,
            |_| true,
            |row| {
                rows.push(Entry::from(row));
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(rows, lock.entries);
        use std::io::Write;
        std::fs::OpenOptions::new()
            .append(true)
            .open(&files[0].full_path)
            .unwrap()
            .write_all(b"invalid row\n")
            .unwrap();
        assert!(visit_oids(tmp.path(), |_| panic!("OID before validation")).is_err());
        assert!(
            visit_lock_rows_validated(
                tmp.path(),
                None,
                |_| panic!("selection before validation"),
                |_| panic!("emission before validation")
            )
            .is_err()
        );
    }
}

#[test]
fn oid_visit_rejects_a_shard_that_vanishes_after_discovery() {
    use crate::file_state::FileStateError;

    let mut lock = Lock::default();
    insert(&mut lock, "a.bin", "a".repeat(64));
    insert(&mut lock, "b.bin", "b".repeat(64));
    for levels in [LockShardLevels::FLAT, LockShardLevels::new(1).unwrap()] {
        let tmp = tempfile::tempdir().unwrap();
        save(&lock, tmp.path(), levels).unwrap();
        let files = list_shard_files(tmp.path()).unwrap();
        assert_eq!(files.len(), if levels.is_flat() { 1 } else { 2 });
        let last = &files.last().unwrap().full_path;
        let _guard = crate::file_state::read_test_hooks::install(last.clone(), |path| {
            std::fs::remove_file(path).unwrap();
        });

        let error = visit_oids(tmp.path(), |_| panic!("incomplete keep set")).unwrap_err();
        assert!(matches!(error, LockError::Io { path, source, .. }
            if &path == last && source.kind() == std::io::ErrorKind::NotFound));

        // A disappearance before the initial stat retains its coherence error.
        assert!(matches!(read_files(&files),
            Err(LockError::FileState(FileStateError::NotRegularFile { path })) if &path == last));
    }
}

#[test]
fn validated_visits_consume_the_certified_generation_once() {
    for levels in [LockShardLevels::FLAT, LockShardLevels::new(2).unwrap()] {
        let tmp = tempfile::tempdir().unwrap();
        let entries = (0..500)
            .map(|i| entry(&format!("data/{i:04}é\t.bin"), &"ab".repeat(32)))
            .collect();
        let lock = Lock { entries };
        save(&lock, tmp.path(), levels).unwrap();
        let files = list_shard_files(tmp.path()).unwrap();
        let before = super::super::test_support::full_shard_text_reads();
        let mut rows = Vec::new();
        visit_lock_rows_validated(
            tmp.path(),
            None,
            |_| true,
            |row| {
                if rows.is_empty() {
                    // Source handles must already be closed, including on Windows.
                    for file in &files {
                        std::fs::remove_file(&file.full_path).unwrap();
                    }
                }
                rows.push(Entry::from(row));
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(rows, lock.entries);
        assert_eq!(
            super::super::test_support::full_shard_text_reads() - before,
            files.len()
        );
    }
}

fn resident_shard(path: &str) -> ResidentShard {
    let text = format!("{}\n{}\t{path}\n", super::super::VERSION, "ab".repeat(32));
    ResidentShard::parse(LockShardId::flat(), text, ()).unwrap()
}

#[test]
fn directory_length_collisions_require_an_exact_merge() {
    let levels = LockShardLevels::new(2).unwrap();
    let shard = |path: &str| {
        let id = LockShardId::for_path(&gp(path), levels);
        ResidentShard::from_decoded((id, resident_shard(path).view), ())
    };
    for len in [2, 63, 64, 65, 127, 128, 129] {
        let name = format!("é{}", "a".repeat(len - 2));
        let child = format!("{name}/sub/file");
        // Keep the middle and final bytes equal while adding exactly
        // one full turn to the length mask, including for two-byte é.
        let pad = if len == 2 {
            "é".repeat(16)
        } else {
            "a".repeat(32)
        };
        let unrelated = format!("{pad}{name}{pad}");
        for (file, conflict) in [(&name, true), (&unrelated, false)] {
            let mut shards = [shard(file), shard(&child)];
            shards.sort_unstable_by_key(|s| s.id);
            assert_ne!(shards[0].id, shards[1].id);
            assert!(!can_skip_merge(&shards));
            assert_eq!(certify_shards(&mut shards).is_err(), conflict);
        }
    }
}

#[test]
fn resident_merge_prefix_validation_agrees_with_pairwise_reference() {
    let paths = [
        "foo",
        "foo.bar",
        "foo/bar",
        "foo/bar/baz",
        "foo0",
        "a",
        "a/b",
        "a.b",
        "é",
        "é/x",
    ];
    for a in paths {
        for b in paths {
            for c in paths {
                let selected = [a, b, c];
                let invalid = selected.iter().enumerate().any(|(i, x)| {
                    selected[i + 1..].iter().any(|y| {
                        x == y
                            || x.strip_prefix(y).is_some_and(|s| s.starts_with('/'))
                            || y.strip_prefix(x).is_some_and(|s| s.starts_with('/'))
                    })
                });
                let mut shards = selected.map(resident_shard);
                assert_eq!(
                    certify_resident_shards(&mut shards).is_err(),
                    invalid,
                    "{selected:?}"
                );
            }
        }
    }
}

#[test]
fn merged_duplicates_outrank_placement_and_earlier_prefix_conflicts() {
    let misplaced = |path: &str| ResidentShard {
        placement_error: Some(Box::new(
            LockDomainError::MisplacedShardRow {
                path: path.to_owned(),
                actual: "gat.lock/00.tsv".into(),
                expected: "gat.lock/01.tsv".into(),
            }
            .into(),
        )),
        ..resident_shard(path)
    };

    // The duplicate may be the first conflicting descendant itself or
    // come later in the merge. Shard order differs from path order.
    for duplicate in ["a", "a/b", "z"] {
        let mut shards = [
            misplaced("z"),
            resident_shard("a/b"),
            resident_shard("a"),
            resident_shard("a-"),
            resident_shard(duplicate),
        ];
        assert!(matches!(
            certify_resident_shards(&mut shards),
            Err(LockError::Domain(LockDomainError::PathInMultipleShards { path }))
                if path == duplicate
        ));
    }

    let mut shards = [misplaced("z"), misplaced("a/b"), resident_shard("a")];
    assert!(matches!(
        certify_resident_shards(&mut shards),
        Err(LockError::Domain(LockDomainError::MisplacedShardRow { path, .. })) if path == "z"
    ));

    let mut shards = ["z", "z/b", "a/b", "a-", "a"].map(resident_shard);
    assert!(matches!(
        certify_resident_shards(&mut shards),
        Err(LockError::Domain(LockDomainError::DirectoryPrefixConflict { ancestor, descendant }))
            if ancestor == "a" && descendant == "a/b"
    ));
}

#[test]
fn merged_paths_follow_row_order_across_empty_and_exhausted_shards() {
    let shards: &[&[(&str, u8)]] = &[
        &[("b", 1), ("d", 2)],
        &[],
        &[("a", 3), ("b", 4)],
        &[("c", 5)],
    ];
    let rows = || {
        shards.iter().map(|shard| {
            shard.iter().map(|&(name, tag)| {
                (
                    GatPathRef::parse_canonical(name).unwrap(),
                    Oid::from_bytes([tag; 32]),
                )
            })
        })
    };
    // Both "b" rows survive the merge in shard order, with their own OIDs.
    let expected = [
        ("a", 3, 2),
        ("b", 1, 0),
        ("b", 4, 2),
        ("c", 5, 3),
        ("d", 2, 0),
    ];
    let actual = merged_rows(rows())
        .map(|(path, oid, owner)| (path.as_str(), oid.as_bytes()[0], owner))
        .collect::<Vec<_>>();
    assert_eq!(actual, expected);
    let paths = merged_paths(rows()).map(GatPathRef::as_str);
    assert!(paths.eq(expected.map(|(path, _, _)| path)));
}

#[test]
fn duplicate_search_after_a_prefix_conflict_uses_one_merge() {
    use crate::lock::test_support::merge_head_comparisons;

    // The final two rows duplicate a decoded path after two earlier conflicts.
    let mut shards = ["z", "a", "a/b", "a-", r"z/\x09", r"z/\x09"].map(resident_shard);
    let before = merge_head_comparisons();
    let rows = merged_paths(shards.iter().map(|shard| shard.view.rows())).count();
    let one_merge = merge_head_comparisons() - before;
    assert_eq!(rows, shards.len());

    let before = merge_head_comparisons();
    assert!(matches!(
        certify_resident_shards(&mut shards),
        Err(LockError::Domain(LockDomainError::PathInMultipleShards { path })) if path == "z/\t"
    ));
    assert!(merge_head_comparisons() - before <= one_merge);
}

#[test]
fn large_flat_and_sharded_writes_stream_canonical_bytes_and_borrow_rows() {
    let path = format!("data/{}é\r\n", "x".repeat(1024 * 1024));
    for levels in [LockShardLevels::FLAT, LockShardLevels::new(1).unwrap()] {
        let tmp = tempfile::tempdir().unwrap();
        let entry = entry(&path, &"ab".repeat(32));
        let lock = Lock {
            entries: vec![entry],
        };
        save(&lock, tmp.path(), levels).unwrap();
        let files = list_shard_files(tmp.path()).unwrap();
        assert_eq!(files.len(), 1);
        let canonical = lock.to_string();
        assert_eq!(
            std::fs::read_to_string(&files[0].full_path).unwrap(),
            canonical,
        );
        let result = save_with_publication(lock.ordered_entries(), tmp.path(), levels).unwrap();
        let shard = result.into_shards().pop().unwrap();
        let bytes = std::fs::read(&files[0].full_path).unwrap();
        assert_eq!(bytes, canonical.as_bytes());
        assert_eq!(shard.identity(), super::super::hash_shard_bytes(&bytes));
        let mut rows = shard.entries.rows();
        let (borrowed, oid) = rows.next().unwrap();
        assert_eq!(borrowed.as_str(), path);
        assert_eq!(oid, lock.entries[0].oid);
        assert_eq!(borrowed.as_ptr(), lock.entries[0].path.as_str().as_ptr());
        assert!(rows.next().is_none());
    }
}

#[test]
fn flat_publication_orders_borrowed_rows_from_an_unordered_lock() {
    let root = tempfile::tempdir().unwrap();
    let lock = Lock {
        entries: vec![entry("z", &"ab".repeat(32)), entry("a", &"cd".repeat(32))],
    };
    let evidence =
        save_with_publication(lock.ordered_entries(), root.path(), LockShardLevels::FLAT).unwrap();
    let shard = evidence.into_shards().pop().unwrap();
    let mut rows = shard.entries.rows();
    for entry in lock.entries.iter().rev() {
        let (path, oid) = rows.next().unwrap();
        assert_eq!((path, oid), (entry.path.as_borrowed(), entry.oid));
        assert_eq!(path.as_ptr(), entry.path.as_str().as_ptr());
    }
    assert!(rows.next().is_none());
    assert_eq!(
        std::fs::read_to_string(root.path().join("gat.lock")).unwrap(),
        lock.to_string()
    );
}

#[test]
fn flat_read_rejects_a_valid_replacement_between_the_stat_and_the_read() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("gat.lock");
    let original = Lock {
        entries: vec![entry("a.bin", &"ab".repeat(32))],
    };
    std::fs::write(&path, original.to_string()).unwrap();

    // Both documents are valid, but the observation straddles the change.
    let _guard = crate::file_state::read_test_hooks::install(path, |path| {
        std::fs::write(path, Lock::default().to_string()).unwrap();
    });
    assert!(matches!(
        read(tmp.path()),
        Err(LockError::FileState(
            crate::file_state::FileStateError::Observed { .. }
        ))
    ));
}

#[test]
fn inspection_retries_a_reshape_with_the_new_depth_and_rows() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let mut lock = Lock::default();
    insert(&mut lock, "a.bin", "a".repeat(64));
    save(&lock, root, LockShardLevels::new(1).unwrap()).unwrap();
    let original = list_shard_files(root).unwrap().pop().unwrap();

    let staged = root.join("staged");
    std::fs::create_dir(&staged).unwrap();
    let depth = LockShardLevels::new(2).unwrap();
    insert(&mut lock, "b.bin", "b".repeat(64));
    save(&lock, &staged, depth).unwrap();

    // Replace the entire tree after discovery, before reading its only shard.
    let live = root.join("gat.lock");
    let backup = root.join("backup");
    let _guard = crate::file_state::read_test_hooks::install(original.full_path, move |_| {
        std::fs::rename(&live, &backup).unwrap();
        std::fs::rename(staged.join("gat.lock"), &live).unwrap();
    });
    let (state, view) = crate::LockStore::inspect_repository(&layout(root)).unwrap();
    assert!(matches!(
        state.live,
        crate::LiveLockState::Valid { shard_levels, entries: 2 } if shard_levels == depth
    ));
    assert!(
        view.unwrap()
            .ordered_entries(None)
            .eq(lock.entries.iter().map(Entry::as_borrowed))
    );
}

#[test]
fn coherent_shard_disappearance_preserves_the_shape_retry_boundary() {
    use crate::file_state::FileStateError;
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("missing.tsv");
    assert!(
        preserve_missing_shard_error(FileStateError::NotRegularFile { path: path.clone() }.into())
            .is_not_found_race()
    );
    std::fs::write(&path, b"changed").unwrap();
    assert!(matches!(
        preserve_missing_shard_error(FileStateError::Observed { path }.into()),
        LockError::FileState(FileStateError::Observed { .. })
    ));
    assert!(
        !preserve_missing_shard_error(
            FileStateError::NotRegularFile {
                path: tmp.path().to_path_buf()
            }
            .into()
        )
        .is_not_found_race()
    );
}

#[test]
fn load_returns_empty_lock_when_file_missing() {
    let tmp = tempfile::tempdir().unwrap();
    assert_eq!(load(tmp.path()).unwrap(), Lock::default());
}

#[test]
fn flat_visit_certifies_the_file_once_and_borrows_the_selected_rows() {
    // Core parse probes are thread-local; this pool cannot share counters
    // with other tests or split validation across workers.
    rayon::ThreadPoolBuilder::new()
        .num_threads(1)
        .build()
        .unwrap()
        .install(|| {
            let tmp = tempfile::tempdir().unwrap();
            let mut lock = Lock::default();
            insert(&mut lock, "a.bin", "a".repeat(64));
            insert(&mut lock, "data/b.bin", "b".repeat(64));
            insert(&mut lock, "data/c.bin", "c".repeat(64));
            save(
                &lock,
                tmp.path(),
                crate::lock::LockShardLevels::new(0).unwrap(),
            )
            .unwrap();

            let before = crate::lock::test_support::file_validation_parses();
            let owned = gat_core::lock::test_probes::owned_entries();
            let mut kept = Vec::new();
            visit_lock_rows_validated(
                tmp.path(),
                None,
                |path| path.starts_with("data/"),
                |entry| {
                    kept.push(entry.path.to_owned());
                    Ok(())
                },
            )
            .unwrap();
            assert_eq!(
                crate::lock::test_support::file_validation_parses() - before,
                1,
                "a flat lock must be certified exactly once"
            );
            assert_eq!(gat_core::lock::test_probes::owned_entries(), owned);
            assert_eq!(kept, vec!["data/b.bin", "data/c.bin"]);
        });
}

#[test]
fn exact_flat_lookup_preserves_selection_and_validation_timing() {
    use std::cell::Cell;
    let tmp = tempfile::tempdir().unwrap();
    let mut lock = Lock::default();
    for path in ["data/a.bin", "data/b.bin", "other.bin"] {
        insert(&mut lock, path, "a".repeat(64));
    }
    save(&lock, tmp.path(), LockShardLevels::FLAT).unwrap();
    for (exact, accept, expected_calls, expected_rows) in [
        ("other.bin", true, 1, vec!["other.bin"]),
        ("other.bin", false, 1, vec![]),
        ("data", true, 3, vec!["data/a.bin", "data/b.bin"]),
    ] {
        let calls = Cell::new(0);
        let mut rows = Vec::new();
        visit_lock_rows_validated(
            tmp.path(),
            Some(exact),
            |path| {
                calls.set(calls.get() + 1);
                accept && path.starts_with(exact)
            },
            |entry| {
                rows.push(entry.path.to_string());
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(calls.get(), expected_calls);
        assert_eq!(rows, expected_rows);
    }
    let corrupt = format!("{}{}\tz.bin\n", lock, "G".repeat(64));
    std::fs::write(tmp.path().join("gat.lock"), corrupt).unwrap();
    let calls = Cell::new(0);
    let result = visit_lock_rows_validated(
        tmp.path(),
        Some("data/a.bin"),
        |_| {
            calls.set(calls.get() + 1);
            true
        },
        |_| {
            calls.set(calls.get() + 1);
            Ok(())
        },
    );
    assert!(result.is_err());
    assert_eq!(calls.get(), 0);
}

#[test]
fn multi_shard_selection_certifies_each_source_once() {
    // Core parse probes are thread-local; this pool cannot share counters
    // with other tests or split validation across workers.
    rayon::ThreadPoolBuilder::new()
        .num_threads(1)
        .build()
        .unwrap()
        .install(|| {
            let tmp = tempfile::tempdir().unwrap();
            let mut lock = Lock::default();
            for i in 0..40 {
                insert(&mut lock, &format!("data/f{i:03}.bin"), format!("{i:064x}"));
            }
            save(
                &lock,
                tmp.path(),
                crate::lock::LockShardLevels::new(2).unwrap(),
            )
            .unwrap();

            let before = crate::lock::test_support::file_validation_parses();
            let shard_count = list_shard_files(tmp.path()).unwrap().len();
            let mut kept = Vec::new();
            visit_lock_rows_validated(
                tmp.path(),
                None,
                |path| path == "data/f007.bin",
                |entry| {
                    kept.push(entry.path.to_owned());
                    Ok(())
                },
            )
            .unwrap();
            assert_eq!(
                crate::lock::test_support::file_validation_parses() - before,
                shard_count,
                "selection parses each source exactly once"
            );
            assert_eq!(kept, vec!["data/f007.bin".to_string()]);
        });
}

#[test]
fn visit_lock_rows_validated_rejects_a_mixed_depth_completed_tree() {
    // A completed live `gat.lock/` tree is always uniformly sharded
    // A mixed-depth tree (e.g. an interrupted
    // reshape that wrote the new-depth shard before removing the
    // old-depth one) must be rejected as a topology error, not
    // silently processed (or misreported as a cross-shard
    // duplicate) just because each row still passes its own shard's
    // placement check.
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("gat.lock");
    let oid_a = "a".repeat(64);
    let oid_b = "b".repeat(64);
    let shallow = LockShardId::for_path(&gp("shared.bin"), LockShardLevels::new(1).unwrap());
    let deep = LockShardId::for_path(&gp("shared.bin"), LockShardLevels::new(2).unwrap());
    assert_ne!(shallow, deep);
    for (shard_id, oid) in [(&shallow, &oid_a), (&deep, &oid_b)] {
        let canonical = shard_id.to_canonical_string();
        let rel = canonical.strip_prefix("gat.lock/").unwrap();
        let path = dir.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            path,
            format!("{0}\n{oid}\tshared.bin\n", super::super::VERSION),
        )
        .unwrap();
    }

    let err = visit_lock_rows_validated(tmp.path(), None, |_| true, |_| Ok(())).unwrap_err();
    assert!(
        format!("{err:#}").contains("more than one shard depth"),
        "expected a mixed-shard-topology error, got {err:#}"
    );
}

#[test]
fn visit_lock_rows_validated_detects_a_same_shard_duplicate_path() {
    // A duplicate within one shard's own ordered rows must be reported
    // the same way `ValidatedLockFile`/`Lock::parse` always have --
    // "appears more than once" -- not misreported as a cross-shard
    // duplicate just because the merge walk's single global `open`
    // stack also happens to be where cross-shard duplicates are
    // caught; validation and failure behavior must remain stable.
    let tmp = tempfile::tempdir().unwrap();
    let oid = "a".repeat(64);
    std::fs::write(
        tmp.path().join("gat.lock"),
        format!(
            "{0}\n{oid}\tshared.bin\n{oid}\tshared.bin\n",
            super::super::VERSION
        ),
    )
    .unwrap();

    let err = visit_lock_rows_validated(tmp.path(), None, |_| true, |_| Ok(())).unwrap_err();
    let message = format!("{err:#}");
    assert!(
        message.contains("tracked more than once"),
        "expected a same-shard duplicate-path error, got {message}"
    );
    assert!(
        !message.contains("tracked by more than one shard"),
        "a same-shard duplicate must not be reported as a cross-shard one, got {message}"
    );
}

#[test]
fn visit_lock_rows_validated_accepts_a_crlf_flat_lock() {
    // A hand-edited (or Windows-checked-out) flat `gat.lock` using
    // `CRLF` line endings must parse identically through the shard's
    // certified reader as its `LF` counterpart.
    let tmp = tempfile::tempdir().unwrap();
    let oid_a = "a".repeat(64);
    let oid_b = "b".repeat(64);
    std::fs::write(
        tmp.path().join("gat.lock"),
        format!(
            "{}\r\n{oid_a}\ta.bin\r\n{oid_b}\tdata/b.bin\r\n",
            super::super::VERSION
        ),
    )
    .unwrap();

    let mut kept = Vec::new();
    visit_lock_rows_validated(
        tmp.path(),
        None,
        |_| true,
        |entry| {
            kept.push(entry.path.to_owned());
            Ok(())
        },
    )
    .unwrap();
    assert_eq!(kept, vec!["a.bin".to_string(), "data/b.bin".to_string()]);
}

#[test]
fn visit_lock_rows_validated_accepts_crlf_across_multiple_shards() {
    let tmp = tempfile::tempdir().unwrap();
    let mut lock = Lock::default();
    for i in 0..40 {
        insert(&mut lock, &format!("data/f{i:03}.bin"), format!("{i:064x}"));
    }
    save(
        &lock,
        tmp.path(),
        crate::lock::LockShardLevels::new(2).unwrap(),
    )
    .unwrap();

    // Rewrite every shard file on disk from LF to CRLF in place,
    // simulating content that was checked out (or hand-edited) with
    // CRLF line endings while keeping the same rows/order.
    for shard in list_shard_files(tmp.path()).unwrap() {
        let text = std::fs::read_to_string(&shard.full_path).unwrap();
        let crlf = text.replace('\n', "\r\n");
        std::fs::write(&shard.full_path, crlf).unwrap();
    }

    let mut kept = Vec::new();
    visit_lock_rows_validated(
        tmp.path(),
        None,
        |_| true,
        |entry| {
            kept.push(entry.path.to_owned());
            Ok(())
        },
    )
    .unwrap();
    assert_eq!(kept.len(), 40);
    assert_eq!(kept, {
        let mut sorted = kept.clone();
        sorted.sort();
        sorted
    });
}

#[test]
fn visit_lock_rows_validated_rejects_unordered_shards_before_callbacks() {
    let tmp = tempfile::tempdir().unwrap();
    let mut lock = Lock::default();
    for i in 0..20 {
        insert(&mut lock, &format!("data/f{i:03}.bin"), format!("{i:064x}"));
    }
    save(
        &lock,
        tmp.path(),
        crate::lock::LockShardLevels::new(1).unwrap(),
    )
    .unwrap();

    // Keep placement valid but violate mandatory within-file ordering.
    let shard = list_shard_files(tmp.path())
        .unwrap()
        .into_iter()
        .find(|shard| {
            std::fs::read_to_string(&shard.full_path)
                .unwrap()
                .lines()
                .filter(|line| !line.is_empty() && *line != super::super::VERSION)
                .count()
                >= 2
        })
        .expect("fixture must produce a shard with at least two rows");
    let text = std::fs::read_to_string(&shard.full_path).unwrap();
    let mut lines: Vec<&str> = text.lines().collect();
    let (header, rows) = lines.split_at_mut(1);
    assert_eq!(header[0], super::super::VERSION);
    rows.reverse();
    let reordered = format!("{}\n{}\n", header[0], rows.join("\n"));
    assert_ne!(reordered, text, "reversing rows must actually change order");
    std::fs::write(&shard.full_path, reordered).unwrap();

    let error = visit_lock_rows_validated(
        tmp.path(),
        None,
        |_| panic!("selection before certification"),
        |_| panic!("emission before certification"),
    )
    .unwrap_err();
    assert!(format!("{error:#}").contains("strictly increasing order"));
}

#[test]
fn visit_lock_rows_validation_errors_are_unchanged() {
    let cases = [
        (
            format!(
                "{0}\n{1}\tshared.bin\n{2}\tshared.bin\n",
                super::super::VERSION,
                "a".repeat(64),
                "b".repeat(64)
            ),
            "tracked more than once",
        ),
        (
            format!(
                "{0}\n{1}\tfoo\n{2}\tfoo/bar\n",
                super::super::VERSION,
                "a".repeat(64),
                "b".repeat(64)
            ),
            "directory prefix",
        ),
        (
            format!(
                "{}\n\"bad.bin\"\tsha256:{}\n",
                super::super::VERSION,
                "a".repeat(64)
            ),
            "expected a TAB",
        ),
    ];

    for (i, (text, needle)) in cases.into_iter().enumerate() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("gat.lock"), text).unwrap();
        let err = visit_lock_rows_validated(tmp.path(), None, |_| true, |_| Ok(())).unwrap_err();
        assert!(
            format!("{err:#}").contains(needle),
            "case {i}: expected {needle:?} in {err:#}"
        );
    }
}

#[test]
fn visit_lock_rows_validated_selects_the_next_merge_head_in_roughly_n_log_q_comparisons() {
    // The k-way merge must pick the next row across shards with a
    // heap (`O(log shards)` per row), not a linear scan over every
    // shard's pending head for every emitted row (`O(shards)` per
    // row) -- the difference is only visible with enough shards that
    // `shards` and `log2(shards)` are clearly distinguishable.
    let tmp = tempfile::tempdir().unwrap();
    let mut lock = Lock::default();
    // Hundreds of shards already separate heap and linear-scan costs.
    let rows = 256;
    for i in 0..rows {
        insert(&mut lock, &format!("data/f{i:05}.bin"), format!("{i:064x}"));
    }
    save(
        &lock,
        tmp.path(),
        crate::lock::LockShardLevels::new(1).unwrap(),
    )
    .unwrap();
    let shard_count = list_shard_files(tmp.path()).unwrap().len();
    assert!(
        shard_count >= 128,
        "fixture must distinguish heap and scan costs"
    );

    let before = crate::lock::test_support::merge_head_comparisons();
    let mut kept = 0;
    visit_lock_rows_validated(
        tmp.path(),
        None,
        |_| true,
        |_| {
            kept += 1;
            Ok(())
        },
    )
    .unwrap();
    let comparisons = crate::lock::test_support::merge_head_comparisons() - before;
    assert_eq!(kept, rows);

    let linear_scan_cost = rows * shard_count;
    assert!(
        comparisons < linear_scan_cost / 4,
        "expected roughly n*log(shards) ({}) merge-head comparisons for {rows} rows \
         across {shard_count} shards, got {comparisons}, which is too close to the \
         n*shards linear-scan cost of {linear_scan_cost}",
        rows * usize::try_from(shard_count.next_power_of_two().ilog2()).unwrap()
    );
}

#[test]
fn save_leaves_no_leftover_temp_files() {
    let tmp = tempfile::tempdir().unwrap();
    let mut lock = Lock::default();
    insert(&mut lock, "a.bin", "a".repeat(64));
    save(
        &lock,
        tmp.path(),
        crate::lock::LockShardLevels::new(0).unwrap(),
    )
    .unwrap();
    let leftovers: Vec<_> = std::fs::read_dir(tmp.path())
        .unwrap()
        .filter_map(std::result::Result::ok)
        .filter(|e| e.file_name() != "gat.lock")
        .collect();
    assert!(leftovers.is_empty(), "leftover entries: {leftovers:?}");
}

#[test]
fn save_from_concurrent_threads_never_leaves_a_corrupted_or_partial_lock_file() {
    // Many threads race to save distinct lock contents to the same
    // `gat.lock` path concurrently. Whichever writer wins, the file on
    // disk must always parse as one writer's complete, valid lock --
    // never a torn mix of two, and never left unparseable.
    let tmp = tempfile::tempdir().unwrap();
    let candidates: Vec<Lock> = (0..12)
        .map(|i| {
            let mut lock = Lock::default();
            insert(&mut lock, &format!("file-{i}.bin"), "a".repeat(64));
            lock
        })
        .collect();
    std::thread::scope(|s| {
        for lock in &candidates {
            let root = tmp.path();
            s.spawn(move || {
                save(lock, root, crate::lock::LockShardLevels::new(0).unwrap()).unwrap();
            });
        }
    });
    let loaded = load(tmp.path()).unwrap();
    assert!(
        candidates.contains(&loaded),
        "final gat.lock wasn't any single writer's complete content"
    );
}

#[test]
fn save_then_load_roundtrips_sorted_by_path() {
    let tmp = tempfile::tempdir().unwrap();
    let mut lock = Lock::default();
    insert(&mut lock, "z.bin", "a".repeat(64));
    insert(&mut lock, "a.bin", "b".repeat(64));
    save(
        &lock,
        tmp.path(),
        crate::lock::LockShardLevels::new(0).unwrap(),
    )
    .unwrap();
    let loaded = load(tmp.path()).unwrap();
    assert_eq!(
        loaded
            .entries
            .iter()
            .map(|e| e.path.as_str())
            .collect::<Vec<_>>(),
        vec!["a.bin", "z.bin"]
    );
}

#[test]
fn flat_save_writes_the_canonical_lock_file() {
    let tmp = tempfile::tempdir().unwrap();
    let mut lock = Lock::default();
    insert(&mut lock, "a.bin", "d".repeat(64));
    save(
        &lock,
        tmp.path(),
        crate::lock::LockShardLevels::new(0).unwrap(),
    )
    .unwrap();
    assert!(tmp.path().join("gat.lock").is_file());
    assert_eq!(
        std::fs::read_to_string(tmp.path().join("gat.lock")).unwrap(),
        format!(
            // hygiene-ok: fixed, human-readable spec-URL header compared byte-for-byte; never dereferenced as a network address.
            "version https://getgat.dev/spec/lock-v1\n{0}\ta.bin\n",
            "d".repeat(64)
        )
    );
}

#[test]
fn sharded_save_then_load_roundtrips_regardless_of_depth() {
    for levels in (1..=4u8).map(|n| LockShardLevels::new(n).unwrap()) {
        let tmp = tempfile::tempdir().unwrap();
        let mut lock = Lock::default();
        for i in 0..40 {
            insert(&mut lock, &format!("file-{i}.bin"), "a".repeat(64));
        }
        save(&lock, tmp.path(), levels).unwrap();
        assert!(
            tmp.path().join("gat.lock").is_dir(),
            "levels={levels:?} should produce a directory"
        );
        let mut loaded = load(tmp.path()).unwrap();
        loaded.entries.sort_by(|a, b| a.path.cmp(&b.path));
        let mut expected = lock.entries.clone();
        expected.sort_by(|a, b| a.path.cmp(&b.path));
        assert_eq!(loaded.entries, expected, "levels={levels:?}");
    }
}

#[test]
fn sharded_save_spreads_entries_across_more_than_one_shard_file() {
    let tmp = tempfile::tempdir().unwrap();
    let mut lock = Lock::default();
    for i in 0..64 {
        insert(&mut lock, &format!("file-{i}.bin"), "a".repeat(64));
    }
    save(
        &lock,
        tmp.path(),
        crate::lock::LockShardLevels::new(1).unwrap(),
    )
    .unwrap();
    let mut shard_files = Vec::new();
    shard::collect_files(&tmp.path().join("gat.lock"), &mut shard_files).unwrap();
    assert!(
        shard_files.len() > 1,
        "expected entries to land in more than one shard file, got {shard_files:?}"
    );
}

#[test]
fn reshaping_from_flat_to_sharded_removes_the_old_flat_file() {
    let tmp = tempfile::tempdir().unwrap();
    let mut lock = Lock::default();
    insert(&mut lock, "a.bin", "a".repeat(64));
    insert(&mut lock, "data/b.bin", "b".repeat(64));
    save(
        &lock,
        tmp.path(),
        crate::lock::LockShardLevels::new(0).unwrap(),
    )
    .unwrap();
    assert!(tmp.path().join("gat.lock").is_file());

    save(
        &lock,
        tmp.path(),
        crate::lock::LockShardLevels::new(2).unwrap(),
    )
    .unwrap();
    assert!(tmp.path().join("gat.lock").is_dir());
    let loaded = load(tmp.path()).unwrap();
    assert_eq!(loaded.entries.len(), 2);
}

#[test]
fn reshaping_from_sharded_to_flat_removes_the_old_directory() {
    let tmp = tempfile::tempdir().unwrap();
    let mut lock = Lock::default();
    insert(&mut lock, "a.bin", "a".repeat(64));
    insert(&mut lock, "data/b.bin", "b".repeat(64));
    save(
        &lock,
        tmp.path(),
        crate::lock::LockShardLevels::new(2).unwrap(),
    )
    .unwrap();
    assert!(tmp.path().join("gat.lock").is_dir());

    save(
        &lock,
        tmp.path(),
        crate::lock::LockShardLevels::new(0).unwrap(),
    )
    .unwrap();
    assert!(tmp.path().join("gat.lock").is_file());
    let loaded = load(tmp.path()).unwrap();
    assert_eq!(loaded.entries.len(), 2);
}

#[test]
fn changing_shard_levels_removes_stale_shard_files_at_the_old_depth() {
    let tmp = tempfile::tempdir().unwrap();
    let mut lock = Lock::default();
    for i in 0..20 {
        insert(&mut lock, &format!("file-{i}.bin"), "a".repeat(64));
    }
    save(
        &lock,
        tmp.path(),
        crate::lock::LockShardLevels::new(2).unwrap(),
    )
    .unwrap();
    save(
        &lock,
        tmp.path(),
        crate::lock::LockShardLevels::new(1).unwrap(),
    )
    .unwrap();

    let mut shard_files = Vec::new();
    shard::collect_files(&tmp.path().join("gat.lock"), &mut shard_files).unwrap();
    assert!(
        shard_files
            .iter()
            .all(|f| f.parent().unwrap().ends_with("gat.lock")),
        "no shard file should remain nested under a stale level-2 subdirectory: {shard_files:?}"
    );
    let loaded = load(tmp.path()).unwrap();
    assert_eq!(loaded.entries.len(), 20);
}

#[test]
fn removing_an_entry_prunes_its_now_empty_shard_file() {
    let tmp = tempfile::tempdir().unwrap();
    let mut lock = Lock::default();
    insert(&mut lock, "only-entry-in-its-shard.bin", "a".repeat(64));
    save(
        &lock,
        tmp.path(),
        crate::lock::LockShardLevels::new(4).unwrap(),
    )
    .unwrap();
    let mut before = Vec::new();
    shard::collect_files(&tmp.path().join("gat.lock"), &mut before).unwrap();
    assert_eq!(before.len(), 1);

    lock.entries.clear();
    save(
        &lock,
        tmp.path(),
        crate::lock::LockShardLevels::new(4).unwrap(),
    )
    .unwrap();
    let mut after = Vec::new();
    shard::collect_files(&tmp.path().join("gat.lock"), &mut after).unwrap();
    assert!(after.is_empty(), "stale shard file left behind: {after:?}");
    assert_eq!(load(tmp.path()).unwrap(), Lock::default());
}

#[test]
fn on_disk_shape_is_none_when_nothing_written_yet() {
    let tmp = tempfile::tempdir().unwrap();
    assert_eq!(on_disk_shape(tmp.path()).unwrap(), None);
}

#[test]
fn on_disk_shape_detects_flat_and_sharded_depth() {
    let tmp = tempfile::tempdir().unwrap();
    let mut lock = Lock::default();
    insert(&mut lock, "a.bin", "a".repeat(64));

    save(
        &lock,
        tmp.path(),
        crate::lock::LockShardLevels::new(0).unwrap(),
    )
    .unwrap();
    assert_eq!(on_disk_shape(tmp.path()).unwrap(), Some(OnDiskShape::Flat));

    save(
        &lock,
        tmp.path(),
        crate::lock::LockShardLevels::new(2).unwrap(),
    )
    .unwrap();
    assert_eq!(
        on_disk_shape(tmp.path()).unwrap(),
        Some(OnDiskShape::Sharded(
            crate::lock::LockShardLevels::new(2).unwrap()
        ))
    );
}

/// A symlink masquerading as `gat.lock` (whether pointing
/// at a regular file or a directory) must fail desired-state
/// observation outright, both through the shape detector and through
/// [`list_shard_files`] itself -- never be silently followed and read
/// as though it were the real managed object.
#[cfg(unix)]
#[test]
fn on_disk_shape_and_list_shard_files_fail_on_a_symlinked_gat_lock() {
    let real_dir = tempfile::tempdir().unwrap();
    let mut lock = Lock::default();
    insert(&mut lock, "a.bin", "a".repeat(64));
    save(
        &lock,
        real_dir.path(),
        crate::lock::LockShardLevels::new(0).unwrap(),
    )
    .unwrap();

    let tmp = tempfile::tempdir().unwrap();
    std::os::unix::fs::symlink(
        real_dir.path().join("gat.lock"),
        tmp.path().join("gat.lock"),
    )
    .unwrap();

    assert!(on_disk_shape(tmp.path()).is_err());
    assert!(list_shard_files(tmp.path()).is_err());
}

/// A symlink leaf inside a sharded `gat.lock/` tree
/// masquerading as a shard file must likewise fail rather than be
/// silently followed.
#[cfg(unix)]
#[test]
fn list_shard_files_fails_on_a_symlinked_shard_leaf() {
    let real_dir = tempfile::tempdir().unwrap();
    let mut lock = Lock::default();
    insert(&mut lock, "a.bin", "a".repeat(64));
    save(
        &lock,
        real_dir.path(),
        crate::lock::LockShardLevels::new(2).unwrap(),
    )
    .unwrap();

    let tmp = tempfile::tempdir().unwrap();
    let gat_lock_dir = tmp.path().join("gat.lock");
    std::fs::create_dir_all(&gat_lock_dir).unwrap();
    let mut shard_files = Vec::new();
    shard::collect_files(&real_dir.path().join("gat.lock"), &mut shard_files).unwrap();
    let real_shard = shard_files
        .first()
        .expect("sharded save produced at least one shard file");
    let rel = real_shard
        .strip_prefix(real_dir.path().join("gat.lock"))
        .unwrap();
    if let Some(parent) = rel.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(gat_lock_dir.join(parent)).unwrap();
    }
    std::os::unix::fs::symlink(real_shard, gat_lock_dir.join(rel)).unwrap();

    assert!(list_shard_files(tmp.path()).is_err());
}

/// A FIFO or socket masquerading as the top-level `gat.lock`
/// file must fail desired-state observation via a plain no-follow
/// stat (`file_type()`), never via an attempted content read that
/// could block indefinitely waiting for a FIFO peer. If either
/// detector below tried to open/read a FIFO with no writer on the
/// other end, this test would hang rather than return an error.
#[cfg(unix)]
#[test]
fn on_disk_shape_and_list_shard_files_fail_on_a_special_file_gat_lock() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("gat.lock");
    let status = std::process::Command::new("mkfifo")
        .arg(&path)
        .status()
        .unwrap();
    assert!(status.success(), "mkfifo failed for {}", path.display());

    assert!(on_disk_shape(tmp.path()).is_err());
    assert!(list_shard_files(tmp.path()).is_err());
}

/// A FIFO or socket masquerading as a shard leaf inside a
/// sharded `gat.lock/` tree must fail the same way -- rejected by a
/// no-follow stat, not by a blocking read attempt.
#[cfg(unix)]
#[test]
fn list_shard_files_fails_on_a_special_file_shard_leaf() {
    let real_dir = tempfile::tempdir().unwrap();
    let mut lock = Lock::default();
    insert(&mut lock, "a.bin", "a".repeat(64));
    save(
        &lock,
        real_dir.path(),
        crate::lock::LockShardLevels::new(2).unwrap(),
    )
    .unwrap();

    let mut shard_files = Vec::new();
    shard::collect_files(&real_dir.path().join("gat.lock"), &mut shard_files).unwrap();
    let real_shard = shard_files
        .first()
        .expect("sharded save produced at least one shard file");
    let rel = real_shard
        .strip_prefix(real_dir.path().join("gat.lock"))
        .unwrap();

    let tmp = tempfile::tempdir().unwrap();
    let gat_lock_dir = tmp.path().join("gat.lock");
    std::fs::create_dir_all(&gat_lock_dir).unwrap();
    if let Some(parent) = rel.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(gat_lock_dir.join(parent)).unwrap();
    }
    let leaf = gat_lock_dir.join(rel);
    let status = std::process::Command::new("mkfifo")
        .arg(&leaf)
        .status()
        .unwrap();
    assert!(status.success(), "mkfifo failed for {}", leaf.display());

    assert!(list_shard_files(tmp.path()).is_err());
}

/// A FIFO or socket masquerading as an intermediate shard
/// directory component (a level that must be a directory to descend
/// further) must likewise fail immediately via stat, without ever
/// attempting to `read_dir` or read through it.
#[cfg(unix)]
#[test]
fn list_shard_files_fails_on_a_special_file_intermediate_shard_directory() {
    let real_dir = tempfile::tempdir().unwrap();
    let mut lock = Lock::default();
    insert(&mut lock, "a.bin", "a".repeat(64));
    save(
        &lock,
        real_dir.path(),
        crate::lock::LockShardLevels::new(2).unwrap(),
    )
    .unwrap();

    let mut shard_files = Vec::new();
    shard::collect_files(&real_dir.path().join("gat.lock"), &mut shard_files).unwrap();
    let real_shard = shard_files
        .first()
        .expect("sharded save produced at least one shard file");
    let rel = real_shard
        .strip_prefix(real_dir.path().join("gat.lock"))
        .unwrap();
    let first_component = rel
        .components()
        .next()
        .expect("sharded shard path has at least one directory component");

    let tmp = tempfile::tempdir().unwrap();
    let gat_lock_dir = tmp.path().join("gat.lock");
    std::fs::create_dir_all(&gat_lock_dir).unwrap();
    let intermediate = gat_lock_dir.join(first_component);
    let status = std::process::Command::new("mkfifo")
        .arg(&intermediate)
        .status()
        .unwrap();
    assert!(
        status.success(),
        "mkfifo failed for {}",
        intermediate.display()
    );

    assert!(list_shard_files(tmp.path()).is_err());
}

#[test]
fn on_disk_shape_detects_depth_via_early_exit_in_a_multi_shard_tree() {
    // Enough entries at shard_levels=3 that they spread across several
    // shard files (not just the one `on_disk_shape` inspects), so this
    // exercises the early-exit path (`shard::first_file`) against a
    // genuinely multi-file, multi-directory-level tree rather than a
    // single leaf.
    let tmp = tempfile::tempdir().unwrap();
    let mut lock = Lock::default();
    for i in 0..40 {
        insert(&mut lock, &format!("file-{i}.bin"), "a".repeat(64));
    }
    save(
        &lock,
        tmp.path(),
        crate::lock::LockShardLevels::new(3).unwrap(),
    )
    .unwrap();

    let mut shard_files = Vec::new();
    shard::collect_files(&tmp.path().join("gat.lock"), &mut shard_files).unwrap();
    assert!(
        shard_files.len() > 1,
        "expected several shard files across the tree, got {shard_files:?}"
    );

    assert_eq!(
        on_disk_shape(tmp.path()).unwrap(),
        Some(OnDiskShape::Sharded(
            crate::lock::LockShardLevels::new(3).unwrap()
        ))
    );
}

#[test]
fn shard_first_file_finds_a_leaf_without_collecting_the_whole_tree() {
    let tmp = tempfile::tempdir().unwrap();
    let mut lock = Lock::default();
    for i in 0..40 {
        insert(&mut lock, &format!("file-{i}.bin"), "a".repeat(64));
    }
    save(
        &lock,
        tmp.path(),
        crate::lock::LockShardLevels::new(3).unwrap(),
    )
    .unwrap();

    let dir = tmp.path().join("gat.lock");
    let found = shard::first_file(&dir)
        .unwrap()
        .expect("a shard file exists");
    assert_eq!(
        found.strip_prefix(&dir).unwrap().components().count(),
        3,
        "found file should be nested 3 levels deep: {found:?}"
    );

    let mut all = Vec::new();
    shard::collect_files(&dir, &mut all).unwrap();
    assert!(all.contains(&found));
}

#[test]
fn shard_first_file_is_none_for_an_empty_directory() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("gat.lock");
    std::fs::create_dir_all(&dir).unwrap();
    assert_eq!(shard::first_file(&dir).unwrap(), None);
}

#[test]
fn save_matching_disk_shape_uses_shard_levels_only_for_the_first_write() {
    let tmp = tempfile::tempdir().unwrap();
    let mut lock = Lock::default();
    insert(&mut lock, "a.bin", "a".repeat(64));
    // Nothing on disk yet: the passed shard_levels is honored.
    save_matching_disk_shape(
        &lock,
        tmp.path(),
        crate::lock::LockShardLevels::new(2).unwrap(),
    )
    .unwrap();
    assert!(tmp.path().join("gat.lock").is_dir());

    // Something's already sharded on disk: a *different* shard_levels
    // argument is ignored, and the existing shape is preserved.
    insert(&mut lock, "b.bin", "b".repeat(64));
    save_matching_disk_shape(
        &lock,
        tmp.path(),
        crate::lock::LockShardLevels::new(0).unwrap(),
    )
    .unwrap();
    assert!(
        tmp.path().join("gat.lock").is_dir(),
        "save_matching_disk_shape must never reshape"
    );
    assert_eq!(load(tmp.path()).unwrap().entries.len(), 2);
}

#[test]
#[cfg(unix)]
fn save_matching_disk_shape_only_rewrites_the_shard_file_whose_entries_changed() {
    use std::collections::HashSet;
    use std::os::unix::fs::MetadataExt;

    let tmp = tempfile::tempdir().unwrap();
    let mut lock = Lock::default();
    for i in 0..30 {
        insert(&mut lock, &format!("file-{i}.bin"), "a".repeat(64));
    }
    save(
        &lock,
        tmp.path(),
        crate::lock::LockShardLevels::new(2).unwrap(),
    )
    .unwrap();

    let mut shard_files = Vec::new();
    shard::collect_files(&tmp.path().join("gat.lock"), &mut shard_files).unwrap();
    assert!(
        shard_files.len() > 1,
        "expected more than one shard file, got {shard_files:?}"
    );
    let inodes_before: std::collections::HashMap<_, _> = shard_files
        .iter()
        .map(|f| (f.clone(), std::fs::metadata(f).unwrap().ino()))
        .collect();

    // Update just one entry and save through the incremental path.
    insert(&mut lock, "file-0.bin", "b".repeat(64));
    save_matching_disk_shape(
        &lock,
        tmp.path(),
        crate::lock::LockShardLevels::new(2).unwrap(),
    )
    .unwrap();

    let mut shard_files_after = Vec::new();
    shard::collect_files(&tmp.path().join("gat.lock"), &mut shard_files_after).unwrap();
    assert_eq!(
        shard_files.iter().collect::<HashSet<_>>(),
        shard_files_after.iter().collect::<HashSet<_>>(),
        "shard file set shouldn't change for a same-shape, in-place edit"
    );

    let changed_shard = shard::rel_path(
        &gp("file-0.bin"),
        LockShardLevels::new(2).expect("valid shard depth"),
    );
    let mut unchanged_count = 0;
    let mut changed_count = 0;
    for file in &shard_files_after {
        let rel = file.strip_prefix(tmp.path().join("gat.lock")).unwrap();
        let ino_after = std::fs::metadata(file).unwrap().ino();
        if rel == changed_shard {
            changed_count += 1;
            assert_ne!(
                inodes_before[file], ino_after,
                "the shard file containing the changed entry should have been rewritten"
            );
        } else {
            unchanged_count += 1;
            assert_eq!(
                inodes_before[file],
                ino_after,
                "shard file {} should not have been rewritten",
                file.display()
            );
        }
    }
    assert_eq!(changed_count, 1);
    assert!(unchanged_count > 0);
    assert_eq!(load(tmp.path()).unwrap().entries.len(), 30);
}

#[test]
#[cfg(unix)]
fn save_sparse_shards_only_rewrites_the_removed_shard_during_an_rm_like_update() {
    use std::os::unix::fs::MetadataExt;

    let tmp = tempfile::tempdir().unwrap();
    let mut lock = Lock::default();
    for i in 0..40 {
        insert(&mut lock, &format!("file-{i}.bin"), "a".repeat(64));
    }
    save(
        &lock,
        tmp.path(),
        crate::lock::LockShardLevels::new(2).unwrap(),
    )
    .unwrap();

    let removed_path = "file-0.bin";
    let removed_shard = LockShardId::for_path(&gp(removed_path), LockShardLevels::new(2).unwrap());
    let before_contents = load(tmp.path()).unwrap();
    let mut touched_rows: BTreeMap<LockShardId, Vec<Entry>> = BTreeMap::new();
    touched_rows.insert(
        removed_shard,
        before_contents
            .entries
            .into_iter()
            .filter(|e| e.path != removed_path)
            .filter(|e| {
                LockShardId::for_path(&e.path, LockShardLevels::new(2).unwrap()) == removed_shard
            })
            .collect(),
    );
    let touched = BTreeSet::from([removed_shard]);

    let mut shard_files = Vec::new();
    shard::collect_files(&tmp.path().join("gat.lock"), &mut shard_files).unwrap();
    let inodes_before: std::collections::HashMap<_, _> = shard_files
        .iter()
        .map(|f| {
            (
                format!(
                    "gat.lock/{}",
                    f.strip_prefix(tmp.path().join("gat.lock"))
                        .unwrap()
                        .to_string_lossy()
                        .replace(std::path::MAIN_SEPARATOR, "/")
                ),
                std::fs::metadata(f).unwrap().ino(),
            )
        })
        .collect();

    let SparseShardPublish { removed, .. } = save_sparse_shards(
        &layout(tmp.path()),
        &touched,
        &touched_rows,
        &BTreeMap::new(),
    )
    .unwrap();
    assert_eq!(removed, vec![removed_shard]);

    let loaded = load(tmp.path()).unwrap();
    assert!(loaded.entries.iter().all(|e| e.path != removed_path));
    let mut shard_files_after = Vec::new();
    shard::collect_files(&tmp.path().join("gat.lock"), &mut shard_files_after).unwrap();
    for file in shard_files_after {
        let rel = format!(
            "gat.lock/{}",
            file.strip_prefix(tmp.path().join("gat.lock"))
                .unwrap()
                .to_string_lossy()
                .replace(std::path::MAIN_SEPARATOR, "/")
        );
        let ino_after = std::fs::metadata(&file).unwrap().ino();
        if rel == removed_shard.to_canonical_string() {
            assert_ne!(inodes_before[&rel], ino_after);
        } else {
            assert_eq!(inodes_before[&rel], ino_after);
        }
    }
}

#[test]
#[cfg(unix)]
fn save_sparse_shards_only_rewrites_the_old_and_new_shards_during_an_mv_like_update() {
    use std::os::unix::fs::MetadataExt;

    let tmp = tempfile::tempdir().unwrap();
    let mut lock = Lock::default();
    for i in 0..40 {
        insert(&mut lock, &format!("file-{i}.bin"), "a".repeat(64));
    }
    save(
        &lock,
        tmp.path(),
        crate::lock::LockShardLevels::new(2).unwrap(),
    )
    .unwrap();

    let src = "file-0.bin";
    let dst = "renamed/file-0.bin";
    let src_shard = LockShardId::for_path(&gp(src), LockShardLevels::new(2).unwrap());
    let dst_shard = LockShardId::for_path(&gp(dst), LockShardLevels::new(2).unwrap());
    assert_ne!(src_shard, dst_shard, "test needs a cross-shard move");

    let before = load(tmp.path()).unwrap();
    let mut rows_by_shard: BTreeMap<LockShardId, Vec<Entry>> = BTreeMap::new();
    for shard_id in [src_shard, dst_shard] {
        rows_by_shard.insert(
            shard_id,
            before
                .entries
                .iter()
                .filter(|e| {
                    LockShardId::for_path(&e.path, LockShardLevels::new(2).unwrap()) == shard_id
                })
                .cloned()
                .collect(),
        );
    }
    rows_by_shard
        .get_mut(&src_shard)
        .unwrap()
        .retain(|e| e.path.as_str() != src);
    rows_by_shard
        .get_mut(&dst_shard)
        .unwrap()
        .push(entry(dst, &"a".repeat(64)));
    let touched = BTreeSet::from([src_shard, dst_shard]);

    let mut shard_files = Vec::new();
    shard::collect_files(&tmp.path().join("gat.lock"), &mut shard_files).unwrap();
    let inodes_before: std::collections::HashMap<_, _> = shard_files
        .iter()
        .map(|f| {
            (
                format!(
                    "gat.lock/{}",
                    f.strip_prefix(tmp.path().join("gat.lock"))
                        .unwrap()
                        .to_string_lossy()
                        .replace(std::path::MAIN_SEPARATOR, "/")
                ),
                std::fs::metadata(f).unwrap().ino(),
            )
        })
        .collect();

    let SparseShardPublish { published, removed } = save_sparse_shards(
        &layout(tmp.path()),
        &touched,
        &rows_by_shard,
        &BTreeMap::new(),
    )
    .unwrap();
    let src_still_has_rows = rows_by_shard
        .get(&src_shard)
        .is_some_and(|rows| !rows.is_empty());
    assert_eq!(published.len(), if src_still_has_rows { 2 } else { 1 });
    assert_eq!(
        removed,
        if src_still_has_rows {
            Vec::new()
        } else {
            vec![src_shard]
        }
    );

    let loaded = load(tmp.path()).unwrap();
    assert!(loaded.entries.iter().all(|e| e.path != src));
    assert!(loaded.entries.iter().any(|e| e.path == dst));
    let mut shard_files_after = Vec::new();
    shard::collect_files(&tmp.path().join("gat.lock"), &mut shard_files_after).unwrap();
    for file in shard_files_after {
        let rel = format!(
            "gat.lock/{}",
            file.strip_prefix(tmp.path().join("gat.lock"))
                .unwrap()
                .to_string_lossy()
                .replace(std::path::MAIN_SEPARATOR, "/")
        );
        let ino_after = std::fs::metadata(&file).unwrap().ino();
        if rel == src_shard.to_canonical_string() && src_still_has_rows {
            assert_ne!(inodes_before[&rel], ino_after);
        } else if rel == dst_shard.to_canonical_string() {
            assert!(
                inodes_before.get(&rel).is_none_or(|ino| *ino != ino_after),
                "destination shard should be new or rewritten"
            );
        } else {
            assert_eq!(inodes_before[&rel], ino_after);
        }
    }
    if !src_still_has_rows {
        assert!(!tmp.path().join(src_shard.to_canonical_string()).exists());
    }
}

#[test]
fn save_sparse_shards_returns_the_exact_rendered_bytes_it_published() {
    let tmp = tempfile::tempdir().unwrap();
    let mut lock = Lock::default();
    for i in 0..24 {
        insert(&mut lock, &format!("file-{i}.bin"), "a".repeat(64));
    }
    save(
        &lock,
        tmp.path(),
        crate::lock::LockShardLevels::new(2).unwrap(),
    )
    .unwrap();

    let before = load(tmp.path()).unwrap();
    let shard_id = LockShardId::for_path(&gp("file-0.bin"), LockShardLevels::new(2).unwrap());
    let mut rows_by_shard = BTreeMap::new();
    let mut shard_entries: Vec<Entry> = before
        .entries
        .iter()
        .filter(|e| LockShardId::for_path(&e.path, LockShardLevels::new(2).unwrap()) == shard_id)
        .cloned()
        .collect();
    shard_entries.push(entry(
        "added.bin",
        "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
    ));
    rows_by_shard.insert(shard_id, shard_entries.clone());

    let SparseShardPublish { published, removed } = save_sparse_shards(
        &layout(tmp.path()),
        &BTreeSet::from([shard_id]),
        &rows_by_shard,
        &BTreeMap::new(),
    )
    .unwrap();
    assert!(removed.is_empty());
    assert_eq!(published.len(), 1);
    let published = &published[0];
    let on_disk = std::fs::read_to_string(tmp.path().join(shard_id.to_canonical_string())).unwrap();
    assert_eq!(on_disk, render_entries(&shard_entries));
    assert_eq!(
        published.identity,
        crate::lock::hash_shard_bytes(on_disk.as_bytes())
    );
}

#[test]
#[cfg(unix)]
fn save_sparse_shards_skips_an_unchanged_rewrite_but_still_reports_identity_and_stat() {
    use std::os::unix::fs::MetadataExt;

    let tmp = tempfile::tempdir().unwrap();
    let mut lock = Lock::default();
    for i in 0..20 {
        insert(&mut lock, &format!("file-{i}.bin"), "a".repeat(64));
    }
    save(
        &lock,
        tmp.path(),
        crate::lock::LockShardLevels::new(2).unwrap(),
    )
    .unwrap();

    let shard_id = LockShardId::for_path(&gp("file-0.bin"), LockShardLevels::new(2).unwrap());
    let rows_by_shard = BTreeMap::from([(
        shard_id,
        load(tmp.path())
            .unwrap()
            .entries
            .into_iter()
            .filter(|e| {
                LockShardId::for_path(&e.path, LockShardLevels::new(2).unwrap()) == shard_id
            })
            .collect(),
    )]);
    let touched = BTreeSet::from([shard_id]);

    let file_path = tmp.path().join(shard_id.to_canonical_string());
    let inode_before = std::fs::metadata(&file_path).unwrap().ino();
    let SparseShardPublish { published, removed } = save_sparse_shards(
        &layout(tmp.path()),
        &touched,
        &rows_by_shard,
        &BTreeMap::new(),
    )
    .unwrap();

    assert!(removed.is_empty());
    assert_eq!(published.len(), 1);
    assert_eq!(std::fs::metadata(&file_path).unwrap().ino(), inode_before);
    assert_eq!(
        published[0].identity,
        crate::lock::hash_shard_bytes(std::fs::read(&file_path).unwrap().as_slice())
    );
}

#[test]
fn save_sparse_shards_removes_sibling_shards_and_prunes_their_shared_directory_once() {
    let tmp = tempfile::tempdir().unwrap();
    let levels = LockShardLevels::new(2).unwrap();
    let first = "file-0.bin".to_owned();
    let first_dir = shard::rel_path(&gp(&first), levels)
        .parent()
        .unwrap()
        .to_path_buf();
    let second = (1..4096)
        .map(|i| format!("file-{i}.bin"))
        .find(|path| {
            let rel = shard::rel_path(&gp(path), levels);
            rel.parent().unwrap() == first_dir && rel != shard::rel_path(&gp(&first), levels)
        })
        .unwrap();
    let mut lock = Lock::default();
    insert(&mut lock, &first, "a".repeat(64));
    insert(&mut lock, &second, "b".repeat(64));
    save(&lock, tmp.path(), levels).unwrap();
    let ids = BTreeSet::from([
        LockShardId::for_path(&gp(&first), levels),
        LockShardId::for_path(&gp(&second), levels),
    ]);

    let SparseShardPublish { published, removed } = save_sparse_shards(
        &layout(tmp.path()),
        &ids,
        &BTreeMap::new(),
        &BTreeMap::new(),
    )
    .unwrap();

    assert!(published.is_empty());
    assert_eq!(removed.len(), 2);
    assert!(!tmp.path().join("gat.lock").join(first_dir).exists());
    assert!(tmp.path().join("gat.lock").is_dir());
}

#[test]
fn save_sparse_shards_prunes_empty_parent_directories_when_a_shard_becomes_empty() {
    let tmp = tempfile::tempdir().unwrap();
    let mut lock = Lock::default();
    insert(&mut lock, "only-entry-in-its-shard.bin", "a".repeat(64));
    save(
        &lock,
        tmp.path(),
        crate::lock::LockShardLevels::new(4).unwrap(),
    )
    .unwrap();

    let shard_id = LockShardId::for_path(
        &gp("only-entry-in-its-shard.bin"),
        LockShardLevels::new(4).unwrap(),
    );
    let canonical = shard_id.to_canonical_string();
    let rel = Path::new(&canonical).strip_prefix("gat.lock").unwrap();
    let parent = tmp
        .path()
        .join("gat.lock")
        .join(rel)
        .parent()
        .unwrap()
        .to_path_buf();

    let SparseShardPublish { published, removed } = save_sparse_shards(
        &layout(tmp.path()),
        &BTreeSet::from([shard_id]),
        &BTreeMap::new(),
        &BTreeMap::new(),
    )
    .unwrap();

    assert!(published.is_empty());
    assert_eq!(removed, vec![shard_id]);
    assert!(
        !parent.exists(),
        "empty shard parent directories should be pruned"
    );
}

#[test]
fn save_sparse_shards_matches_single_threaded_follow_up_publication() {
    let tmp = tempfile::tempdir().unwrap();
    let mut lock = Lock::default();
    for i in 0..48 {
        insert(&mut lock, &format!("file-{i}.bin"), "a".repeat(64));
    }
    save(
        &lock,
        tmp.path(),
        crate::lock::LockShardLevels::new(2).unwrap(),
    )
    .unwrap();

    let src = "file-0.bin";
    let dst = "renamed/file-0.bin";
    let src_shard = LockShardId::for_path(&gp(src), LockShardLevels::new(2).unwrap());
    let dst_shard = LockShardId::for_path(&gp(dst), LockShardLevels::new(2).unwrap());
    let before = load(tmp.path()).unwrap();
    let mut rows_by_shard: BTreeMap<LockShardId, Vec<Entry>> = BTreeMap::new();
    for shard_id in [src_shard, dst_shard] {
        rows_by_shard.insert(
            shard_id,
            before
                .entries
                .iter()
                .filter(|e| {
                    LockShardId::for_path(&e.path, LockShardLevels::new(2).unwrap()) == shard_id
                })
                .cloned()
                .collect(),
        );
    }
    rows_by_shard
        .get_mut(&src_shard)
        .unwrap()
        .retain(|e| e.path.as_str() != src);
    rows_by_shard
        .get_mut(&dst_shard)
        .unwrap()
        .push(entry(dst, &"b".repeat(64)));
    let removed_only = LockShardId::for_path(&gp("file-1.bin"), LockShardLevels::new(2).unwrap());
    rows_by_shard.insert(
        removed_only,
        before
            .entries
            .iter()
            .filter(|e| {
                LockShardId::for_path(&e.path, LockShardLevels::new(2).unwrap()) == removed_only
                    && e.path != "file-1.bin"
            })
            .cloned()
            .collect(),
    );
    let touched = BTreeSet::from([src_shard, dst_shard, removed_only]);

    let SparseShardPublish {
        published: default_published,
        removed: default_removed,
    } = save_sparse_shards(
        &layout(tmp.path()),
        &touched,
        &rows_by_shard,
        &BTreeMap::new(),
    )
    .unwrap();
    let default_summary: Vec<_> = default_published
        .iter()
        .map(|shard| {
            (
                shard.shard_id,
                shard.identity,
                shard.proof.size,
                render_entries(&rows_by_shard[&shard.shard_id]),
            )
        })
        .collect();
    let SparseShardPublish {
        published: single_published,
        removed: single_removed,
    } = save_sparse_shards_with_threads(tmp.path(), &touched, &rows_by_shard, 1).unwrap();
    let single_summary: Vec<_> = single_published
        .iter()
        .map(|shard| {
            (
                shard.shard_id,
                shard.identity,
                shard.proof.size,
                render_entries(&rows_by_shard[&shard.shard_id]),
            )
        })
        .collect();

    assert_eq!(default_removed, single_removed);
    assert_eq!(default_summary, single_summary);
    for shard in default_published {
        assert_eq!(
            std::fs::read_to_string(tmp.path().join(shard.shard_id.to_canonical_string())).unwrap(),
            render_entries(&rows_by_shard[&shard.shard_id])
        );
    }
}

/// `save_sharded` always assigns each path to exactly one shard (by
/// hash), so this can only happen with hand-edited/corrupted shard
/// files -- but `load_sharded` must still fail closed instead of
/// silently keeping whichever shard's row for the duplicated path it
/// happened to concatenate first (or last).
#[test]
fn load_sharded_rejects_a_path_tracked_by_two_different_shards() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("gat.lock");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("00.tsv"),
        format!(
            "{0}\n{1}\tshared.bin\n",
            super::super::VERSION,
            "a".repeat(64)
        ),
    )
    .unwrap();
    std::fs::write(
        dir.join("01.tsv"),
        format!(
            "{0}\n{1}\tshared.bin\n",
            super::super::VERSION,
            "b".repeat(64)
        ),
    )
    .unwrap();

    let err = load(tmp.path()).unwrap_err();
    let msg = format!("{err:#}");
    assert!(
        msg.contains("shared.bin") && msg.contains("more than one shard"),
        "expected a duplicate-path error, got: {msg}"
    );
}

/// `save_sharded` always writes a path's row into the shard
/// `LockShardId::for_path` predicts for it -- but `load_sharded` must
/// still fail closed on a hand-edited/corrupted tree where a row
/// physically lives in the wrong shard file, rather than silently
/// trusting shard placement it never re-derives.
#[test]
fn load_sharded_rejects_a_row_stored_in_the_wrong_shard() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("gat.lock");
    std::fs::create_dir_all(&dir).unwrap();
    // "misplaced.bin" does not hash to shard "00.tsv" -- whichever
    // shard it actually hashes to, "00.tsv" is not it (checked below).
    let path = "misplaced.bin";
    let actual_shard = LockShardId::for_path(&gp(path), LockShardLevels::new(1).unwrap());
    assert_ne!(actual_shard, "gat.lock/00.tsv");
    std::fs::write(
        dir.join("00.tsv"),
        format!("{0}\n{1}\t{path}\n", super::super::VERSION, "a".repeat(64)),
    )
    .unwrap();

    let err = load(tmp.path()).unwrap_err();
    let msg = format!("{err:#}");
    assert!(
        msg.contains(path) && msg.contains("belongs in"),
        "expected a shard-placement error, got: {msg}"
    );
}

#[test]
fn separated_path_lengths_skip_the_merge_only_for_distinct_shards() {
    use crate::lock::test_support::merge_head_comparisons;

    let tmp = tempfile::tempdir().unwrap();
    let lock = Lock {
        entries: vec![
            entry("a/file", &"ab".repeat(32)),
            entry("bb/é\tlonger", &"cd".repeat(32)),
        ],
    };
    save(&lock, tmp.path(), LockShardLevels::new(1).unwrap()).unwrap();
    let files = list_shard_files(tmp.path()).unwrap();
    assert_eq!(files.len(), 2);

    let before = merge_head_comparisons();
    let mut ids = Vec::new();
    visit_oids(tmp.path(), |oid| ids.push(oid)).unwrap();
    ids.sort_unstable();
    assert_eq!(ids, [lock.entries[0].oid, lock.entries[1].oid]);
    assert_eq!(merge_head_comparisons(), before);

    // Repeated discovery of a file would also repeat its correctly placed rows.
    let repeated = [files[0].clone(), files[0].clone()];
    assert!(matches!(
        read_files(&repeated),
        Err(LockError::Domain(
            LockDomainError::PathInMultipleShards { .. }
        ))
    ));
}

#[test]
fn publish_flat_shard_writes_a_single_file_never_a_directory() {
    let tmp = tempfile::tempdir().unwrap();
    let entries = vec![entry(
        "a.bin",
        "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
    )];

    let published = publish_flat_shard(&layout(tmp.path()), &entries, None)
        .unwrap()
        .unwrap();

    assert_eq!(published.shard_id, "gat.lock");
    assert!(tmp.path().join("gat.lock").is_file());
    assert_eq!(
        load(tmp.path()).unwrap().entries,
        vec![entry(
            "a.bin",
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
        )]
    );
}

#[test]
fn publish_flat_shard_with_no_entries_removes_the_file_and_returns_none() {
    let tmp = tempfile::tempdir().unwrap();
    let mut lock = Lock::default();
    insert(&mut lock, "a.bin", "a".repeat(64));
    save(
        &lock,
        tmp.path(),
        crate::lock::LockShardLevels::new(0).unwrap(),
    )
    .unwrap();
    assert!(tmp.path().join("gat.lock").is_file());

    let published = publish_flat_shard(&layout(tmp.path()), &[], None).unwrap();

    assert!(published.is_none());
    assert!(!tmp.path().join("gat.lock").exists());
}

#[test]
#[cfg(unix)]
fn publish_flat_shard_skips_an_unchanged_rewrite() {
    use std::os::unix::fs::MetadataExt;

    let tmp = tempfile::tempdir().unwrap();
    let mut lock = Lock::default();
    insert(&mut lock, "a.bin", "a".repeat(64));
    save(
        &lock,
        tmp.path(),
        crate::lock::LockShardLevels::new(0).unwrap(),
    )
    .unwrap();
    let path = tmp.path().join("gat.lock");
    let inode_before = std::fs::metadata(&path).unwrap().ino();

    let _published = publish_flat_shard(&layout(tmp.path()), &lock.entries, None)
        .unwrap()
        .unwrap();

    assert_eq!(std::fs::metadata(&path).unwrap().ino(), inode_before);
}

/// `publish_rendered_shard`'s tier 1 (matching prior identity
/// *and* proof) is a pure stat -- zero content reads, zero writes.
#[test]
#[cfg(unix)]
fn publish_rendered_shard_tier1_matching_prior_identity_reuses_the_proof_with_no_io() {
    use std::os::unix::fs::MetadataExt;

    let tmp = tempfile::tempdir().unwrap();
    let mut lock = Lock::default();
    insert(&mut lock, "a.bin", "a".repeat(64));
    save(
        &lock,
        tmp.path(),
        crate::lock::LockShardLevels::new(0).unwrap(),
    )
    .unwrap();
    let path = tmp.path().join("gat.lock");
    let inode_before = std::fs::metadata(&path).unwrap().ino();
    let rendered = render_entries(&lock.entries);
    let identity = crate::lock::hash_shard_bytes(rendered.as_bytes());
    let proof = crate::file_state::observe_regular_file_no_follow(&path).unwrap();

    let read_count = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counter = read_count.clone();
    let watched = path.clone();
    let _guard = RaceHookGuard::acquire();
    race_test_hooks::set(move |p: &Path| {
        if p == watched {
            counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
    });

    let published = publish_flat_shard(&layout(tmp.path()), &lock.entries, Some((identity, proof)))
        .unwrap()
        .unwrap();

    assert_eq!(read_count.load(std::sync::atomic::Ordering::SeqCst), 0);
    assert_eq!(std::fs::metadata(&path).unwrap().ino(), inode_before);
    assert_eq!(published.proof, proof);
}

/// A matching prior proof whose identity is already known
/// to differ from the target content publishes directly (the proof
/// already establishes exactly what the current bytes are, so
/// re-reading them first would gain nothing) -- one stat, zero
/// content reads, one write.
#[test]
fn publish_rendered_shard_tier1_stale_identity_with_matching_proof_writes_without_reading() {
    let tmp = tempfile::tempdir().unwrap();
    let mut lock = Lock::default();
    insert(&mut lock, "a.bin", "a".repeat(64));
    save(
        &lock,
        tmp.path(),
        crate::lock::LockShardLevels::new(0).unwrap(),
    )
    .unwrap();
    let path = tmp.path().join("gat.lock");
    let stale_proof = crate::file_state::observe_regular_file_no_follow(&path).unwrap();
    let stale_identity = crate::lock::hash_shard_bytes(render_entries(&lock.entries).as_bytes());

    insert(&mut lock, "b.bin", "b".repeat(64));

    let read_count = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counter = read_count.clone();
    let watched = path;
    let _guard = RaceHookGuard::acquire();
    race_test_hooks::set(move |p: &Path| {
        if p == watched {
            counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
    });

    let published = publish_flat_shard(
        &layout(tmp.path()),
        &lock.entries,
        Some((stale_identity, stale_proof)),
    )
    .unwrap()
    .unwrap();

    assert_eq!(read_count.load(std::sync::atomic::Ordering::SeqCst), 0);
    assert_eq!(
        load(tmp.path()).unwrap().entries,
        lock.entries,
        "the new content must actually have been published"
    );
    assert_ne!(published.proof, stale_proof);
}

/// A proof miss where the existing file's
/// bytes already coherently match what would be published performs
/// exactly one content read and zero writes, returning a proof paired
/// with the exact bytes just compared.
#[test]
#[cfg(unix)]
fn publish_rendered_shard_proof_miss_with_unchanged_content_reads_once_and_skips_the_write() {
    use std::os::unix::fs::MetadataExt;

    let tmp = tempfile::tempdir().unwrap();
    let mut lock = Lock::default();
    insert(&mut lock, "a.bin", "a".repeat(64));
    save(
        &lock,
        tmp.path(),
        crate::lock::LockShardLevels::new(0).unwrap(),
    )
    .unwrap();
    let path = tmp.path().join("gat.lock");
    let inode_before = std::fs::metadata(&path).unwrap().ino();

    let read_count = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counter = read_count.clone();
    let watched = path.clone();
    let _guard = RaceHookGuard::acquire();
    race_test_hooks::set(move |p: &Path| {
        if p == watched {
            counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
    });

    // No prior at all: a proof miss.
    let published = publish_flat_shard(&layout(tmp.path()), &lock.entries, None)
        .unwrap()
        .unwrap();

    assert_eq!(read_count.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert_eq!(std::fs::metadata(&path).unwrap().ino(), inode_before);
    assert_eq!(
        published.proof,
        crate::file_state::observe_regular_file_no_follow(&path).unwrap()
    );
}

/// A size mismatch against the existing file is a definitive
/// zero-content-read inequality shortcut -- falls straight through to
/// an atomic write without ever opening the file.
#[test]
fn publish_rendered_shard_size_mismatch_skips_the_read_and_writes() {
    let tmp = tempfile::tempdir().unwrap();
    let mut lock = Lock::default();
    insert(&mut lock, "a.bin", "a".repeat(64));
    save(
        &lock,
        tmp.path(),
        crate::lock::LockShardLevels::new(0).unwrap(),
    )
    .unwrap();
    let path = tmp.path().join("gat.lock");

    insert(&mut lock, "b.bin", "b".repeat(64));

    let read_count = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counter = read_count.clone();
    let watched = path;
    let _guard = RaceHookGuard::acquire();
    race_test_hooks::set(move |p: &Path| {
        if p == watched {
            counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
    });

    publish_flat_shard(&layout(tmp.path()), &lock.entries, None)
        .unwrap()
        .unwrap();

    assert_eq!(read_count.load(std::sync::atomic::Ordering::SeqCst), 0);
    assert_eq!(load(tmp.path()).unwrap().entries, lock.entries);
}

/// A missing destination path performs zero old-content
/// reads (there is nothing to read) and one write.
#[test]
fn publish_rendered_shard_missing_path_reads_nothing_and_writes() {
    let tmp = tempfile::tempdir().unwrap();
    let mut lock = Lock::default();
    insert(&mut lock, "a.bin", "a".repeat(64));
    let path = tmp.path().join("gat.lock");

    let read_count = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counter = read_count.clone();
    let watched = path;
    let _guard = RaceHookGuard::acquire();
    race_test_hooks::set(move |p: &Path| {
        if p == watched {
            counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
    });

    publish_flat_shard(&layout(tmp.path()), &lock.entries, None)
        .unwrap()
        .unwrap();

    assert_eq!(read_count.load(std::sync::atomic::Ordering::SeqCst), 0);
    assert!(tmp.path().join("gat.lock").is_file());
}

#[test]
fn complete_reshape_with_evidence_observes_the_published_flat_destination() {
    let temp = tempfile::tempdir().unwrap();
    let layout = layout(temp.path());
    let mut old = Lock::default();
    insert(&mut old, "old.bin", "a".repeat(64));
    save(&old, temp.path(), LockShardLevels::new(1).unwrap()).unwrap();
    let mut replacement = Lock::default();
    insert(&mut replacement, "new.bin", "b".repeat(64));

    let renders = super::super::test_support::render_entries_calls();
    let evidence = publish_complete_with_evidence(
        &layout,
        replacement.ordered_entries(),
        LockShardLevels::FLAT,
    )
    .unwrap();

    assert_eq!(
        super::super::test_support::render_entries_calls() - renders,
        1
    );
    let [shard] = <[_; 1]>::try_from(evidence.into_shards()).ok().unwrap();
    let bytes = std::fs::read(temp.path().join("gat.lock")).unwrap();
    assert_eq!(shard.shard_id(), LockShardId::flat());
    assert_eq!(shard.identity(), super::super::hash_shard_bytes(&bytes));
    let rows: Vec<_> = shard.entries.rows().collect();
    let entry = &replacement.entries[0];
    assert_eq!(rows, [(entry.path.as_borrowed(), entry.oid)]);
}

/// The unproven writers used by the merge driver and reshape staging must
/// never compute a [`super::super::ShardContentIdentity`] BLAKE3 hash or
/// mint a [`crate::file_state::StatProof`] merely to discard it -- both the
/// flat and sharded shapes.
#[test]
fn unproven_saves_never_compute_identity_or_proof_values() {
    use crate::lock::identity_test_support;

    // Flat shape: `save_file_atomic` runs on the calling thread, so a
    // plain before/after snapshot on this thread is enough.
    let tmp = tempfile::tempdir().unwrap();
    let mut lock = Lock::default();
    for i in 0..8 {
        insert(&mut lock, &format!("file-{i}.bin"), "a".repeat(64));
    }
    let hash_before = identity_test_support::hash_shard_bytes_call_count();
    let proof_before = crate::file_state::test_support::stat_proof_from_metadata_call_count();
    save_file_atomic(&lock.ordered_entries(), &tmp.path().join("gat.lock")).unwrap();
    assert_eq!(
        identity_test_support::hash_shard_bytes_call_count(),
        hash_before,
        "flat save must not compute a ShardContentIdentity it discards"
    );
    assert_eq!(
        crate::file_state::test_support::stat_proof_from_metadata_call_count(),
        proof_before,
        "flat save must not mint a StatProof it discards"
    );

    // Sharded shape: `save_sharded`'s bucket writes run in parallel via
    // Rayon, so run the whole save on a single-threaded pool and take
    // the snapshot from inside `install` (the same thread the writes
    // actually run on).
    let sharded_tmp = tempfile::tempdir().unwrap();
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(1)
        .build()
        .unwrap();
    let (hash_delta, proof_delta) = pool.install(|| {
        let hash_before = identity_test_support::hash_shard_bytes_call_count();
        let proof_before = crate::file_state::test_support::stat_proof_from_metadata_call_count();
        save_sharded(
            &lock.ordered_entries(),
            &sharded_tmp.path().join("gat.lock"),
            crate::lock::LockShardLevels::new(4).unwrap(),
        )
        .unwrap();
        (
            identity_test_support::hash_shard_bytes_call_count() - hash_before,
            crate::file_state::test_support::stat_proof_from_metadata_call_count() - proof_before,
        )
    });
    assert_eq!(
        hash_delta, 0,
        "sharded save must not compute a ShardContentIdentity it discards"
    );
    assert_eq!(
        proof_delta, 0,
        "sharded save must not mint a StatProof it discards"
    );
}

/// [`observe_full_lock_with_evidence`] reads every live shard file exactly
/// once (never again while validating cross-shard invariants) and never
/// writes anything back to disk to mint the proofs it returns.
#[test]
fn observe_full_lock_with_evidence_reads_every_shard_exactly_once_and_writes_nothing() {
    let tmp = tempfile::tempdir().unwrap();
    let mut lock = Lock::default();
    for i in 0..24 {
        insert(&mut lock, &format!("file-{i:04}.bin"), "a".repeat(64));
    }
    save(
        &lock,
        tmp.path(),
        crate::lock::LockShardLevels::new(4).unwrap(),
    )
    .unwrap();

    let shard_paths: Vec<std::path::PathBuf> = list_shard_files(tmp.path())
        .unwrap()
        .into_iter()
        .map(|f| f.full_path)
        .collect();
    let mtimes_before: Vec<_> = shard_paths
        .iter()
        .map(|p| std::fs::metadata(p).unwrap().modified().unwrap())
        .collect();

    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(1)
        .build()
        .unwrap();
    let (read_delta, evidence) = pool.install(|| {
        let before = crate::lock::test_support::full_lock_evidence_shard_reads();
        let evidence = observe_full_lock_with_evidence(tmp.path()).unwrap();
        let after = crate::lock::test_support::full_lock_evidence_shard_reads();
        (after - before, evidence)
    });

    assert_eq!(
        read_delta,
        evidence.shards.len(),
        "must read each live shard file exactly once, no re-reads"
    );

    for (path, mtime_before) in shard_paths.iter().zip(mtimes_before) {
        let mtime_after = std::fs::metadata(path).unwrap().modified().unwrap();
        assert_eq!(
            mtime_before, mtime_after,
            "recovery evidence construction must never rewrite a shard file"
        );
    }
}

/// Publication on the write side and
/// [`super::resolve_shard_identity`] (read side) must interpret the
/// exact same `(identity, proof)` prior identically under the shared
/// [`crate::file_state::StatProof`] trust contract -- both a stat-only
/// hit with zero content reads for an unchanged shard.
#[test]
fn publication_and_resolve_shard_identity_agree_on_the_same_stat_only_hit() {
    let tmp = tempfile::tempdir().unwrap();
    let mut lock = Lock::default();
    insert(&mut lock, "a.bin", "a".repeat(64));
    save(
        &lock,
        tmp.path(),
        crate::lock::LockShardLevels::new(0).unwrap(),
    )
    .unwrap();
    let path = tmp.path().join("gat.lock");
    let rendered = render_entries(&lock.entries);
    let identity = crate::lock::hash_shard_bytes(rendered.as_bytes());
    let proof = crate::file_state::observe_regular_file_no_follow(&path).unwrap();

    // Read side: resolve_shard_identity must report a stat-only hit
    // reusing the prior identity, with no content read.
    let resolution =
        crate::lock::resolve_shard_identity(&path, Some((identity, Some(proof))), || {
            panic!("resolve_shard_identity must not read the shard on a stat-only hit")
        })
        .unwrap();
    match resolution {
        crate::lock::ShardIdentityResolution::StatOnly {
            identity: resolved_identity,
        } => assert_eq!(resolved_identity, identity),
        crate::lock::ShardIdentityResolution::Coherent { .. } => {
            panic!("expected a stat-only hit, not a coherent read")
        }
    }

    // Write side: publish_rendered_shard (via publish_flat_shard) must
    // agree -- the same prior is a tier-1 hit reusing the exact same
    // proof, with no content read and no rewrite.
    let published = publish_flat_shard(&layout(tmp.path()), &lock.entries, Some((identity, proof)))
        .unwrap()
        .unwrap();
    assert_eq!(published.identity, identity);
    assert_eq!(published.proof, proof);
}

/// The accepted metadata-preserving-rewrite limitation applies
/// identically on both sides of the shared
/// [`crate::file_state::StatProof`] trust contract. When a shard's
/// bytes are rewritten in a way that happens to preserve the exact
/// persisted `(size, mtime_secs, mtime_nanos)`, both
/// [`super::resolve_shard_identity`] (read side) and
/// [`publish_rendered_shard`] (write side, via
/// [`ShardPublishPolicy::SkipIfUnchanged`]'s tier 1) trust the stale
/// prior identity without reading the actual (changed) bytes -- this
/// test documents that consistency, not a stronger guarantee either
/// side secretly has over the other.
#[test]
fn metadata_preserving_rewrite_is_trusted_identically_by_both_publication_and_resolution() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("shard");
    std::fs::write(&path, b"aaaa").unwrap();
    let identity = crate::lock::hash_shard_bytes(b"aaaa");
    let proof = crate::file_state::observe_regular_file_no_follow(&path).unwrap();
    let mtime = std::fs::metadata(&path).unwrap().modified().unwrap();

    // Rewrite with different, same-length content, then force the
    // exact same persisted mtime back onto it -- a metadata-preserving
    // rewrite indistinguishable from "unchanged" by `StatProof`
    // equality alone.
    std::fs::write(&path, b"bbbb").unwrap();
    let times = std::fs::FileTimes::new().set_modified(mtime);
    std::fs::OpenOptions::new()
        .write(true)
        .open(&path)
        .unwrap()
        .set_times(times)
        .unwrap();
    assert_eq!(
        crate::file_state::observe_regular_file_no_follow(&path),
        Some(proof),
        "the rewrite must be metadata-preserving for this test to be meaningful"
    );

    // Read side: trusts the stale `identity` (for "aaaa"), never
    // reading the actual current "bbbb" bytes.
    let resolution =
        crate::lock::resolve_shard_identity(&path, Some((identity, Some(proof))), || {
            panic!("a stat-only hit must never read the shard's actual bytes")
        })
        .unwrap();
    assert!(matches!(
        resolution,
        crate::lock::ShardIdentityResolution::StatOnly {
            identity: resolved_identity,
        } if resolved_identity == identity
    ));

    // Write side: publishing the exact same content ("aaaa") under
    // the same stale prior is tier 1's first branch (`prior.identity
    // == target identity`) -- it also trusts the stale proof and
    // returns immediately, never verifying that the file's actual
    // bytes ("bbbb") still match.
    let evidence = publish_rendered_shard(
        &path,
        LockShardId::flat(),
        "aaaa",
        identity,
        ShardPublishPolicy::SkipIfUnchanged {
            prior: Some((identity, proof)),
        },
    )
    .unwrap();
    assert_eq!(evidence.proof, proof);
    assert_eq!(
        std::fs::read(&path).unwrap(),
        b"bbbb",
        "tier 1 must not have rewritten the file -- it trusted the stale proof \
         exactly as the read side did, leaving the actual (different) bytes in place"
    );
}

/// An ordinary stale prior (the file legitimately changed on
/// disk since the prior proof was recorded -- a real mtime/size
/// change, not a metadata-preserving rewrite) must never be trusted.
/// Publication falls back to the filesystem (tier 2/3) and produces
/// the correct target content, exactly as if no prior had been
/// supplied at all.
#[test]
fn publish_rendered_shard_falls_back_to_the_filesystem_when_the_prior_proof_is_genuinely_stale() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("shard");
    std::fs::write(&path, b"aaaa").unwrap();
    let stale_identity = crate::lock::hash_shard_bytes(b"aaaa");
    let stale_proof = crate::file_state::observe_regular_file_no_follow(&path).unwrap();

    // A genuine, later, independent write -- size differs, so the
    // stale proof can never match regardless of mtime resolution.
    std::fs::write(&path, b"a different length of content entirely").unwrap();

    let evidence = publish_rendered_shard(
        &path,
        LockShardId::flat(),
        "brand new target content",
        crate::lock::hash_shard_bytes(b"brand new target content"),
        ShardPublishPolicy::SkipIfUnchanged {
            prior: Some((stale_identity, stale_proof)),
        },
    )
    .unwrap();

    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        "brand new target content"
    );
    assert_eq!(
        evidence.identity,
        crate::lock::hash_shard_bytes(b"brand new target content")
    );
    assert_ne!(
        evidence.proof, stale_proof,
        "a genuinely stale prior must never be reused as the published proof"
    );
    assert_eq!(
        evidence.proof,
        crate::file_state::observe_regular_file_no_follow(&path).unwrap()
    );
}

#[test]
fn publish_flat_shard_replaces_a_stale_sharded_directory() {
    let tmp = tempfile::tempdir().unwrap();
    let mut lock = Lock::default();
    insert(&mut lock, "a.bin", "a".repeat(64));
    save(
        &lock,
        tmp.path(),
        crate::lock::LockShardLevels::new(2).unwrap(),
    )
    .unwrap();
    assert!(tmp.path().join("gat.lock").is_dir());

    publish_flat_shard(&layout(tmp.path()), &lock.entries, None).unwrap();

    assert!(tmp.path().join("gat.lock").is_file());
    assert_eq!(load(tmp.path()).unwrap().entries, lock.entries);
}

#[cfg(unix)]
#[test]
fn sharded_save_never_follows_a_symlinked_directory_while_pruning_stale_shards() {
    let tmp = tempfile::tempdir().unwrap();
    let external = tempfile::tempdir().unwrap();
    let victim = external.path().join("00.tsv");
    std::fs::write(&victim, b"outside the repository").unwrap();
    let levels = LockShardLevels::new(1).unwrap();
    let mut lock = Lock::default();
    insert(&mut lock, "a.bin", "a".repeat(64));
    save(&lock, tmp.path(), levels).unwrap();
    std::os::unix::fs::symlink(external.path(), tmp.path().join("gat.lock/zz")).unwrap();

    for result in [
        save_for_shape_with_publication(
            lock.ordered_entries(),
            tmp.path(),
            OnDiskShape::Sharded(levels),
        )
        .map(drop),
        save(&lock, tmp.path(), levels),
    ] {
        assert!(matches!(
            result,
            Err(LockError::UnsupportedOnDiskKind {
                kind: OnDiskKind::Symlink,
                ..
            })
        ));
        assert_eq!(std::fs::read(&victim).unwrap(), b"outside the repository");
    }
}

/// A depth-2 tree holding `kept.bin`, plus a path `victim` whose fan-out
/// directory differs from `kept.bin`'s and is replaced by a symlink to
/// `external`. Returns the victim path, its shard file name inside the
/// symlinked directory, and `kept.bin`'s shard file.
#[cfg(unix)]
fn depth_two_tree_with_symlinked_fan_out(
    root: &Path,
    external: &Path,
) -> (String, PathBuf, PathBuf) {
    let levels = LockShardLevels::new(2).unwrap();
    let kept_rel = shard::rel_path(&gp("kept.bin"), levels);
    let kept_dir = kept_rel.parent().unwrap().to_path_buf();
    let (victim, victim_rel) = (0..4096)
        .map(|i| format!("victim-{i}.bin"))
        .map(|path| {
            let rel = shard::rel_path(&gp(&path), levels);
            (path, rel)
        })
        .find(|(_, rel)| rel.parent().unwrap() != kept_dir)
        .unwrap();
    let mut lock = Lock::default();
    insert(&mut lock, "kept.bin", "a".repeat(64));
    save(&lock, root, levels).unwrap();
    std::os::unix::fs::symlink(
        external,
        root.join("gat.lock").join(victim_rel.parent().unwrap()),
    )
    .unwrap();
    (
        victim,
        PathBuf::from(victim_rel.file_name().unwrap()),
        root.join("gat.lock").join(kept_rel),
    )
}

#[cfg(unix)]
fn assert_symlink_rejected<T>(result: Result<T>) {
    let error = result.err();
    assert!(
        matches!(
            error,
            Some(LockError::UnsupportedOnDiskKind {
                kind: OnDiskKind::Symlink,
                ..
            })
        ),
        "{error:?}"
    );
}

#[cfg(unix)]
#[test]
fn sharded_save_never_writes_through_a_symlinked_fan_out_directory() {
    let levels = LockShardLevels::new(2).unwrap();
    for incremental in [false, true] {
        let tmp = tempfile::tempdir().unwrap();
        let external = tempfile::tempdir().unwrap();
        let (victim, _, kept_shard) =
            depth_two_tree_with_symlinked_fan_out(tmp.path(), external.path());
        let kept_before = std::fs::read(&kept_shard).unwrap();
        let mut lock = Lock::default();
        insert(&mut lock, "kept.bin", "b".repeat(64));
        insert(&mut lock, &victim, "c".repeat(64));

        assert_symlink_rejected(if incremental {
            save_for_shape_with_publication(
                lock.ordered_entries(),
                tmp.path(),
                OnDiskShape::Sharded(levels),
            )
            .map(drop)
        } else {
            save(&lock, tmp.path(), levels)
        });
        assert_eq!(std::fs::read_dir(external.path()).unwrap().count(), 0);
        assert_eq!(std::fs::read(&kept_shard).unwrap(), kept_before);
    }
}

#[cfg(unix)]
#[test]
fn sparse_save_never_writes_through_a_symlinked_fan_out_directory() {
    let levels = LockShardLevels::new(2).unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let external = tempfile::tempdir().unwrap();
    let (victim, _, kept_shard) =
        depth_two_tree_with_symlinked_fan_out(tmp.path(), external.path());
    let kept_before = std::fs::read(&kept_shard).unwrap();
    let kept_id = LockShardId::for_path(&gp("kept.bin"), levels);
    let victim_id = LockShardId::for_path(&gp(&victim), levels);

    assert_symlink_rejected(save_sparse_shards(
        &layout(tmp.path()),
        &BTreeSet::from([kept_id, victim_id]),
        &BTreeMap::from([
            (kept_id, vec![entry("kept.bin", &"b".repeat(64))]),
            (victim_id, vec![entry(&victim, &"c".repeat(64))]),
        ]),
        &BTreeMap::new(),
    ));
    assert_eq!(std::fs::read_dir(external.path()).unwrap().count(), 0);
    assert_eq!(std::fs::read(&kept_shard).unwrap(), kept_before);
}

#[cfg(unix)]
#[test]
fn sparse_removal_never_deletes_through_a_symlinked_fan_out_directory() {
    let levels = LockShardLevels::new(2).unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let external = tempfile::tempdir().unwrap();
    let (victim, victim_leaf, kept_shard) =
        depth_two_tree_with_symlinked_fan_out(tmp.path(), external.path());
    let outside = external.path().join(victim_leaf);
    std::fs::write(&outside, b"outside the repository").unwrap();
    let kept_id = LockShardId::for_path(&gp("kept.bin"), levels);
    let victim_id = LockShardId::for_path(&gp(&victim), levels);

    // The kept shard empties too, but nothing may be deleted once any
    // touched shard's fan-out directory is a symlink.
    assert_symlink_rejected(save_sparse_shards(
        &layout(tmp.path()),
        &BTreeSet::from([kept_id, victim_id]),
        &BTreeMap::new(),
        &BTreeMap::new(),
    ));
    assert_eq!(std::fs::read(&outside).unwrap(), b"outside the repository");
    assert!(kept_shard.is_file());
}

#[cfg(unix)]
#[test]
fn sparse_save_never_writes_through_a_symlinked_lock_directory() {
    let levels = LockShardLevels::new(2).unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let external = tempfile::tempdir().unwrap();
    let link = tmp.path().join("gat.lock");
    std::os::unix::fs::symlink(external.path(), &link).unwrap();
    let id = LockShardId::for_path(&gp("a.bin"), levels);

    assert_symlink_rejected(save_sparse_shards(
        &layout(tmp.path()),
        &BTreeSet::from([id]),
        &BTreeMap::from([(id, vec![entry("a.bin", &"a".repeat(64))])]),
        &BTreeMap::new(),
    ));
    assert_eq!(std::fs::read_dir(external.path()).unwrap().count(), 0);
    assert!(std::fs::symlink_metadata(&link).unwrap().is_symlink());
}

#[cfg(unix)]
#[test]
fn flat_publication_rejects_a_symlinked_shard_directory_without_removing_it() {
    for streaming in [false, true] {
        let tmp = tempfile::tempdir().unwrap();
        let external = tempfile::tempdir().unwrap();
        let link = tmp.path().join("gat.lock");
        std::os::unix::fs::symlink(external.path(), &link).unwrap();
        let mut rows = vec![entry("a.bin", &"a".repeat(64))].into_iter();
        let result = if streaming {
            publish_flat_shard_streaming(&layout(tmp.path()), || Ok(rows.next()))
        } else {
            publish_flat_shard(&layout(tmp.path()), &rows.collect::<Vec<_>>(), None)
        };
        assert!(matches!(
            result,
            Err(LockError::UnsupportedOnDiskKind {
                kind: OnDiskKind::Symlink,
                ..
            })
        ));
        assert!(std::fs::symlink_metadata(&link).unwrap().is_symlink());
        assert!(external.path().is_dir());
    }
}

#[test]
fn list_shard_files_reports_shards_in_shard_id_order() {
    let tmp = tempfile::tempdir().unwrap();
    let mut lock = Lock::default();
    for i in 0..64 {
        insert(&mut lock, &format!("file-{i}.bin"), "a".repeat(64));
    }
    save(&lock, tmp.path(), LockShardLevels::new(2).unwrap()).unwrap();
    let ids: Vec<_> = list_shard_files(tmp.path())
        .unwrap()
        .into_iter()
        .map(|file| file.shard_id)
        .collect();
    assert!(ids.len() > 1);
    assert!(ids.is_sorted());
}

#[test]
fn mount_selection_merges_only_matching_rows_and_lends_relative_names() {
    use gat_core::globs::GatGlobPattern;
    use gat_core::lexical_path::{GatSubpath, GatSubpathRef};
    use gat_core::selection::Selection;

    let lock = Lock {
        entries: [
            "data.bin",
            "data/a.bin",
            "data/b.txt",
            "data/sub/é\t.bin",
            "data/z.bin",
            "data0/other.bin",
        ]
        .into_iter()
        .enumerate()
        .map(|(i, name)| entry(name, &format!("{i:064x}")))
        .collect(),
    };
    let directory = Selection::from_scope_patterns(
        GatSubpath::parse_canonical("data").unwrap(),
        vec![GatGlobPattern::parse("**/*.bin").unwrap()],
        vec![GatGlobPattern::parse("z.bin").unwrap()],
    );
    let file = Selection::from_scope_patterns(
        GatSubpath::parse_canonical("data/a.bin").unwrap(),
        Vec::new(),
        Vec::new(),
    );
    for depth in [0, 1, 2] {
        let tmp = tempfile::tempdir().unwrap();
        save(&lock, tmp.path(), LockShardLevels::new(depth).unwrap()).unwrap();
        let view = read(tmp.path()).unwrap();
        let before = gat_core::lock::test_probes::owned_entries();
        let relative = |name| GatSubpathRef::Path(GatPathRef::parse_canonical(name).unwrap());
        assert!(view.relative_entries(&directory).eq([
            (relative("a.bin"), lock.entries[1].oid),
            (relative("sub/é\t.bin"), lock.entries[3].oid)
        ]));
        let comparisons = crate::lock::test_support::merge_head_comparisons();
        assert!(
            view.relative_entries(&file)
                .eq([(GatSubpathRef::Root, lock.entries[1].oid)])
        );
        assert_eq!(
            crate::lock::test_support::merge_head_comparisons(),
            comparisons
        );
        assert_eq!(gat_core::lock::test_probes::owned_entries(), before);
    }
}
