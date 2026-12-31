use super::layout::{ObjectFanout, parse_fanout_segment};
use super::object::object_namespace_dir;
use super::proof::CacheState;
use crate::local_directory::{remove_dir_if_empty, remove_file_if_present};
use gat_core::oid::Oid;
use rayon::prelude::*;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

const PROOF_REMOVAL_BATCH: usize = 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CacheSweepDecision {
    Keep,
    Delete,
    Uncertain,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CacheSweepStats {
    pub deleted: usize,
    pub uncertain: usize,
}

#[derive(Debug, thiserror::Error)]
#[error("could not {operation} `{}`", path.display())]
pub struct CacheEnumerationError {
    operation: &'static str,
    path: PathBuf,
    source: std::io::Error,
}

impl CacheEnumerationError {
    fn io(operation: &'static str, path: impl Into<PathBuf>, source: std::io::Error) -> Self {
        Self {
            operation,
            path: path.into(),
            source,
        }
    }

    #[must_use]
    pub fn io_kind(&self) -> std::io::ErrorKind {
        self.source.kind()
    }
}

fn directory_entries(dir: &Path) -> Result<Vec<std::fs::DirEntry>, CacheEnumerationError> {
    // Complete each directory listing before mutating its entries. This also
    // avoids depending on directory-iterator behavior during deletion.
    match std::fs::read_dir(dir) {
        Ok(entries) => collect_entries(dir, entries),
        // Another process can remove a directory listed in its parent.
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(source) => Err(CacheEnumerationError::io("read", dir, source)),
    }
}

fn collect_entries(
    dir: &Path,
    entries: std::fs::ReadDir,
) -> Result<Vec<std::fs::DirEntry>, CacheEnumerationError> {
    entries
        .collect::<std::io::Result<Vec<_>>>()
        .map_err(|source| CacheEnumerationError::io("read", dir, source))
}

/// Enumerate the typed local object namespace in unspecified order and optionally
/// delete objects selected by the caller. Physical fan-out paths, malformed
/// leaves, directory cleanup, and proof-row removal remain internal.
pub(crate) fn sweep_objects<E: Send>(
    root: &super::root::CacheRootInner,
    dry_run: bool,
    decide: impl Fn(Oid) -> Result<CacheSweepDecision, E> + Sync,
) -> Result<Result<CacheSweepStats, E>, CacheEnumerationError> {
    let objects_dir = &root.objects_dir;
    let namespace = object_namespace_dir(objects_dir);
    let Some(entries) = crate::local_directory::read_directory_if_present(&namespace)
        .map_err(|source| CacheEnumerationError::io("read", &namespace, source))?
    else {
        return Ok(Ok(CacheSweepStats::default()));
    };
    let entries = collect_entries(&namespace, entries)?;
    let sweep = Sweep {
        root,
        dry_run,
        removals: Mutex::new(None),
        #[cfg(any(test, feature = "test-support"))]
        remove_dir_attempts: test_support::remove_dir_counter(),
    };
    // First-level fan-out directories are disjoint. Join every traversal before
    // flushing proofs, including successes from groups whose peers failed.
    let results: Vec<_> = entries
        .into_par_iter()
        .map(|entry| sweep_entry(&sweep, entry, &decide))
        .collect();
    sweep.flush();
    let mut stats = CacheSweepStats::default();
    for result in results {
        match result? {
            Ok(part) => {
                stats.deleted += part.deleted;
                stats.uncertain += part.uncertain;
            }
            Err(error) => return Ok(Err(error)),
        }
    }
    Ok(Ok(stats))
}

struct Sweep<'root> {
    root: &'root super::root::CacheRootInner,
    dry_run: bool,
    removals: Mutex<Option<ProofRemovals>>,
    #[cfg(any(test, feature = "test-support"))]
    remove_dir_attempts: std::sync::Arc<std::sync::atomic::AtomicUsize>,
}

