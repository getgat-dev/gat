use super::publish::{HashingWriter, ShardPublishPolicy, render_rows, stage_rendered_shard};
use super::*;
use crate::file_state::read_test_hooks;
use crate::lock::LockDomainError;
use gat_core::lock::EntryBuffer;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

/// Replace the live lock files, in whatever shape they are, with `lock`.
pub(super) fn save(lock: &Lock, root: &Path, shard_levels: LockShardLevels) -> Result<()> {
    if on_disk_shape(root)?.is_some_and(|levels| levels != shard_levels) {
        let path = root.join("gat.lock");
        if path.is_dir() {
            std::fs::remove_dir_all(path).unwrap();
        } else {
            std::fs::remove_file(path).unwrap();
        }
    }
    publish::save(lock.ordered_entries(), root, shard_levels).map(drop)
}

/// The live lock in path order rather than shard order.
fn load_sorted(root: &Path) -> Lock {
    let mut lock = load(root).unwrap();
    lock.entries.sort_unstable_by(|a, b| a.path.cmp(&b.path));
    lock
}

fn render_entries(entries: &[Entry]) -> String {
    let mut out = String::new();
    render_rows(
        OrderedEntries::new(entries).rows().map(Entry::as_borrowed),
        &mut out,
    );
    out
}

fn publish_flat(repo: &crate::RepositoryLayout, entries: &[Entry]) -> Result<SparseShardPublish> {
    publish_flat_streaming(repo, |emit| {
        entries.iter().map(Entry::as_borrowed).try_for_each(emit)
    })
}

/// Stage and publish `rendered` at `path`, skipping an unchanged file.
fn publish_unless_unchanged(
    path: &Path,
    rendered: &str,
    prior: Option<(
        super::super::ShardContentIdentity,
        crate::file_state::StatProof,
    )>,
) -> Result<ShardEvidence> {
    stage_rendered_shard(
        path.parent().unwrap(),
        path,
        LockShardId::flat(),
        rendered,
        ShardPublishPolicy::SkipIfUnchanged { prior },
    )?
    .publish(path)
}

/// Count the content reads of the lock file at `path`.
fn count_reads(path: &Path) -> (Arc<AtomicUsize>, read_test_hooks::HookGuard) {
    let reads = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&reads);
    let guard = read_test_hooks::install(path.to_path_buf(), move |_| {
        counter.fetch_add(1, Ordering::SeqCst);
    });
    (reads, guard)
}

fn layout(root: &std::path::Path) -> crate::RepositoryLayout {
    crate::RepositoryLayout::at(root.to_path_buf())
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

/// Publish one group. A touched shard without rows is removed.
fn save_sparse_shards(
    layout: &crate::RepositoryLayout,
    touched: &BTreeSet<LockShardId>,
    rows_by_shard: &BTreeMap<LockShardId, Vec<Entry>>,
    priors: &BTreeMap<
        LockShardId,
        (
            crate::lock::ShardContentIdentity,
            crate::file_state::StatProof,
        ),
    >,
) -> Result<SparseShardPublish> {
    let rows = touched
        .iter()
        .map(|id| {
            let rows = rows_by_shard.get(id).map_or(&[][..], Vec::as_slice);
            let ordered = OrderedEntries::new(rows);
            (*id, ordered.rows().map(Entry::as_borrowed).collect())
        })
        .collect();
    let mut publication = SparsePublication::begin(layout)?;
    publication.stage(&rows, priors)?;
    publication.publish()
}

/// A moved row can leave its source shard in one group and enter its
/// destination in a later one.
#[test]
fn a_failed_group_leaves_the_whole_lock_unchanged() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = layout(tmp.path());
    let levels = LockShardLevels::new(1).unwrap();
    let mut lock = Lock::default();
    insert(&mut lock, "source.bin", "a".repeat(64));
    publish_complete_with_evidence(&repo, lock.ordered_entries(), levels).unwrap();
    let source = LockShardId::for_path(&gp("source.bin"), levels);
    let moved = entry("moved.bin", &"a".repeat(64));
    let destination = LockShardId::for_path(&moved.path, levels);

    let rows = || std::iter::once(moved.as_borrowed()).collect();
    let mut publication = SparsePublication::begin(&repo).unwrap();
    publication
        .stage(
            &BTreeMap::from([(source, EntryBuffer::new()), (destination, rows())]),
            &BTreeMap::new(),
        )
        .unwrap();
    // No sharded publication accepts the flat shard.
    let rejected = BTreeMap::from([(LockShardId::flat(), rows())]);
    assert!(publication.stage(&rejected, &BTreeMap::new()).is_err());
    drop(publication);

    assert_eq!(load(tmp.path()).unwrap(), lock);
    assert!(!tmp.path().join(".gat/lock-staging").exists());
}

#[test]
fn an_emptied_shard_outlives_a_failure_to_sync_the_destination() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = layout(tmp.path());
    let levels = LockShardLevels::new(1).unwrap();
    let mut lock = Lock::default();
    insert(&mut lock, "source.bin", "a".repeat(64));
    publish_complete_with_evidence(&repo, lock.ordered_entries(), levels).unwrap();
    let source = LockShardId::for_path(&gp("source.bin"), levels);
    let moved = entry("moved.bin", &"a".repeat(64));
    let destination = LockShardId::for_path(&moved.path, levels);
    assert_ne!(source, destination);
    let rows = BTreeMap::from([(destination, vec![moved])]);

    let _fault = gat_core::fault::armed("syncing gat.lock");
    let touched = BTreeSet::from([source, destination]);
    assert!(save_sparse_shards(&repo, &touched, &rows, &BTreeMap::new()).is_err());
    let exists = |shard: LockShardId| tmp.path().join(shard.canonical().as_str()).exists();
    assert!(exists(source) && exists(destination));

    save_sparse_shards(&repo, &touched, &rows, &BTreeMap::new()).unwrap();
    assert!(!exists(source) && exists(destination));
}

