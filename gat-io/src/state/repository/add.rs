//! One add window. Workers inspect and stage files without database access.
//! The coordinator retires contradicted stats and publishes in byte-limited
//! batches. Object claims and verification results span the entire window.

use super::{
    DesiredStateSession, MaterializationPreparationError as Error, Preparation,
    PreparedMaterialization,
};
use crate::cache::client::{CacheReuse, RecoveryHistory, ReuseChecks};
use crate::cache::object::{LocalPublication, LocalPublications, Staging};
use crate::cache::{CacheClient, CacheWriter, IngestStrategy, StagingWindow};
use crate::state::materialized::ReuseCandidate;
use crate::worktree::{self, DisprovedStats, FileIdentity, FileReuse, WorktreeMutationError};
use gat_core::lexical_path::GatPath;
use gat_core::lock::Entry;
use gat_core::oid::Oid;
use gat_core::progress::ProgressHandle;
use rayon::prelude::*;
use std::collections::VecDeque;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};

struct AddBatch<'a, S> {
    root: &'a Path,
    candidates: Vec<Option<ReuseCandidate>>,
    siblings: worktree::SiblingChecks<String>,
    objects: ReuseChecks<'a>,
    writer: CacheWriter,
    strategy: S,
    is_cancelled: &'a (dyn Fn() -> bool + Sync),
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
    size: u64,
}