impl Sweep<'_> {
    fn remove(&self, path: &Path, oid: Oid) -> Result<bool, CacheEnumerationError> {
        {
            // Prepare storage before unlinking anything. Keep read-only sweeps
            // free of a proof connection; initialize at the first deletion.
            let mut removals = self.removals.lock().expect("proof writer did not panic");
            if removals.is_none() {
                *removals = Some(ProofRemovals::new(self.root)?);
            }
        }
        let removed = remove_file_if_present(path)
            .map_err(|source| CacheEnumerationError::io("remove", path, source))?;
        self.removals
            .lock()
            .expect("proof writer did not panic")
            .as_mut()
            .expect("proof storage was prepared before deletion")
            .record(oid);
        Ok(removed)
    }

    #[cfg_attr(
        not(any(test, feature = "test-support")),
        allow(
            clippy::unused_self,
            reason = "Only the test counter lives in the sweep"
        )
    )]
    fn remove_dir_if_empty(&self, dir: &Path) -> Result<(), CacheEnumerationError> {
        #[cfg(any(test, feature = "test-support"))]
        self.remove_dir_attempts
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        remove_dir_if_empty(dir)
            .map(drop)
            .map_err(|source| CacheEnumerationError::io("remove", dir, source))
    }

    fn flush(self) {
        if let Some(mut removals) = self
            .removals
            .into_inner()
            .expect("proof writer did not panic")
        {
            removals.flush();
        }
    }
}

fn sweep_entry<E>(
    sweep: &Sweep<'_>,
    l1: std::fs::DirEntry,
    decide: &impl Fn(Oid) -> Result<CacheSweepDecision, E>,
) -> Result<Result<CacheSweepStats, E>, CacheEnumerationError> {
    let dry_run = sweep.dry_run;
    let mut stats = CacheSweepStats::default();

    let l1_name = l1.file_name();
    let Some(first) = l1_name.to_str().and_then(parse_fanout_segment) else {
        return Ok(Ok(stats));
    };
    let l1_path = l1.path();
    if !l1
        .file_type()
        .map_err(|source| CacheEnumerationError::io("stat", &l1_path, source))?
        .is_dir()
    {
        return Ok(Ok(stats));
    }
    let mut l1_nonempty = false;
    for l2 in directory_entries(&l1_path)? {
        let l2_name = l2.file_name();
        let Some(second) = l2_name.to_str().and_then(parse_fanout_segment) else {
            l1_nonempty = true;
            continue;
        };
        let l2_path = l2.path();
        if !l2
            .file_type()
            .map_err(|source| CacheEnumerationError::io("stat", &l2_path, source))?
            .is_dir()
        {
            l1_nonempty = true;
            continue;
        }
        let fanout = ObjectFanout::new(first, second);
        let mut l2_nonempty = false;
        for leaf in directory_entries(&l2_path)? {
            let name = leaf.file_name();
            let Some(oid) = name.to_str().and_then(|name| fanout.parse_leaf(name)) else {
                l2_nonempty = true;
                continue;
            };
            let decision = match decide(oid) {
                Ok(decision) => decision,
                Err(error) => return Ok(Err(error)),
            };
            match decision {
                CacheSweepDecision::Keep => l2_nonempty = true,
                CacheSweepDecision::Uncertain => {
                    stats.uncertain += 1;
                    l2_nonempty = true;
                }
                CacheSweepDecision::Delete => {
                    if dry_run {
                        stats.deleted += 1;
                        l2_nonempty = true;
                    } else if sweep.remove(&leaf.path(), oid)? {
                        stats.deleted += 1;
                    }
                }
            }
        }
        if !dry_run {
            if l2_nonempty {
                l1_nonempty = true;
            } else {
                sweep.remove_dir_if_empty(&l2_path)?;
            }
        }
    }
    if !dry_run && !l1_nonempty {
        sweep.remove_dir_if_empty(&l1_path)?;
    }
    Ok(Ok(stats))
}

/// An active deletion batch always owns both its proof connection and buffer.
/// A leftover proof is harmless, because verification checks that the object
/// exists before consulting it. Failing to remove one must not end the sweep.
struct ProofRemovals {
    state: CacheState,
    pending: Vec<Oid>,
}