#[test]
fn a_damaged_shard_of_the_same_length_is_replaced() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("gat.lock");
    let rendered = render_entries(&[entry("a.bin", &"a".repeat(64))]);
    std::fs::write(&path, vec![0xff; rendered.len()]).unwrap();
    publish_unless_unchanged(&path, &rendered, None).unwrap();
    assert_eq!(std::fs::read_to_string(&path).unwrap(), rendered);
}

/// `.gat` can be a volume of its own, for example in a container.
#[cfg(target_os = "linux")]
#[test]
fn publication_stages_on_the_filesystem_of_the_lock() {
    use std::os::unix::fs::MetadataExt as _;
    let Ok(other) = tempfile::tempdir_in("/dev/shm") else {
        return;
    };
    let tmp = tempfile::tempdir().unwrap();
    let device = |path: &Path| std::fs::metadata(path).unwrap().dev();
    if device(other.path()) == device(tmp.path()) {
        return;
    }
    std::os::unix::fs::symlink(other.path(), tmp.path().join(".gat")).unwrap();
    assert_publishes_beside_a_separate_private_directory(tmp.path());
}

/// Two mounts of one filesystem have the same device but refuse renames.
#[cfg(target_os = "linux")]
#[test]
fn publication_stages_on_the_mount_of_the_lock() {
    const ROOT: &str = "GAT_TEST_SEPARATE_MOUNT_ROOT";
    const MOUNT_AND_RUN: &str = r#"mount --bind "$1" "$2" || exit 1; exec "$3" --exact "$4""#;
    if let Some(root) = std::env::var_os(ROOT) {
        return assert_publishes_beside_a_separate_private_directory(Path::new(&root));
    }
    let volume = tempfile::tempdir().unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let private = tmp.path().join(".gat");
    std::fs::create_dir(&private).unwrap();
    let Ok(output) = std::process::Command::new("unshare")
        .args(["-rm", "sh", "-c", MOUNT_AND_RUN, "sh"])
        .args([volume.path(), &private])
        .arg(std::env::current_exe().unwrap())
        .arg("lock::persistence::tests::publication_stages_on_the_mount_of_the_lock")
        .env(ROOT, tmp.path())
        .output()
    else {
        return;
    };
    // Any other failure means that this system denies private mounts.
    let failed_test = 101;
    assert_ne!(output.status.code(), Some(failed_test), "{output:?}");
    if output.status.success() {
        assert!(
            tmp.path().join("gat.lock").is_file(),
            "the test did not run"
        );
    }
}

#[cfg(target_os = "linux")]
fn assert_publishes_beside_a_separate_private_directory(root: &Path) {
    let mut lock = Lock::default();
    insert(&mut lock, "a.bin", "a".repeat(64));
    let notes = root.join(".gat-lock-staging/notes.txt");
    std::fs::create_dir(notes.parent().unwrap()).unwrap();
    std::fs::write(&notes, b"worktree notes").unwrap();

    save(&lock, root, LockShardLevels::FLAT).unwrap();
    assert_eq!(std::fs::read(&notes).unwrap(), b"worktree notes");
    let reshaped = reshape_transactional(
        root,
        &lock.ordered_entries(),
        LockShardLevels::FLAT,
        LockShardLevels::new(1).unwrap(),
    );

    assert!(matches!(
        reshaped,
        Err(LockError::Persistence(
            PersistenceError::ReshapeAcrossMounts
        ))
    ));
    assert_eq!(load(root).unwrap(), lock);
    assert!(root.join("gat.lock").is_file());
    assert_eq!(std::fs::read(&notes).unwrap(), b"worktree notes");
    assert_eq!(std::fs::read_dir(root).unwrap().count(), 3);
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
/// [`publish_flat_streaming`] returns must equal
/// `hash_shard_bytes` of the exact bytes it published, even though it
/// never rereads the completed temp file to compute that identity --
/// proving the single-pass incremental hasher agrees with the
/// in-memory canonical primitive over the same final bytes.
#[test]
fn publish_flat_streaming_identity_matches_hash_shard_bytes_of_the_published_file() {
    let tmp = tempfile::tempdir().unwrap();
    let entries = [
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
    let published = publish_flat(&layout(tmp.path()), &entries)
        .unwrap()
        .published;

    let on_disk = std::fs::read(tmp.path().join("gat.lock")).unwrap();
    assert_eq!(
        published[0].identity,
        crate::lock::hash_shard_bytes(&on_disk)
    );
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
    let lock = Lock { entries };
    let expected = lock.to_string();
    let published = publish_flat(&layout(tmp.path()), &lock.entries)
        .unwrap()
        .published;
    let actual = std::fs::read(tmp.path().join("gat.lock")).unwrap();
    assert_eq!(actual, expected.as_bytes());
    assert_eq!(
        published[0].identity,
        crate::lock::hash_shard_bytes(&actual)
    );
}

#[test]
fn streaming_source_failure_preserves_existing_file_and_removes_staging_file() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("gat.lock");
    std::fs::write(&path, b"existing lock").unwrap();
    let result = publish_flat_streaming(&layout(tmp.path()), |emit| {
        emit(entry("a", &"ab".repeat(32)).as_borrowed())?;
        Err(LockError::RowSource(Box::new(std::io::Error::other(
            "source failed",
        ))))
    });
    assert!(matches!(result, Err(LockError::RowSource(_))));
    assert_eq!(std::fs::read(path).unwrap(), b"existing lock");
    assert!(!tmp.path().join(".gat/lock-staging").exists());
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
                hasher: blake3::Hasher::new(),
            };
            let input = vec![b'x'; 4097];
            let result = {
                let mut buffered = BufWriter::with_capacity(size, &mut sink);
                buffered.write_all(&input).and_then(|()| buffered.flush())
            };
            assert_eq!(result.is_ok(), limit == usize::MAX && !fail_flush);
            assert_eq!(sink.hasher.finalize(), blake3::hash(&sink.writer.bytes));
            if result.is_ok() {
                assert_eq!(sink.writer.bytes, input);
            }
        }
    }
}

