//! One add window. Workers inspect and stage files without database access.
//! The coordinator retires contradicted stats and publishes in byte-limited
//! batches. Object claims and verification results span the entire window.

use super::{
    DesiredStateSession, MaterializationPreparationError as Error, Preparation,
    PreparedMaterialization,
};
use crate::cache::client::{CacheReuse, RecoveryHistory, ReuseChecks};
use crate::cache::object::{LocalPublication, LocalPublications, Staging};
use crate::cache::{CacheClient, CacheWriter, IngestStrategy};
use crate::state::materialized::ReuseCandidate;
use crate::worktree::{self, DisprovedStats, FileIdentity, FileReuse, WorktreeMutationError};
use gat_core::lexical_path::GatPath;
use gat_core::lock::Entry;
use gat_core::oid::Oid;
use gat_core::progress::ProgressHandle;
use rayon::prelude::*;
use std::collections::{HashMap, VecDeque};
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};

const STAGED_BYTES: usize = 128 * 1024 * 1024;

struct AddBatch<'a, S> {
    root: &'a Path,
    candidates: HashMap<GatPath, ReuseCandidate>,
    objects: ReuseChecks<'a>,
    writer: CacheWriter,
    strategy: S,
    disproved: DisprovedStats,
    checkpoint: bool,
    progress: &'a ProgressHandle,
    first_failure: AtomicUsize,
}

struct Ingest {
    path: GatPath,
    expected: Option<Oid>,
    prior: Option<FileIdentity>,
    staging: Staging,
}

enum Step {
    Prepared(PreparedMaterialization, Option<LocalPublication>),
    Deferred(Deferred),
}

#[derive(Default)]
struct AddResults {
    publications: LocalPublications,
    failure: Option<Error>,
}

struct Deferred {
    job: Ingest,
    charge: usize,
}

// A worker must never wait for the coordinator to publish other workers'
// results. Reserve before writing, using the size from the coherent read.
// One object larger than the budget can make progress on its own.
struct StagingWindow {
    limit: usize,
    remaining: AtomicUsize,
}

impl StagingWindow {
    const fn new(limit: usize) -> Self {
        Self {
            limit,
            remaining: AtomicUsize::new(limit),
        }
    }

    fn charge(&self, size: u64) -> usize {
        usize::try_from(size).unwrap_or(usize::MAX).min(self.limit)
    }

    fn admit(&self, size: u64) -> bool {
        let charge = self.charge(size);
        self.remaining
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |left| {
                left.checked_sub(charge)
            })
            .is_ok()
    }

    /// Only consider as many remaining writes as should fit in the
    /// next window. Admission checks the current size again when reading.
    fn resume<'a>(
        &self,
        pending: &'a mut VecDeque<(usize, Deferred)>,
    ) -> impl IndexedParallelIterator<Item = (usize, Ingest)> + use<'a> {
        let mut left = self.limit;
        let count = pending
            .iter()
            .take_while(|(_, file)| {
                let Some(next) = left.checked_sub(file.charge) else {
                    return false;
                };
                left = next;
                true
            })
            .count();
        pending
            .par_drain(..count)
            .map(|(index, file)| (index, file.job))
    }
}

impl DesiredStateSession<'_> {
    /// One set-based lookup. Reuse and ingestion share a work queue, so
    /// one slow verification cannot delay ingestion of unrelated files.
    pub fn prepare_materializations(
        &self,
        cache: &CacheClient,
        files: Vec<GatPath>,
        strategy: impl Fn(u64) -> Option<IngestStrategy> + Sync,
        progress: &ProgressHandle,
    ) -> Result<Vec<PreparedMaterialization>, Error> {
        self.prepare_with_limit(cache, files, strategy, progress, STAGED_BYTES)
    }

    fn prepare_with_limit(
        &self,
        cache: &CacheClient,
        files: Vec<GatPath>,
        strategy: impl Fn(u64) -> Option<IngestStrategy> + Sync,
        progress: &ProgressHandle,
        limit: usize,
    ) -> Result<Vec<PreparedMaterialization>, Error> {
        let candidates = self.store.reuse_candidates(&files)?;
        // Even a new path can supply an unselected replacement. Its
        // content ID becomes known only after the staging read.
        let checkpoint = self.replacements.required(|| self.store.has_dirty())?;
        let objects = cache.prepare_reuse(
            candidates
                .values()
                .map(|candidate| (candidate.oid, candidate.prior.map(|prior| prior.oid))),
        );
        let batch = AddBatch {
            root: self.layout.root_path(),
            candidates,
            objects,
            writer: cache.writer(),
            strategy,
            disproved: DisprovedStats::default(),
            checkpoint,
            progress,
            first_failure: AtomicUsize::new(usize::MAX),
        };
        let mut output = AddResults::default();
        let prepared = batch.run(self, files, &cache.published.borrow(), limit, &mut output);
        batch
            .objects
            .finish(cache, output.publications.into_receipts());
        prepared
    }
}