impl ProofRemovals {
    fn new(root: &super::root::CacheRootInner) -> Result<Self, CacheEnumerationError> {
        let directory = root
            .prepare_directory()
            .map_err(|error| CacheEnumerationError::io("prepare", error.path, error.source))?;
        let state = if CacheState::exists(directory.path()) {
            CacheState::open_prepared(&directory)
        } else {
            CacheState::disabled()
        };
        Ok(Self {
            state,
            pending: Vec::with_capacity(PROOF_REMOVAL_BATCH),
        })
    }

    fn record(&mut self, oid: Oid) {
        self.pending.push(oid);
        if self.pending.len() >= PROOF_REMOVAL_BATCH {
            self.flush();
        }
    }

    fn flush(&mut self) {
        if self.state.remove_many(&self.pending).is_err() {
            // A busy database would delay every later batch by its timeout.
            self.state = CacheState::disabled();
        }
        self.pending.clear();
    }
}

#[cfg(any(test, feature = "test-support"))]
pub mod test_support {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    thread_local! {
        static REMOVE_DIR_ATTEMPT_COUNT: Arc<AtomicUsize> = Arc::new(AtomicUsize::new(0));
    }

    pub fn reset_remove_dir_attempt_count() {
        REMOVE_DIR_ATTEMPT_COUNT.with(|count| count.store(0, Ordering::Relaxed));
    }

    #[must_use]
    pub fn remove_dir_attempt_count() -> usize {
        REMOVE_DIR_ATTEMPT_COUNT.with(|count| count.load(Ordering::Relaxed))
    }