#[test]
fn empty_flat_publication_removes_a_flat_lock_or_an_empty_shard_tree() {
    for prior in [None, Some("file"), Some("tree")] {
        let tmp = tempfile::tempdir().unwrap();
        let live = tmp.path().join("gat.lock");
        match prior {
            Some("file") => std::fs::write(&live, Lock::default().to_string()).unwrap(),
            Some(_) => std::fs::create_dir_all(live.join("aa/bb")).unwrap(),
            None => {}
        }
        let SparseShardPublish { published, removed } =
            publish_flat(&layout(tmp.path()), &[]).unwrap();
        assert!(published.is_empty());
        assert_eq!(removed, [LockShardId::flat()]);
        assert!(!live.exists());
    }
}

#[test]
fn flat_publication_never_removes_a_populated_shard_tree() {
    let tmp = tempfile::tempdir().unwrap();
    let lock = Lock {
        entries: vec![entry("data/a.bin", &"ab".repeat(32))],
    };
    save(&lock, tmp.path(), LockShardLevels::new(2).unwrap()).unwrap();
    let repo = layout(tmp.path());
    assert!(publish_flat(&repo, &lock.entries).is_err());
    assert!(publish_flat(&repo, &[]).is_err());
    assert!(publish::save(lock.ordered_entries(), tmp.path(), LockShardLevels::FLAT).is_err());
    assert_eq!(load(tmp.path()).unwrap(), lock);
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
        publish_flat_streaming(repo, |_| Ok(())).map(drop)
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
    let tmp = tempfile::tempdir().unwrap();
    let target = tmp.path().join("target");
    std::fs::write(&target, "preserve").unwrap();
    let link = tmp.path().join("gat.lock");
    std::os::unix::fs::symlink(&target, &link).unwrap();
    assert!(publish_flat(&layout(tmp.path()), &[]).is_err());
    assert!(std::fs::symlink_metadata(&link).unwrap().is_symlink());
    assert_eq!(std::fs::read_to_string(target).unwrap(), "preserve");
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
        let exact = lock.entries[25].path.as_borrowed();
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
            Some(gp("data").as_borrowed()),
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
        assert!(
            LiveLockOids::at(tmp.path())
                .visit(|_| panic!("OID emitted before validation"))
                .is_err()
        );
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
fn observed_shards_check_siblings_and_new_parents_for_git_names() {
    let tmp = tempfile::tempdir().unwrap();
    let file = tmp.path().join("gat.lock");
    let version = super::super::VERSION;
    let oid = "a".repeat(64);
    for forbidden in [
        "data/.GiT",
        "data/GIT~1",
        "data/sub/.g\u{200c}it/config",
        "git~1/config",
    ] {
        let text = format!("{version}\n{oid}\tdata/-a\n{oid}\tdata/-b\n{oid}\t{forbidden}\n");
        std::fs::write(&file, text).unwrap();
        assert!(matches!(
            observe_shards(tmp.path(), |_| None),
            Err(LockError::GitDirectoryPath { path }) if path == forbidden
        ));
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
        assert!(
            LiveLockOids::at(tmp.path())
                .visit(|_| panic!("OID before validation"))
                .is_err()
        );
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

        let error = LiveLockOids::at(tmp.path())
            .visit(|_| panic!("incomplete keep set"))
            .unwrap_err();
        assert!(
            matches!(error, LockError::FileState(FileStateError::Observed { path })
            if path == tmp.path().join("gat.lock"))
        );

        // A disappearance before the initial stat retains its coherence error.
        assert!(matches!(read_files(&files),
            Err(LockError::FileState(FileStateError::NotRegularFile { path })) if &path == last));
    }
}

#[test]
fn flat_reads_extend_a_block_through_a_split_character_and_validate_the_tail() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("gat.lock");
    let prefix = format!("{}\n{}\t", super::super::VERSION, "a".repeat(64));
    let long = format!("{}é", "a".repeat(FLAT_BLOCK_BYTES - prefix.len() - 1));
    let text = format!("{prefix}{long}\r\n{}\tz\\x09last\n", "b".repeat(64));
    std::fs::write(&path, &text).unwrap();
    let before = crate::lock::test_support::file_validation_parses();
    let view = read(tmp.path()).unwrap();
    assert_eq!(
        crate::lock::test_support::file_validation_parses() - before,
        1
    );
    assert!(
        view.ordered_entries(None)
            .map(|row| (row.path.as_str(), row.oid))
            .eq([
                (long.as_str(), Oid::from_bytes([0xaa; 32])),
                ("z\tlast", Oid::from_bytes([0xbb; 32]))
            ])
    );

    // The mirror must hash the original framing and escapes, including
    // the bytes read past each block boundary, in the same single read.
    let (reads, guard) = count_reads(&path);
    let (evidence, imported) = observe_shards(tmp.path(), |_| None).unwrap().into_lock();
    drop(guard);
    assert_eq!(reads.load(Ordering::SeqCst), 1);
    let identity = crate::lock::ShardContentIdentity::hash(text.as_bytes());
    assert_eq!(evidence[0].identity(), identity);
    assert_eq!(
        Some(evidence[0].proof()),
        crate::file_state::observe_regular_file_no_follow(&path)
    );
    assert!(imported.entries().eq(view.entries()));

    // A prior identity still allows an unchanged file to skip decoding.
    let before = crate::lock::test_support::file_validation_parses();
    let refreshed = observe_shards(tmp.path(), |_| Some((identity, None))).unwrap();
    assert_eq!(refreshed.stat_only.len(), 1);
    assert_eq!(crate::lock::test_support::file_validation_parses(), before);

    let tail = gat_core::selection::Selection::from_scope_patterns(
        gat_core::lexical_path::GatSubpath::parse_canonical("z\tlast").unwrap(),
        Vec::new(),
        Vec::new(),
    );
    let selected = || read_listing(tmp.path(), &tail, Some(1), || false);
    let Some(LockListing::Selected { total, batches }) = selected().unwrap() else {
        panic!("a flat selection should release the unselected blocks");
    };
    assert_eq!(total, 1);
    assert!(
        batches
            .iter()
            .flat_map(gat_core::lock::EntryBuffer::entries)
            .eq(view.entries().skip(1))
    );

    std::fs::write(&path, text.trim_end()).unwrap();
    // Interrupt before decoding the malformed second block, even when
    // enough matches for the preview were already available.
    let checks = std::cell::Cell::new(0);
    let interrupted = read_listing(
        tmp.path(),
        &gat_core::selection::Selection::root(),
        Some(1),
        || {
            checks.set(checks.get() + 1);
            checks.get() == 2
        },
    )
    .unwrap();
    assert!(interrupted.is_none());
    assert_eq!(checks.get(), 2);
    let observed = || observe_shards(tmp.path(), |_| None).map(|shards| shards.into_lock().1);
    let all_reads = || {
        [
            read(tmp.path()).map(drop),
            observed().map(drop),
            selected().map(drop),
        ]
    };
    for result in all_reads() {
        assert!(matches!(
            result,
            Err(LockError::InvalidShard {
                source: LockDomainError::MalformedRow { line: 3, .. },
                ..
            })
        ));
    }
    let mut invalid = text.into_bytes();
    // A syntax error early in the file must not hide a later UTF-8 error.
    invalid[0] = b'?';
    let offset = invalid.len();
    invalid.push(0xff);
    std::fs::write(&path, invalid).unwrap();
    for result in all_reads() {
        let Err(LockError::CorruptShard { source, .. }) = result else {
            panic!("expected invalid UTF-8 to take precedence");
        };
        assert_eq!(
            source.to_string(),
            format!("invalid UTF-8 at byte {offset}")
        );
    }

    let _guard = read_test_hooks::install(path, |path| {
        std::fs::write(path, format!("{}\n", super::super::VERSION)).unwrap();
    });
    assert!(matches!(
        observed(),
        Err(LockError::FileState(
            crate::file_state::FileStateError::Observed { .. }
        ))
    ));
}