impl<S: Fn(u64) -> Option<IngestStrategy> + Sync> AddBatch<'_, S> {
    fn run(
        &self,
        session: &DesiredStateSession<'_>,
        files: Vec<GatPath>,
        history: &RecoveryHistory,
        limit: usize,
        output: &mut AddResults,
    ) -> Result<Vec<PreparedMaterialization>, Error> {
        let mut entries: Vec<_> = (0..files.len()).map(|_| None).collect();
        let mut pending = VecDeque::new();
        let mut first_pass = Some(files);
        loop {
            let window = StagingWindow::new(limit);
            let results = match first_pass.take() {
                Some(files) => self.process(files.into_par_iter().enumerate(), |path| {
                    self.prepare(path, history, &window)
                }),
                None => self.process(window.resume(&mut pending), |job| self.ingest(job, &window)),
            };
            let first_failure = self.first_failure.load(Ordering::Relaxed);
            for (index, result) in results.into_iter().flatten() {
                match result {
                    Ok(Step::Prepared(entry, publication)) => {
                        entries[index] = Some(entry);
                        output.publications.push(index, publication);
                    }
                    Ok(Step::Deferred(job)) => {
                        pending.push_back((index, job));
                    }
                    Err(error) if index == first_failure => {
                        output.failure = Some(error);
                    }
                    Err(_) => {}
                }
            }
            self.publish(session, output)?;
            if output.failure.is_some() {
                let cutoff = self.first_failure.load(Ordering::Relaxed);
                pending.retain(|(index, _)| *index < cutoff);
            }
            if pending.is_empty() {
                break;
            }
        }
        if let Some(error) = output.failure.take() {
            return Err(error);
        }
        let mut entries: Vec<_> = entries
            .into_iter()
            .map(|entry| entry.expect("all inputs prepared"))
            .collect();
        self.complete_shared(session, &mut entries, output)?;
        Ok(entries)
    }

    /// Deferred work keeps its original index. Only jobs that could
    /// precede the first failing path need to finish after an error.
    fn process<T: Send>(
        &self,
        work: impl IndexedParallelIterator<Item = (usize, T)>,
        prepare: impl Fn(T) -> Result<Step, Error> + Sync,
    ) -> Vec<Option<(usize, Result<Step, Error>)>> {
        work.map(|(index, input)| {
            if index > self.first_failure.load(Ordering::Relaxed) {
                return None;
            }
            let result = prepare(input);
            match result {
                Ok(Step::Prepared(..)) => self.progress.inc(1),
                Ok(Step::Deferred(_)) => {}
                Err(_) => {
                    self.first_failure.fetch_min(index, Ordering::Relaxed);
                }
            }
            Some((index, result))
        })
        .collect()
    }

    fn publish(
        &self,
        session: &DesiredStateSession<'_>,
        output: &mut AddResults,
    ) -> Result<(), Error> {
        // A concurrent sync can see cache objects before add publishes the
        // new lock. Retire contradicted proofs even if a later input failed.
        self.disproved
            .retire(session.layout)
            .map_err(WorktreeMutationError::from)?;
        if self.checkpoint {
            session
                .replacements
                .protect(self.root, output.publications.pending())
                .map_err(WorktreeMutationError::from)?;
        }
        output.publications.publish_pending(|index, error| {
            if index < self.first_failure.fetch_min(index, Ordering::Relaxed) {
                output.failure = Some(Error::Ingest(error.into()));
            }
        });
        Ok(())
    }

    fn prepare(
        &self,
        path: GatPath,
        history: &RecoveryHistory,
        window: &StagingWindow,
    ) -> Result<Step, Error> {
        let Some(&ReuseCandidate { oid, mut prior }) = self.candidates.get(&path) else {
            return self.ingest(
                Ingest {
                    path,
                    expected: None,
                    prior: None,
                    staging: Staging::Required,
                },
                window,
            );
        };

        // A previous window may have supplied the very object whose
        // absence would have forced this file to prove its bytes.
        let trusted = prior.filter(|prior| prior.oid != oid || !history.may_contain(&oid));
        let staging =
            match worktree::check_regular_file(self.root, &path, oid, trusted, &self.objects)? {
                FileReuse::Match(proof, reuse) => {
                    return Ok(Step::Prepared(
                        PreparedMaterialization::matched(Entry { path, oid }, proof, reuse),
                        None,
                    ));
                }
                FileReuse::Changed(actual, proof) => {
                    if self.disproved.record(prior, &path, actual, proof) {
                        prior = None;
                    }
                    Staging::Required
                }
                FileReuse::Ingest => Staging::Required,
                FileReuse::CheckStaged => Staging::Speculative,
            };
        self.ingest(
            Ingest {
                path,
                expected: Some(oid),
                prior,
                staging,
            },
            window,
        )
    }

    fn ingest(&self, mut job: Ingest, window: &StagingWindow) -> Result<Step, Error> {
        // A normal single-owner refill publishes immediately and only
        // needs the cache writer's concurrency limit. Reserve retained
        // bytes up front for known shared objects and pending replacements.
        let reserved = self.checkpoint
            || job
                .expected
                .is_some_and(|oid| self.objects.waits_for_validation(job.expected, oid));
        let staged = worktree::stage_file(
            self.root,
            &self.writer,
            &job.path,
            &self.strategy,
            job.staging,
            |size| !reserved || window.admit(size),
        )
        .map_err(Error::Ingest)?;
        let size = staged.proof.size;
        let later = |job| {
            Step::Deferred(Deferred {
                job,
                charge: window.charge(size),
            })
        };
        let Some(object) = staged.value else {
            return Ok(later(job));
        };
        let oid = object.oid();
        if self
            .disproved
            .record(job.prior, &job.path, oid, staged.proof)
        {
            job.prior = None;
        }
        // Only the digest can reveal a cross-path handoff. If this
        // window is full, discard the private bytes before claiming the
        // object and schedule a fresh coherent read in the next window.
        let defer = reserved
            || (job.expected != Some(oid) && self.objects.waits_for_validation(job.expected, oid));
        if defer && !reserved && !window.admit(size) {
            return Ok(later(job));
        }
        let Ingest {
            path,
            expected,
            staging,
            ..
        } = job;
        if matches!(staging, Staging::Speculative)
            && expected == Some(oid)
            && let Some(reuse) = self
                .objects
                .check(&oid)
                .map_err(WorktreeMutationError::from)?
        {
            return Ok(Step::Prepared(
                PreparedMaterialization::matched(Entry { path, oid }, staged.proof, reuse),
                None,
            ));
        }

        let publication = self
            .objects
            .prepare_once(object, defer)
            .map_err(|error| Error::Ingest(error.into()))?;
        let mut entry = PreparedMaterialization::new(Entry { path, oid }, Some(staged.proof));
        if expected == Some(oid) {
            entry.preparation = Preparation::Recached;
        }
        Ok(Step::Prepared(entry, publication))
    }

    /// The elected source may itself have changed. Keep its new bytes in
    /// the result and retry only the groups still missing a publisher.
    fn complete_shared(
        &self,
        session: &DesiredStateSession<'_>,
        entries: &mut [PreparedMaterialization],
        output: &mut AddResults,
    ) -> Result<(), Error> {
        for (index, sibling) in entries.iter_mut().enumerate() {
            if !matches!(sibling.preparation, Preparation::Shared) {
                continue;
            }
            let Entry { path, oid } = &sibling.entry;
            if self.objects.claimed(oid) {
                continue;
            }
            if matches!(
                self.objects
                    .check(oid)
                    .map_err(WorktreeMutationError::from)?,
                Some(CacheReuse::Existing)
            ) {
                sibling.preparation = Preparation::Reused;
                continue;
            }
            let job = Ingest {
                path: path.clone(),
                expected: Some(*oid),
                prior: self.candidates[path].prior,
                staging: Staging::Required,
            };
            match self.ingest(job, &StagingWindow::new(STAGED_BYTES)) {
                Ok(Step::Prepared(entry, publication)) => {
                    *sibling = entry;
                    output.publications.push(index, publication);
                }
                Ok(Step::Deferred(..)) => unreachable!("one file always fits an empty window"),
                Err(error) => output.failure = Some(error),
            }
            self.publish(session, output)?;
            if let Some(error) = output.failure.take() {
                return Err(error);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{RepositoryLayout, StateStore};
    use gat_core::lock::Lock;
    use gat_core::progress::{ActivityBackend, ProgressActivity, ProgressTask};
    use std::fs;
    use std::sync::Arc;
    use std::sync::atomic::AtomicU64;

    #[derive(Default)]
    struct Files(AtomicU64);

    impl ActivityBackend for Files {
        fn inc(&self, delta: u64) {
            self.0.fetch_add(delta, Ordering::Relaxed);
        }

        fn set_activity(&self, _: &ProgressActivity) {}
        fn finish(&self) {}
    }

    fn path(name: &str) -> GatPath {
        GatPath::parse_canonical(name).unwrap()
    }

    fn dirty(root: &Path) -> RepositoryLayout {
        let layout = RepositoryLayout::at(root.to_owned());
        let lock = Lock {
            entries: vec![Entry {
                path: path("unrelated"),
                oid: Oid::from_bytes([9; 32]),
            }],
        };
        StateStore::publish_repository_for_test(&layout, &lock, crate::lock::LockShardLevels::FLAT)
            .unwrap();
        layout
    }

    #[test]
    fn pending_replacements_bound_staged_bytes_and_credit_each_path_once() {
        let temp = tempfile::tempdir().unwrap();
        let layout = dirty(temp.path());
        let objects = temp.path().join("objects");
        fs::create_dir(&objects).unwrap();
        let payloads = ["aaa", "bbbbb", "oversized", "aaa", "ccc", "ddd", "ee"];
        let paths: Vec<_> = payloads
            .iter()
            .enumerate()
            .map(|(i, bytes)| {
                let name = format!("file-{i}");
                fs::write(temp.path().join(&name), bytes).unwrap();
                path(&name)
            })
            .collect();

        // One worker lets the strategy observe every retained staging file
        // immediately before the next write, without timing or polling.
        let count = Arc::new(Files::default());
        let progress = ProgressTask::from_backend(count.clone());
        let reads = AtomicUsize::new(0);
        let prepared = rayon::ThreadPoolBuilder::new()
            .num_threads(1)
            .build()
            .unwrap()
            .install(|| {
                let session = DesiredStateSession::open(&layout).unwrap();
                assert!(session.store.has_dirty().unwrap());
                let cache = CacheClient::open(objects.clone());
                let before = crate::cache::proof_test_support::snapshot();
                let result = session
                    .prepare_with_limit(
                        &cache,
                        paths.clone(),
                        |size| {
                            let retained: u64 = fs::read_dir(&objects)
                                .unwrap()
                                .map(Result::unwrap)
                                .filter(|f| f.file_name().to_string_lossy().starts_with("tmp-"))
                                .map(|f| f.metadata().unwrap().len())
                                .sum();
                            assert!(
                                retained + size <= 8 || retained == 0,
                                "retained {retained} before writing {size}"
                            );
                            reads.fetch_add(1, Ordering::Relaxed);
                            None
                        },
                        &progress.handle(),
                        8,
                    )
                    .unwrap();
                let after = crate::cache::proof_test_support::snapshot();
                assert_eq!(after.proof_mutation_rows - before.proof_mutation_rows, 6);
                assert_eq!(
                    after.proof_mutation_transactions - before.proof_mutation_transactions,
                    1
                );
                result
            });
        assert_eq!(reads.load(Ordering::Relaxed), paths.len());
        assert_eq!(count.0.load(Ordering::Relaxed), paths.len() as u64);
        for ((entry, path), bytes) in prepared.iter().zip(&paths).zip(payloads) {
            assert_eq!(&entry.entry().path, path);
            let oid = Oid::from_bytes(*blake3::hash(bytes.as_bytes()).as_bytes());
            assert_eq!(entry.entry().oid, oid);
            assert_eq!(
                fs::read(crate::cache::object::cache_path_oid(&objects, &oid)).unwrap(),
                bytes.as_bytes()
            );
        }
    }

    #[test]
    fn swapped_contents_can_reveal_a_shared_publication_after_staging() {
        let temp = tempfile::tempdir().unwrap();
        let layout = RepositoryLayout::at(temp.path().to_owned());
        let objects = temp.path().join("objects");
        let entries = [("a", "AAA"), ("b", "BBB")].map(|(name, bytes)| Entry {
            path: path(name),
            oid: Oid::from_bytes(*blake3::hash(bytes.as_bytes()).as_bytes()),
        });
        StateStore::publish_repository_for_test(
            &layout,
            &Lock {
                entries: entries.to_vec(),
            },
            crate::lock::LockShardLevels::FLAT,
        )
        .unwrap();
        // Each read contradicts its recorded stat and supplies the other
        // file's target. Only one private copy fits at a time.
        fs::write(temp.path().join("a"), b"BBB").unwrap();
        fs::write(temp.path().join("b"), b"AAA").unwrap();
        crate::state::repository::record_materialized_for_test(&layout, &entries).unwrap();
        let count = Arc::new(Files::default());
        let progress = ProgressTask::from_backend(count.clone());
        let session = DesiredStateSession::open(&layout).unwrap();
        assert!(!session.store.has_dirty().unwrap());
        let result = session
            .prepare_with_limit(
                &CacheClient::open(objects.clone()),
                vec![path("a"), path("b")],
                |_| None,
                &progress.handle(),
                3,
            )
            .unwrap();
        assert_eq!(count.0.load(Ordering::Relaxed), 2);
        assert_eq!(result[0].entry().oid, entries[1].oid);
        assert_eq!(result[1].entry().oid, entries[0].oid);
        let store = StateStore::open(&layout).unwrap();
        for entry in entries {
            let name = entry.path.as_str();
            assert!(store.load_scope_raw(name).unwrap()[0].proof().is_none());
            assert_eq!(
                fs::read(crate::cache::object::cache_path_oid(&objects, &entry.oid)).unwrap(),
                name.to_uppercase().repeat(3).as_bytes()
            );
        }
    }

    #[test]
    fn deferred_inputs_keep_their_order_across_inspection_and_publication_errors() {
        for failing in ["missing", "obstructed"] {
            let temp = tempfile::tempdir().unwrap();
            let layout = dirty(temp.path());
            let objects = temp.path().join("objects");
            let early = temp.path().join("earlier");
            fs::write(temp.path().join("first"), b"one").unwrap();
            fs::write(&early, b"two!").unwrap();
            fs::write(temp.path().join("obstructed"), b"no").unwrap();
            let blocked = Oid::from_bytes(*blake3::hash(b"no").as_bytes());
            fs::create_dir_all(crate::cache::object::cache_path_oid(&objects, &blocked)).unwrap();
            let error = rayon::ThreadPoolBuilder::new()
                .num_threads(1)
                .build()
                .unwrap()
                .install(|| {
                    DesiredStateSession::open(&layout)
                        .unwrap()
                        .prepare_with_limit(
                            &CacheClient::open(objects.clone()),
                            ["first", "earlier", failing].map(path).into(),
                            |size| {
                                if size == 4 {
                                    fs::rename(&early, temp.path().join("moved")).unwrap();
                                }
                                None
                            },
                            &ProgressHandle::default(),
                            5,
                        )
                        .unwrap_err()
                });
            let detail = format!("{error:?}");
            assert!(detail.contains("earlier"), "{detail}");
            let oid = Oid::from_bytes(*blake3::hash(b"one").as_bytes());
            assert_eq!(
                fs::read(crate::cache::object::cache_path_oid(&objects, &oid)).unwrap(),
                b"one"
            );
        }
    }
}