    pub(super) fn remove_dir_counter() -> Arc<AtomicUsize> {
        REMOVE_DIR_ATTEMPT_COUNT.with(Arc::clone)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cache::object::{cache_path_oid, has_object_oid, ingest, object_namespace_dir};
    use crate::cache::{cache_has_proof_for_test, seed_cache_proof_for_test};
    use crate::file_state;

    #[test]
    fn missing_namespace_is_empty() {
        let temp = tempfile::tempdir().unwrap();
        let root = super::super::root::CacheRootInner::new(temp.path().to_path_buf(), None);
        assert_eq!(
            sweep_objects::<std::convert::Infallible>(&root, true, |_| panic!(
                "missing namespace has no objects"
            ))
            .unwrap()
            .unwrap(),
            CacheSweepStats::default()
        );
    }

    #[cfg(unix)]
    #[test]
    fn namespace_inspection_errors_are_not_an_empty_cache() {
        let temp = tempfile::tempdir().unwrap();
        let root = super::super::root::CacheRootInner::new(temp.path().to_path_buf(), None);
        std::os::unix::fs::symlink("blake3", temp.path().join("blake3")).unwrap();
        assert!(matches!(
            sweep_objects::<std::convert::Infallible>(&root, true, |_| Ok(
                CacheSweepDecision::Keep
            )),
            Err(CacheEnumerationError { .. })
        ));
    }

    #[cfg(unix)]
    #[test]
    fn sweep_rejects_namespace_symlinks_before_visiting_external_objects() {
        let temp = tempfile::tempdir().unwrap();
        let external = tempfile::tempdir().unwrap();
        let oid = ingest(external.path(), std::io::Cursor::new(b"external payload"))
            .unwrap()
            .oid;
        let namespace = object_namespace_dir(temp.path());
        std::os::unix::fs::symlink(object_namespace_dir(external.path()), &namespace).unwrap();
        let root = super::super::root::CacheRootInner::new(temp.path().to_path_buf(), None);
        for dry_run in [true, false] {
            let result = sweep_objects::<std::convert::Infallible>(&root, dry_run, |_| {
                panic!("symlinked namespace must never reach the deletion policy")
            });
            assert!(
                matches!(result, Err(CacheEnumerationError { source, .. }) if source.kind() == std::io::ErrorKind::InvalidData)
            );
            assert_eq!(
                std::fs::read(cache_path_oid(external.path(), &oid)).unwrap(),
                b"external payload"
            );
            assert!(std::fs::symlink_metadata(&namespace).unwrap().is_symlink());
        }
    }

    #[test]
    fn invalid_fanout_directories_are_preserved_without_traversal_or_cleanup() {
        let temp = tempfile::tempdir().unwrap();
        let namespace = object_namespace_dir(temp.path());
        for path in ["not-fanout/aa", "aa/not-fanout"] {
            std::fs::create_dir_all(namespace.join(path)).unwrap();
        }
        let root = super::super::root::CacheRootInner::new(temp.path().to_path_buf(), None);
        test_support::reset_remove_dir_attempt_count();
        let stats = sweep_objects::<std::convert::Infallible>(&root, false, |_| {
            panic!("no canonical objects")
        })
        .unwrap()
        .unwrap();
        assert_eq!(stats, CacheSweepStats::default());
        assert_eq!(test_support::remove_dir_attempt_count(), 0);
        assert!(namespace.join("not-fanout/aa").is_dir());
        assert!(namespace.join("aa/not-fanout").is_dir());
    }

    #[test]
    fn sweep_removes_only_deleted_objects_and_empty_fanout_directories() {
        let temp = tempfile::tempdir().unwrap();
        let root = super::super::root::CacheRootInner::new(temp.path().to_path_buf(), None);
        let kept = ingest(temp.path(), std::io::Cursor::new(b"kept"))
            .unwrap()
            .oid;
        let deleted = ingest(temp.path(), std::io::Cursor::new(b"deleted"))
            .unwrap()
            .oid;
        let deleted_path = cache_path_oid(temp.path(), &deleted);
        let l2 = deleted_path.parent().unwrap().to_path_buf();
        let l1 = l2.parent().unwrap().to_path_buf();
        test_support::reset_remove_dir_attempt_count();

        let stats = sweep_objects::<std::convert::Infallible>(&root, false, |oid| {
            Ok(if oid == kept {
                CacheSweepDecision::Keep
            } else {
                CacheSweepDecision::Delete
            })
        })
        .unwrap()
        .unwrap();

        assert_eq!(stats.deleted, 1);
        assert!(has_object_oid(temp.path(), &kept));
        assert!(!has_object_oid(temp.path(), &deleted));
        assert!(!l2.exists());
        assert!(!l1.exists());
        assert_eq!(test_support::remove_dir_attempt_count(), 2);
    }

    #[test]
    fn keep_only_and_dry_run_sweeps_attempt_no_directory_cleanup() {
        let temp = tempfile::tempdir().unwrap();
        let root = super::super::root::CacheRootInner::new(temp.path().to_path_buf(), None);
        ingest(temp.path(), std::io::Cursor::new(b"kept")).unwrap();
        test_support::reset_remove_dir_attempt_count();
        sweep_objects::<std::convert::Infallible>(&root, false, |_| Ok(CacheSweepDecision::Keep))
            .unwrap()
            .unwrap();
        assert_eq!(test_support::remove_dir_attempt_count(), 0);

        sweep_objects::<std::convert::Infallible>(&root, true, |_| Ok(CacheSweepDecision::Delete))
            .unwrap()
            .unwrap();
        assert_eq!(test_support::remove_dir_attempt_count(), 0);
    }

    #[test]
    fn malformed_fanout_leaf_is_ignored() {
        let temp = tempfile::tempdir().unwrap();
        let root = super::super::root::CacheRootInner::new(temp.path().to_path_buf(), None);
        let kept = ingest(temp.path(), std::io::Cursor::new(b"kept"))
            .unwrap()
            .oid;
        let malformed_dir = object_namespace_dir(temp.path()).join("00").join("00");
        std::fs::create_dir_all(&malformed_dir).unwrap();
        let malformed = malformed_dir.join("ff".repeat(32));
        std::fs::write(&malformed, b"not a real object").unwrap();
        let visited = Mutex::new(Vec::new());

        sweep_objects::<std::convert::Infallible>(&root, false, |oid| {
            visited.lock().unwrap().push(oid);
            Ok(CacheSweepDecision::Keep)
        })
        .unwrap()
        .unwrap();

        assert_eq!(visited.into_inner().unwrap(), vec![kept]);
        assert!(malformed.is_file());
        assert!(has_object_oid(temp.path(), &kept));
    }

    #[test]
    fn interrupted_sweeps_flush_proofs_for_confirmed_deletions() {
        for decision_failure in [false, true] {
            let temp = tempfile::tempdir().unwrap();
            let root = super::super::root::CacheRootInner::new(temp.path().to_path_buf(), None);
            let mut objects = Vec::new();
            for bytes in [b"first".as_slice(), b"second".as_slice()] {
                let oid = ingest(temp.path(), std::io::Cursor::new(bytes))
                    .unwrap()
                    .oid;
                let proof =
                    file_state::observe_regular_file_no_follow(&cache_path_oid(temp.path(), &oid))
                        .unwrap();
                seed_cache_proof_for_test(temp.path(), &oid, &proof);
                objects.push(oid);
            }
            let deleted = Mutex::new(None);
            let result = sweep_objects(&root, false, |oid| {
                let mut deleted = deleted.lock().unwrap();
                if deleted.is_none() {
                    *deleted = Some(oid);
                } else if decision_failure {
                    return Err("decision failed");
                } else {
                    // Fail the second unlink deterministically, regardless of
                    // directory enumeration order or process permissions.
                    let path = cache_path_oid(temp.path(), &oid);
                    std::fs::remove_file(&path).unwrap();
                    std::fs::create_dir(&path).unwrap();
                }
                Ok(CacheSweepDecision::Delete)
            });
            if decision_failure {
                assert_eq!(result.unwrap(), Err("decision failed"));
            } else {
                assert!(matches!(
                    result,
                    Err(CacheEnumerationError {
                        operation: "remove",
                        ..
                    })
                ));
            }
            let deleted = deleted.into_inner().unwrap().unwrap();
            assert!(!cache_path_oid(temp.path(), &deleted).exists());
            for oid in objects {
                assert_eq!(cache_has_proof_for_test(temp.path(), &oid), oid != deleted);
            }
        }
    }

    #[test]
    fn parallel_directory_failures_join_successful_deletions_before_proof_cleanup() {
        let temp = tempfile::tempdir().unwrap();
        let root = super::super::root::CacheRootInner::new(temp.path().to_path_buf(), None);
        let mut objects = Vec::new();
        for bytes in [b"first".as_slice(), b"second", b"third", b"fourth"] {
            let oid = ingest(temp.path(), std::io::Cursor::new(bytes))
                .unwrap()
                .oid;
            let proof =
                file_state::observe_regular_file_no_follow(&cache_path_oid(temp.path(), &oid))
                    .unwrap();
            seed_cache_proof_for_test(temp.path(), &oid, &proof);
            objects.push(oid);
        }
        assert_eq!(
            objects
                .iter()
                .map(|oid| oid.as_bytes()[0])
                .collect::<std::collections::HashSet<_>>()
                .len(),
            objects.len(),
            "the fixture must occupy independent first-level directories"
        );
        let barrier = std::sync::Barrier::new(objects.len());
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(objects.len())
            .build()
            .unwrap();
        let failed = objects[0];
        let result = pool.install(|| {
            sweep_objects(&root, false, |oid| {
                barrier.wait();
                if oid == failed {
                    Err("decision failed")
                } else {
                    Ok(CacheSweepDecision::Delete)
                }
            })
        });
        assert_eq!(result.unwrap(), Err("decision failed"));
        for oid in objects {
            assert_eq!(has_object_oid(temp.path(), &oid), oid == failed);
            assert_eq!(cache_has_proof_for_test(temp.path(), &oid), oid == failed);
        }
    }

    #[test]
    fn sweep_removes_deleted_proofs_and_preserves_kept_proofs() {
        let temp = tempfile::tempdir().unwrap();
        let root = super::super::root::CacheRootInner::new(temp.path().to_path_buf(), None);
        let kept = ingest(temp.path(), std::io::Cursor::new(b"kept"))
            .unwrap()
            .oid;
        let deleted = ingest(temp.path(), std::io::Cursor::new(b"deleted"))
            .unwrap()
            .oid;
        for oid in [kept, deleted] {
            let proof =
                file_state::observe_regular_file_no_follow(&cache_path_oid(temp.path(), &oid))
                    .unwrap();
            seed_cache_proof_for_test(temp.path(), &oid, &proof);
        }

        sweep_objects::<std::convert::Infallible>(&root, false, |oid| {
            Ok(if oid == kept {
                CacheSweepDecision::Keep
            } else {
                CacheSweepDecision::Delete
            })
        })
        .unwrap()
        .unwrap();

        assert!(cache_has_proof_for_test(temp.path(), &kept));
        assert!(!cache_has_proof_for_test(temp.path(), &deleted));
    }

    #[test]
    fn an_object_or_directory_removed_by_another_process_counts_as_swept() {
        for remove_parents in [false, true] {
            let temp = tempfile::tempdir().unwrap();
            let root = super::super::root::CacheRootInner::new(temp.path().to_path_buf(), None);
            let mut objects = Vec::new();
            for bytes in [b"first".as_slice(), b"second"] {
                objects.push(ingest(temp.path(), bytes).unwrap().oid);
            }
            let lost = objects[0];
            let stats = sweep_objects::<std::convert::Infallible>(&root, false, |oid| {
                if oid == lost {
                    let path = cache_path_oid(temp.path(), &oid);
                    if remove_parents {
                        let first_level = path.parent().unwrap().parent().unwrap();
                        std::fs::remove_dir_all(first_level).unwrap();
                    } else {
                        std::fs::remove_file(path).unwrap();
                    }
                }
                Ok(CacheSweepDecision::Delete)
            })
            .unwrap()
            .unwrap();
            assert_eq!(stats.deleted, 1, "only this sweep's deletions count");
            assert!(objects.iter().all(|oid| !has_object_oid(temp.path(), oid)));
        }
    }

    #[test]
    fn a_failing_proof_database_does_not_stop_the_sweep() {
        let temp = tempfile::tempdir().unwrap();
        let root = super::super::root::CacheRootInner::new(temp.path().to_path_buf(), None);
        let oid = ingest(temp.path(), &b"deleted"[..]).unwrap().oid;
        CacheState::open_for_test(temp.path()).break_for_test();
        let stats = sweep_objects::<std::convert::Infallible>(&root, false, |_| {
            Ok(CacheSweepDecision::Delete)
        })
        .unwrap()
        .unwrap();
        assert_eq!(stats.deleted, 1);
        assert!(!has_object_oid(temp.path(), &oid));
    }

    /// A directory at the database path makes the proof store unopenable
    /// for every user and platform, so `SQLite` never touches the sidecars
    /// and only the sweep itself could remove them.
    #[test]
    fn sweep_ignores_database_sidecars_outside_the_object_namespace() {
        let temp = tempfile::tempdir().unwrap();
        let root = super::super::root::CacheRootInner::new(temp.path().to_path_buf(), None);
        let deleted = ingest(temp.path(), std::io::Cursor::new(b"deleted"))
            .unwrap()
            .oid;
        let database = temp.path().join("cache.sqlite3");
        std::fs::remove_file(&database).unwrap();
        std::fs::create_dir(&database).unwrap();
        for name in ["cache.sqlite3-wal", "cache.sqlite3-shm"] {
            std::fs::write(temp.path().join(name), format!("sentinel:{name}")).unwrap();
        }

        sweep_objects::<std::convert::Infallible>(&root, false, |_| Ok(CacheSweepDecision::Delete))
            .unwrap()
            .unwrap();

        assert!(!has_object_oid(temp.path(), &deleted));
        assert!(database.is_dir());
        for name in ["cache.sqlite3-wal", "cache.sqlite3-shm"] {
            assert_eq!(
                std::fs::read_to_string(temp.path().join(name)).unwrap(),
                format!("sentinel:{name}")
            );
        }
    }

    #[test]
    fn deletion_helpers_accept_what_another_process_already_changed() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("dir");
        let file = dir.join("file");
        std::fs::create_dir(&dir).unwrap();
        std::fs::write(&file, b"").unwrap();
        remove_dir_if_empty(&dir).unwrap();
        assert!(remove_file_if_present(&file).unwrap());
        assert!(!remove_file_if_present(&file).unwrap());
        remove_dir_if_empty(&dir).unwrap();
        remove_dir_if_empty(&dir).unwrap();
        assert!(!dir.exists());
    }
}