#[test]
fn retrying_a_flat_listing_discards_the_complete_failed_attempt() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("gat.lock");
    std::fs::write(&path, render_entries(&[entry("initial", &"ab".repeat(32))])).unwrap();
    let mut changes = ["transient", "final"].into_iter();
    let _guard = read_test_hooks::install(path, move |path| {
        if let Some(name) = changes.next() {
            std::fs::write(path, render_entries(&[entry(name, &"cd".repeat(32))])).unwrap();
        }
    });
    let result = read_listing(
        tmp.path(),
        &gat_core::selection::Selection::root(),
        Some(1),
        || false,
    )
    .unwrap();
    let Some(LockListing::Selected { total, batches }) = result else {
        panic!("expected a bounded flat listing");
    };
    assert_eq!(total, 1);
    assert!(
        batches
            .iter()
            .flat_map(gat_core::lock::EntryBuffer::entries)
            .map(|r| r.path.as_str())
            .eq(["final"])
    );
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
    let view = ValidatedLockFile::from_owned(text).unwrap();
    ResidentShard::from_decoded((LockShardId::flat(), view), ()).unwrap()
}

#[test]
fn directory_length_collisions_require_an_exact_merge() {
    let levels = LockShardLevels::new(2).unwrap();
    let shard = |path: &str| {
        let id = LockShardId::for_path(&gp(path), levels);
        ResidentShard::from_decoded((id, resident_shard(path).view), ()).unwrap()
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
            assert!(!summaries_disjoint(&shards));
            assert_eq!(certify_shards(&shards).is_err(), conflict);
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
                let shards = selected.map(resident_shard);
                assert_eq!(
                    certify_merged_paths(&shards).is_err(),
                    invalid,
                    "{selected:?}"
                );
            }
        }
    }
}