impl DesiredStateSession<'_> {
    /// One set-based lookup. Reuse and ingestion share a work queue, so
    /// one slow verification cannot delay ingestion of unrelated files.
    /// The result leaves out every file the ledger already describes in full.
    ///
    /// # Errors
    ///
    /// Returns the first failure in input order. Once `is_cancelled`, every
    /// file not yet prepared fails with [`WorktreeMutationError::Cancelled`].
    pub fn prepare_materializations(
        &self,
        cache: &CacheClient,
        files: Vec<GatPath>,
        strategy: impl Fn(u64) -> Option<IngestStrategy> + Sync,
        is_cancelled: &(dyn Fn() -> bool + Sync),
        progress: &ProgressHandle,
    ) -> Result<Vec<PreparedMaterialization>, Error> {
        self.prepare_with_limit(
            cache,
            files,
            strategy,
            is_cancelled,
            progress,
            StagingWindow::DEFAULT_LIMIT,
        )
    }

    fn prepare_with_limit(
        &self,
        cache: &CacheClient,
        files: Vec<GatPath>,
        strategy: impl Fn(u64) -> Option<IngestStrategy> + Sync,
        is_cancelled: &(dyn Fn() -> bool + Sync),
        progress: &ProgressHandle,
        limit: u64,
    ) -> Result<Vec<PreparedMaterialization>, Error> {
        // A pinned empty catalog has no desired IDs to reuse. Retired
        // materializations still require the replacement checkpoint below.
        let candidates = if self.refresh.catalog.is_empty() {
            vec![None; files.len()]
        } else {
            self.store.reuse_candidates(&files)?
        };
        // Even a new path can supply an unselected replacement. Its
        // content ID becomes known only after the staging read.
        let checkpoint = self.replacements.required(|| self.store.has_dirty())?;
        let objects = cache.prepare_reuse(
            candidates
                .iter()
                .flatten()
                .map(|candidate| (candidate.oid, candidate.prior.map(|prior| prior.oid))),
        );
        let siblings = worktree::SiblingChecks::for_add(files.iter().zip(&candidates).filter_map(
            |(path, candidate)| {
                let candidate = candidate.as_ref()?;
                let prior = candidate.prior?;
                (prior.oid == candidate.oid && prior.proof.is_some()).then_some(path)
            },
        ));
        let batch = AddBatch {
            root: self.layout.root_path(),
            candidates,
            siblings,
            objects,
            writer: cache.writer(),
            strategy,
            is_cancelled,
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
        limit: u64,
        output: &mut AddResults,
    ) -> Result<Vec<PreparedMaterialization>, Error> {
        let mut entries: Vec<_> = (0..files.len()).map(|_| None).collect();
        let mut pending = VecDeque::<(usize, Deferred)>::new();
        let mut first_pass = Some(files);
        let window = StagingWindow::new(limit);
        loop {
            let results = if let Some(files) = first_pass.take() {
                let inputs = files.into_par_iter().zip_eq(&self.candidates);
                self.process(inputs.enumerate(), |(path, candidate)| {
                    self.prepare(path, *candidate, history, &window)
                })
            } else {
                let count = window.start_next(pending.iter().map(|(_, file)| file.size));
                self.process(pending.par_drain(..count), |file| {
                    self.ingest(file.job, &window)
                })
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
        Ok(entries
            .into_iter()
            .zip(&self.candidates)
            .filter_map(|(entry, candidate)| (!Self::recorded(&entry, *candidate)).then_some(entry))
            .collect())
    }

    /// Whether the row this window looked up holds exactly this result.
    fn recorded(file: &PreparedMaterialization, candidate: Option<ReuseCandidate>) -> bool {
        file.unchanged_desired()
            && candidate.and_then(|candidate| candidate.prior)
                == Some(FileIdentity {
                    oid: file.entry.oid,
                    proof: file.proof,
                })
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
            let result = if (self.is_cancelled)() {
                Err(WorktreeMutationError::Cancelled.into())
            } else {
                prepare(input)
            };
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
        candidate: Option<ReuseCandidate>,
        history: &RecoveryHistory,
        window: &StagingWindow,
    ) -> Result<Step, Error> {
        let Some(ReuseCandidate { oid, mut prior }) = candidate else {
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
        let entry = Entry { path, oid };
        let staging = match worktree::check_regular_file(
            &self.siblings,
            self.root,
            &entry,
            trusted,
            &self.objects,
            self.is_cancelled,
        )? {
            FileReuse::Match(proof, reuse) => {
                return Ok(Step::Prepared(
                    PreparedMaterialization::matched(entry, proof, reuse),
                    None,
                ));
            }
            FileReuse::Changed(actual, proof) => {
                if self.disproved.record(prior, &entry.path, actual, proof) {
                    prior = None;
                }
                Staging::Required
            }
            FileReuse::Ingest => Staging::Required,
            FileReuse::CheckStaged => Staging::Speculative,
        };
        self.ingest(
            Ingest {
                path: entry.path,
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
            self.is_cancelled,
        )
        .map_err(Error::Ingest)?;
        let size = staged.proof.size;
        let later = |job| Step::Deferred(Deferred { job, size });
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
        if let Some(expected) = expected {
            entry.preparation = if expected == oid {
                Preparation::Recached
            } else {
                Preparation::Changed
            };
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
                prior: self.candidates[index].and_then(|candidate| candidate.prior),
                staging: Staging::Required,
            };
            match self.ingest(job, &StagingWindow::new(StagingWindow::DEFAULT_LIMIT)) {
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
                            let retained: u64 =
                                StagingWindow::retained_sizes(&objects).iter().sum();
                            assert!(
                                retained + size <= 8 || retained == 0,
                                "retained {retained} before writing {size}"
                            );
                            reads.fetch_add(1, Ordering::Relaxed);
                            None
                        },
                        &|| false,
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
                &|| false,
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
            assert!(
                store.materialized_rows_for([&entry.path]).unwrap()[0]
                    .proof()
                    .is_none()
            );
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
                            &|| false,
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

    #[test]
    fn cancellation_stops_a_read_that_has_begun_and_every_later_file() {
        let temp = tempfile::tempdir().unwrap();
        let layout = RepositoryLayout::at(temp.path().to_owned());
        let objects = temp.path().join("objects");
        let files = ["first", "second", "third"].map(path);
        for file in &files {
            fs::write(temp.path().join(file.as_str()), file.as_str()).unwrap();
        }
        let count = Arc::new(Files::default());
        let progress = ProgressTask::from_backend(count.clone());
        // The strategy is chosen once a file is open for staging.
        let staged = AtomicUsize::new(0);
        let error = rayon::ThreadPoolBuilder::new()
            .num_threads(1)
            .build()
            .unwrap()
            .install(|| {
                DesiredStateSession::open(&layout)
                    .unwrap()
                    .prepare_materializations(
                        &CacheClient::open(objects.clone()),
                        files.into(),
                        |_| {
                            staged.fetch_add(1, Ordering::Relaxed);
                            None
                        },
                        &|| staged.load(Ordering::Relaxed) == 2,
                        &progress.handle(),
                    )
                    .unwrap_err()
            });
        assert!(matches!(
            error,
            Error::Ingest(WorktreeMutationError::Cancelled)
        ));
        assert_eq!(staged.load(Ordering::Relaxed), 2);
        assert_eq!(count.0.load(Ordering::Relaxed), 1);
        let cached = |name: &str| {
            let oid = Oid::from_bytes(*blake3::hash(name.as_bytes()).as_bytes());
            crate::cache::object::cache_path_oid(&objects, &oid).exists()
        };
        assert_eq!(
            ["first", "second", "third"].map(cached),
            [true, false, false]
        );
    }

    /// `path` is all that tells the user which selected file to look at.
    #[test]
    fn a_failure_to_read_a_file_names_it() {
        type Disturb = fn(&Path);
        let grow: Disturb = |file| {
            fs::write(file, b"more than before").unwrap();
        };
        let remove: Disturb = |file| fs::remove_file(file).unwrap();
        // A file that is already tracked is hashed before it is ingested.
        for tracked in [false, true] {
            for (disturb, changed) in [(grow, true), (remove, false)] {
                let temp = tempfile::tempdir().unwrap();
                let layout = RepositoryLayout::at(temp.path().to_owned());
                let objects = temp.path().join("objects");
                let file = temp.path().join("file");
                fs::write(&file, b"payload").unwrap();
                if tracked {
                    let entry = Entry {
                        path: path("file"),
                        oid: Oid::from_bytes(*blake3::hash(b"payload").as_bytes()),
                    };
                    StateStore::publish_repository_for_test(
                        &layout,
                        &Lock {
                            entries: vec![entry],
                        },
                        crate::lock::LockShardLevels::FLAT,
                    )
                    .unwrap();
                    crate::cache::object::ingest(&objects, &b"payload"[..]).unwrap();
                }
                let _hook = crate::file_state::read_test_hooks::install(file, disturb);
                // One worker finishes the copy before the disturbed hash.
                let error = rayon::ThreadPoolBuilder::new()
                    .num_threads(1)
                    .build()
                    .unwrap()
                    .install(|| {
                        DesiredStateSession::open(&layout)
                            .unwrap()
                            .prepare_materializations(
                                &CacheClient::open(objects),
                                vec![path("file")],
                                |_| Some(IngestStrategy::Hybrid),
                                &|| false,
                                &ProgressHandle::default(),
                            )
                            .unwrap_err()
                    });
                let source = match error {
                    Error::Worktree(source) if tracked => source,
                    Error::Ingest(source) if !tracked => source,
                    other => panic!("tracked {tracked}: {other:?}"),
                };
                let named =
                    match &source {
                        WorktreeMutationError::WorkingFileState { path, .. } if changed => path,
                        WorktreeMutationError::Path(crate::WorktreePathError::Io {
                            path, ..
                        }) if !changed => path,
                        other => panic!("changed {changed}: {other:?}"),
                    };
                assert_eq!(*named, path("file"));
            }
        }
    }
}