#[test]
fn the_first_misplaced_row_in_shard_order_is_reported() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("gat.lock");
    std::fs::create_dir(&dir).unwrap();
    // The second and third shards repeat a path and conflict with the first.
    for (name, path) in [("00.tsv", "z"), ("01.tsv", "z/b"), ("02.tsv", "z/b")] {
        let lock = Lock {
            entries: vec![entry(path, &"ab".repeat(32))],
        };
        std::fs::write(dir.join(name), lock.to_string()).unwrap();
    }
    assert!(matches!(
        load(tmp.path()),
        Err(LockError::Domain(LockDomainError::MisplacedShardRow { path, actual, .. }))
            if path == "z" && actual == "gat.lock/00.tsv"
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
        let mut result = publish::save(lock.ordered_entries(), tmp.path(), levels).unwrap();
        let shard = result.pop().unwrap();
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
    let mut evidence =
        publish::save(lock.ordered_entries(), root.path(), LockShardLevels::FLAT).unwrap();
    let shard = evidence.pop().unwrap();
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
fn a_file_that_keeps_changing_is_never_read() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("gat.lock");
    let original = Lock {
        entries: vec![entry("a.bin", &"ab".repeat(32))],
    };
    std::fs::write(&path, original.to_string()).unwrap();

    // Both documents are valid, but every observation straddles a change.
    let mut next = [Lock::default(), original].into_iter().cycle();
    let _guard = read_test_hooks::install(path, move |path| {
        std::fs::write(path, next.next().unwrap().to_string()).unwrap();
    });
    assert!(matches!(
        read(tmp.path()),
        Err(LockError::FileState(
            crate::file_state::FileStateError::Observed { .. }
        ))
    ));
}

/// Another process moves a row between two shards after the destination was
/// read and before the source is, so the files read hold the row nowhere.
#[test]
fn a_row_moved_between_shards_during_a_read_is_never_lost() {
    let levels = LockShardLevels::new(1).unwrap();
    let shard = |row: &Entry| LockShardId::for_path(&row.path, levels);
    let mut rows: Vec<_> = (0..64)
        .map(|i| entry(&format!("row-{i}.bin"), &"cd".repeat(32)))
        .collect();
    rows.sort_by_key(shard);
    rows.dedup_by_key(|row| shard(row));
    // Every shard keeps a row, so the move only rewrites files.
    let [first, between, .., last] = rows.as_slice() else {
        panic!("fixture needs three shards");
    };
    let moved_into = |id: LockShardId| {
        (0..4096)
            .map(|i| entry(&format!("moved-{i}.bin"), &"ab".repeat(32)))
            .find(|row| shard(row) == id)
            .unwrap()
    };
    let (source, destination) = (moved_into(shard(last)), moved_into(shard(first)));
    let with = |row: &Entry| Lock {
        entries: vec![first.clone(), between.clone(), last.clone(), row.clone()],
    };
    let interrupted = || {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().to_path_buf();
        let staged = root.join("staged");
        std::fs::create_dir(&staged).unwrap();
        save(&with(&source), &root, levels).unwrap();
        save(&with(&destination), &staged, levels).unwrap();
        let mut rewritten = vec![shard(first).to_string(), shard(last).to_string()];
        let hook = read_test_hooks::install(root.join(shard(between).to_string()), move |_| {
            for file in std::mem::take(&mut rewritten) {
                std::fs::rename(staged.join(&file), root.join(&file)).unwrap();
            }
        });
        (tmp, hook)
    };
    // One worker reads the shards in order.
    let one_worker = rayon::ThreadPoolBuilder::new()
        .num_threads(1)
        .build()
        .unwrap();

    let (tmp, _hook) = interrupted();
    let lock = one_worker.install(|| load_sorted(tmp.path()));
    let mut expected = with(&destination);
    expected
        .entries
        .sort_unstable_by(|a, b| a.path.cmp(&b.path));
    assert_eq!(lock, expected);

    // Garbage collection fails instead of trying again.
    let (tmp, _hook) = interrupted();
    let result = one_worker.install(|| {
        LiveLockOids::at(tmp.path()).visit(|_| panic!("visited an object of a torn read"))
    });
    assert!(matches!(
        result,
        Err(LockError::FileState(
            crate::file_state::FileStateError::Observed { .. }
        ))
    ));
}

#[test]
fn an_unchanged_lock_lends_its_objects_once() {
    for levels in [0, 1] {
        let tmp = tempfile::tempdir().unwrap();
        let mut lock = Lock::default();
        let mut live = LiveLockOids::at(tmp.path());
        let mut visited = || {
            let mut count = 0;
            live.visit(|_| count += 1).unwrap();
            count
        };
        assert_eq!(visited(), 0);
        for (path, rows) in [("a.bin", 1), ("b.bin", 2)] {
            insert(&mut lock, path, "a".repeat(64));
            save(&lock, tmp.path(), LockShardLevels::new(levels).unwrap()).unwrap();
            assert_eq!((visited(), visited()), (rows, 0));
        }
    }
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
fn reads_follow_a_reshape_that_changes_the_lock_between_file_and_directory() {
    let levels = LockShardLevels::new(1).unwrap();
    for (from, to) in [
        (LockShardLevels::FLAT, levels),
        (levels, LockShardLevels::FLAT),
    ] {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let lock = Lock {
            entries: vec![
                entry("a.bin", &"ab".repeat(32)),
                entry("b.bin", &"cd".repeat(32)),
            ],
        };
        save(&lock, root, from).unwrap();
        let staged = root.join("staged");
        std::fs::create_dir(&staged).unwrap();
        save(&lock, &staged, to).unwrap();
        let first = list_shard_files(root).unwrap().swap_remove(0).full_path;
        let live = root.join("gat.lock");
        let backup = root.join("backup");
        let _guard = read_test_hooks::install(first, move |_| {
            std::fs::rename(&live, &backup).unwrap();
            std::fs::rename(staged.join("gat.lock"), &live).unwrap();
        });
        let view = read(root).unwrap();
        assert_eq!(view.shard_levels(), Some(to));
        assert_eq!(view.len(), lock.entries.len());
        assert_eq!(load_sorted(root), lock);
    }
}

#[test]
fn only_a_moved_file_repeats_discovery() {
    use crate::file_state::FileStateError::{NotRegularFile, Observed};

    let tmp = tempfile::tempdir().unwrap();
    let file = tmp.path().join("file");
    std::fs::write(&file, b"changed").unwrap();
    let below_a_file = file.join("aa.tsv");
    for path in [tmp.path().join("missing"), below_a_file, tmp.path().into()] {
        assert!(discovered_file_moved(
            &NotRegularFile { path: path.clone() }.into()
        ));
        assert!(discovered_file_moved(&Observed { path }.into()));
    }
    assert!(!discovered_file_moved(
        &Observed { path: file.clone() }.into()
    ));
    let denied = std::io::Error::from(std::io::ErrorKind::PermissionDenied);
    assert!(!discovered_file_moved(&LockError::io(
        "reading", file, denied
    )));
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
            Some(gp(exact).as_borrowed()),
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
        Some(gp("data/a.bin").as_borrowed()),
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
        let canonical = shard_id.to_string();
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
        .filter(|e| e.file_name() != "gat.lock" && e.file_name() != ".gat")
        .collect();
    assert!(leftovers.is_empty(), "leftover entries: {leftovers:?}");
    assert!(!tmp.path().join(".gat/lock-staging").exists());
}

#[test]
fn publication_cleanup_preserves_unexpected_entries_in_private_staging() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = layout(tmp.path());
    let notes = tmp.path().join(".gat/lock-staging/notes.txt");
    let row = entry("a", &"ab".repeat(32));
    publish_flat_streaming(&repo, |emit| {
        emit(row.as_borrowed())?;
        std::fs::write(&notes, b"notes").unwrap();
        Ok(())
    })
    .unwrap();
    assert_eq!(std::fs::read(&notes).unwrap(), b"notes");

    // A later publication must not mistake the notes for crash leftovers.
    assert!(publish_flat(&repo, &[row]).is_err());
    assert_eq!(std::fs::read(&notes).unwrap(), b"notes");
}

#[test]
fn staged_shards_stay_outside_the_lock_and_crash_leftovers_are_swept() {
    let tmp = tempfile::tempdir().unwrap();
    let levels = LockShardLevels::new(1).unwrap();
    let mut lock = Lock::default();
    insert(&mut lock, "a.bin", "a".repeat(64));
    insert(&mut lock, "b.bin", "b".repeat(64));
    save(&lock, tmp.path(), levels).unwrap();
    let staging = tmp.path().join(".gat/lock-staging");
    std::fs::create_dir_all(&staging).unwrap();
    std::fs::write(staging.join(".tmp-crashed"), b"partial").unwrap();
    assert_eq!(load_sorted(tmp.path()), lock);

    let files = list_shard_files(tmp.path()).unwrap();
    assert_eq!(files.len(), 2);
    for entry in &mut lock.entries {
        entry.oid = gat_core::oid::Oid::from_bytes([7; 32]);
    }
    // One worker stages the first shard before it compares the second, so
    // the hook observes a publication with a staged file.
    let root = tmp.path().to_path_buf();
    let expected = files.clone();
    let staged = staging.clone();
    let observed = Arc::new(AtomicUsize::new(0));
    let calls = Arc::clone(&observed);
    let guard = read_test_hooks::install(files[1].full_path.clone(), move |_| {
        assert_eq!(std::fs::read_dir(&staged).unwrap().count(), 1);
        assert_eq!(list_shard_files(&root).unwrap(), expected);
        calls.fetch_add(1, Ordering::SeqCst);
    });
    rayon::ThreadPoolBuilder::new()
        .num_threads(1)
        .build()
        .unwrap()
        .install(|| save(&lock, tmp.path(), levels))
        .unwrap();
    drop(guard);
    assert_eq!(observed.load(Ordering::SeqCst), 1);
    assert_eq!(load_sorted(tmp.path()), lock);
    assert!(!staging.exists());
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
            let repo = layout(tmp.path());
            s.spawn(move || {
                let levels = LockShardLevels::FLAT;
                publish_complete_with_evidence(&repo, lock.ordered_entries(), levels).unwrap();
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
    assert_eq!(
        on_disk_shape(tmp.path()).unwrap(),
        Some(LockShardLevels::FLAT)
    );

    save(
        &lock,
        tmp.path(),
        crate::lock::LockShardLevels::new(2).unwrap(),
    )
    .unwrap();
    assert_eq!(
        on_disk_shape(tmp.path()).unwrap(),
        Some(crate::lock::LockShardLevels::new(2).unwrap())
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
        Some(crate::lock::LockShardLevels::new(3).unwrap())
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
#[cfg(unix)]
fn complete_save_only_rewrites_the_shard_file_whose_entries_changed() {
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
    save(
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
        if rel == removed_shard.to_string() {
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
        if rel == src_shard.to_string() && src_still_has_rows {
            assert_ne!(inodes_before[&rel], ino_after);
        } else if rel == dst_shard.to_string() {
            assert!(
                inodes_before.get(&rel).is_none_or(|ino| *ino != ino_after),
                "destination shard should be new or rewritten"
            );
        } else {
            assert_eq!(inodes_before[&rel], ino_after);
        }
    }
    if !src_still_has_rows {
        assert!(!tmp.path().join(src_shard.to_string()).exists());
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
    let on_disk = std::fs::read_to_string(tmp.path().join(shard_id.to_string())).unwrap();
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

    let file_path = tmp.path().join(shard_id.to_string());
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
    let canonical = shard_id.to_string();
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
            std::fs::read_to_string(tmp.path().join(shard.shard_id.to_string())).unwrap(),
            render_entries(&rows_by_shard[&shard.shard_id])
        );
    }
}

/// Publication always assigns each path to exactly one shard (by
/// hash), so this can only happen with hand-edited/corrupted shard
/// files -- but loading must still fail closed instead of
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

    // A path belongs in one shard, so at least one of its rows is misplaced.
    let err = load(tmp.path()).unwrap_err();
    let msg = format!("{err:#}");
    assert!(
        msg.contains("shared.bin") && msg.contains("belongs in"),
        "expected a shard-placement error, got: {msg}"
    );
}

/// Publication always writes a path's row into the shard
/// `LockShardId::for_path` predicts for it -- but loading must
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
    assert_ne!(actual_shard.to_string(), "gat.lock/00.tsv");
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
fn separated_path_lengths_skip_the_merge() {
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
    LiveLockOids::at(tmp.path())
        .visit(|oid| ids.push(oid))
        .unwrap();
    ids.sort_unstable();
    assert_eq!(ids, [lock.entries[0].oid, lock.entries[1].oid]);
    assert_eq!(merge_head_comparisons(), before);
}

/// A prior record that matches the target identity and the file's stat needs
/// neither a read nor a write.
#[test]
fn matching_prior_reuses_its_proof_without_reading() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("shard");
    std::fs::write(&path, b"same").unwrap();
    let identity = crate::lock::hash_shard_bytes(b"same");
    let proof = crate::file_state::observe_regular_file_no_follow(&path).unwrap();

    let (reads, _guard) = count_reads(&path);
    let published = publish_unless_unchanged(&path, "same", Some((identity, proof))).unwrap();

    assert_eq!(reads.load(Ordering::SeqCst), 0);
    assert_eq!(published.identity, identity);
    assert_eq!(published.proof, proof);
}

/// A matching proof with another identity already establishes that the
/// content differs, so a same-size replacement is written without a read.
#[test]
fn matching_proof_of_other_content_writes_without_reading() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("shard");
    std::fs::write(&path, b"old!").unwrap();
    let identity = crate::lock::hash_shard_bytes(b"old!");
    let proof = crate::file_state::observe_regular_file_no_follow(&path).unwrap();

    let (reads, _guard) = count_reads(&path);
    publish_unless_unchanged(&path, "new!", Some((identity, proof))).unwrap();

    assert_eq!(reads.load(Ordering::SeqCst), 0);
    assert_eq!(std::fs::read(&path).unwrap(), b"new!");
}

/// Without a usable prior, equal content is confirmed by one read and kept.
#[test]
#[cfg(unix)]
fn unchanged_content_without_a_prior_is_read_once_and_kept() {
    use std::os::unix::fs::MetadataExt;

    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("shard");
    std::fs::write(&path, b"same").unwrap();
    let inode = std::fs::metadata(&path).unwrap().ino();

    let (reads, _guard) = count_reads(&path);
    let published = publish_unless_unchanged(&path, "same", None).unwrap();

    assert_eq!(reads.load(Ordering::SeqCst), 1);
    assert_eq!(std::fs::metadata(&path).unwrap().ino(), inode);
    assert_eq!(
        Some(published.proof),
        crate::file_state::observe_regular_file_no_follow(&path)
    );
}

/// A different size or a missing file proves inequality without a read.
#[test]
fn size_mismatch_or_missing_file_writes_without_reading() {
    for existing in [None, Some(&b"short"[..])] {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("shard");
        if let Some(bytes) = existing {
            std::fs::write(&path, bytes).unwrap();
        }
        let (reads, _guard) = count_reads(&path);
        publish_unless_unchanged(&path, "a longer replacement", None).unwrap();
        assert_eq!(reads.load(Ordering::SeqCst), 0);
        assert_eq!(std::fs::read(&path).unwrap(), b"a longer replacement");
    }
}

/// Two paths in different shards, with the ids and complete rows of a sparse
/// publication that moves the first path to the second. The source shard comes
/// first in publication order.
fn cross_shard_move(
    levels: LockShardLevels,
) -> (Lock, [LockShardId; 2], BTreeMap<LockShardId, Vec<Entry>>) {
    let source = entry("source.bin", &"ab".repeat(32));
    let from = LockShardId::for_path(&source.path, levels);
    let (destination, to) = (0..4096)
        .map(|i| entry(&format!("destination-{i}.bin"), &"ab".repeat(32)))
        .map(|row| (LockShardId::for_path(&row.path, levels), row))
        .find(|(id, _)| *id > from)
        .map(|(id, row)| (row, id))
        .unwrap();
    let lock = Lock {
        entries: vec![source],
    };
    (lock, [from, to], BTreeMap::from([(to, vec![destination])]))
}

#[test]
fn failed_sparse_publication_keeps_the_source_of_a_moved_row() {
    let levels = LockShardLevels::new(1).unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let (lock, [from, to], rows) = cross_shard_move(levels);
    save(&lock, tmp.path(), levels).unwrap();
    std::fs::create_dir(tmp.path().join(to.to_string())).unwrap();

    let touched = BTreeSet::from([from, to]);
    let repo = layout(tmp.path());
    assert!(save_sparse_shards(&repo, &touched, &rows, &BTreeMap::new()).is_err());
    assert_eq!(load(tmp.path()).unwrap(), lock);
}

/// Staging every shard before publishing any keeps a source shard that still
/// holds other rows intact as well.
#[test]
fn failed_staging_leaves_every_touched_shard_unchanged() {
    let levels = LockShardLevels::new(1).unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let (mut lock, [from, to], mut rows) = cross_shard_move(levels);
    let sibling = (0..4096)
        .map(|i| entry(&format!("sibling-{i}.bin"), &"cd".repeat(32)))
        .find(|row| LockShardId::for_path(&row.path, levels) == from)
        .unwrap();
    lock.entries.push(sibling.clone());
    save(&lock, tmp.path(), levels).unwrap();
    rows.insert(from, vec![sibling]);
    std::fs::create_dir(tmp.path().join(to.to_string())).unwrap();

    let touched = BTreeSet::from([from, to]);
    assert!(save_sparse_shards_with_threads(tmp.path(), &touched, &rows, 1).is_err());
    assert_eq!(load_sorted(tmp.path()).entries.len(), 2);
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
    let [shard] = <[_; 1]>::try_from(evidence).ok().unwrap();
    let bytes = std::fs::read(temp.path().join("gat.lock")).unwrap();
    assert_eq!(shard.shard_id(), LockShardId::flat());
    assert_eq!(shard.identity(), super::super::hash_shard_bytes(&bytes));
    let rows: Vec<_> = shard.entries.rows().collect();
    let entry = &replacement.entries[0];
    assert_eq!(rows, [(entry.path.as_borrowed(), entry.oid)]);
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
        evidence.len(),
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
    let (reads, guard) = count_reads(&path);
    let resolution =
        crate::lock::resolve_shard_identity(&path, Some((identity, Some(proof)))).unwrap();
    assert_eq!(reads.load(Ordering::SeqCst), 0);
    drop(guard);
    match resolution {
        crate::lock::ShardIdentityResolution::StatOnly {
            identity: resolved_identity,
        } => assert_eq!(resolved_identity, identity),
        crate::lock::ShardIdentityResolution::Coherent { .. } => {
            panic!("expected a stat-only hit, not a coherent read")
        }
    }

    // Write side: the same prior must reuse the same proof without a read
    // or a rewrite.
    let (reads, _guard) = count_reads(&path);
    let published = publish_unless_unchanged(&path, &rendered, Some((identity, proof))).unwrap();
    assert_eq!(reads.load(Ordering::SeqCst), 0);
    assert_eq!(published.identity, identity);
    assert_eq!(published.proof, proof);
}

/// The accepted metadata-preserving-rewrite limitation applies
/// identically on both sides of the shared
/// [`crate::file_state::StatProof`] trust contract. When a shard's
/// bytes are rewritten in a way that happens to preserve the exact
/// persisted `(size, mtime_secs, mtime_nanos)`, both
/// [`super::resolve_shard_identity`] (read side) and
/// [`stage_rendered_shard`] (write side, via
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
    let (reads, guard) = count_reads(&path);
    let resolution =
        crate::lock::resolve_shard_identity(&path, Some((identity, Some(proof)))).unwrap();
    assert_eq!(reads.load(Ordering::SeqCst), 0);
    drop(guard);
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
    let evidence = publish_unless_unchanged(&path, "aaaa", Some((identity, proof))).unwrap();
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
fn publication_falls_back_to_the_filesystem_when_the_prior_proof_is_genuinely_stale() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("shard");
    std::fs::write(&path, b"aaaa").unwrap();
    let stale_identity = crate::lock::hash_shard_bytes(b"aaaa");
    let stale_proof = crate::file_state::observe_regular_file_no_follow(&path).unwrap();

    // A genuine, later, independent write -- size differs, so the
    // stale proof can never match regardless of mtime resolution.
    std::fs::write(&path, b"a different length of content entirely").unwrap();

    let evidence = publish_unless_unchanged(
        &path,
        "brand new target content",
        Some((stale_identity, stale_proof)),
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

    assert_symlink_rejected(save(&lock, tmp.path(), levels));
    assert_eq!(std::fs::read(&victim).unwrap(), b"outside the repository");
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
    let tmp = tempfile::tempdir().unwrap();
    let external = tempfile::tempdir().unwrap();
    let (victim, _, kept_shard) =
        depth_two_tree_with_symlinked_fan_out(tmp.path(), external.path());
    let kept_before = std::fs::read(&kept_shard).unwrap();
    let mut lock = Lock::default();
    insert(&mut lock, "kept.bin", "b".repeat(64));
    insert(&mut lock, &victim, "c".repeat(64));

    assert_symlink_rejected(save(&lock, tmp.path(), levels));
    assert_eq!(std::fs::read_dir(external.path()).unwrap().count(), 0);
    assert_eq!(std::fs::read(&kept_shard).unwrap(), kept_before);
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
    let tmp = tempfile::tempdir().unwrap();
    let external = tempfile::tempdir().unwrap();
    let link = tmp.path().join("gat.lock");
    std::os::unix::fs::symlink(external.path(), &link).unwrap();
    let rows = [entry("a.bin", &"a".repeat(64))];
    assert_symlink_rejected(publish_flat(&layout(tmp.path()), &rows));
    assert!(std::fs::symlink_metadata(&link).unwrap().is_symlink());
    assert!(external.path().is_dir());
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
