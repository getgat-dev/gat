//! One bounded add window. Workers inspect and stage files without database
//! access. The coordinator resolves dependent copies, retires contradicted
//! stats and then makes shared objects visible.

use super::{
    DesiredStateSession, MaterializationPreparationError as Error, Preparation,
    PreparedMaterialization,
};
use crate::cache::client::{CacheReuse, RecoveryHistory, ReuseChecks};
use crate::cache::object::{LocalPublication, Staging};
use crate::cache::{CacheClient, CacheWriter, IngestStrategy};
use crate::state::materialized::ReuseCandidate;
use crate::worktree::{self, DisprovedStats, FileIdentity, FileReuse, WorktreeMutationError};
use gat_core::lexical_path::GatPath;
use gat_core::lock::Entry;
use gat_core::oid::Oid;
use gat_core::progress::ProgressHandle;
use rayon::prelude::*;
use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};

type Prepared = Result<(PreparedMaterialization, Option<LocalPublication>), Error>;

struct AddBatch<'a, S> {
    root: &'a Path,
    candidates: HashMap<GatPath, ReuseCandidate>,
    objects: ReuseChecks<'a>,
    writer: CacheWriter,
    strategy: S,
    disproved: DisprovedStats,
    checkpoint: bool,
}

impl DesiredStateSession<'_> {
    /// One set-based lookup followed by a single parallel pass. Reuse and
    /// ingestion share a work queue, so one slow verification cannot delay
    /// ingestion of unrelated files. No worker accesses the proof database.
    pub fn prepare_materializations(
        &self,
        cache: &CacheClient,
        files: Vec<GatPath>,
        strategy: impl Fn(u64) -> Option<IngestStrategy> + Sync,
        progress: &ProgressHandle,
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
        };
        let history = cache.published.borrow();
        let earlier = &*history;
        // Let earlier work finish so the error always belongs to the first
        // failing input, independent of worker scheduling.
        let first_failure = AtomicUsize::new(usize::MAX);
        let results = files
            .into_par_iter()
            .enumerate()
            .map(|(index, path)| {
                if index > first_failure.load(Ordering::Relaxed) {
                    return None;
                }
                let result = batch.prepare(path, earlier);
                if result.is_ok() {
                    progress.inc(1);
                } else {
                    first_failure.fetch_min(index, Ordering::Relaxed);
                }
                Some(result)
            })
            .collect::<Vec<_>>();
        drop(history);

        let mut entries = Vec::with_capacity(results.len());
        let mut publications = Vec::new();
        let mut siblings = Vec::new();
        let mut failure = None;
        for result in results.into_iter().flatten() {
            match result {
                Ok((entry, publication)) => {
                    if matches!(entry.preparation, Preparation::Shared) {
                        siblings.push(entries.len());
                    }
                    entries.push(entry);
                    publications.extend(publication);
                }
                Err(error) => {
                    failure.get_or_insert(error);
                }
            }
        }

        let prepared = match failure {
            Some(error) => Err(error),
            None => batch.complete_shared(&mut entries, siblings, &mut publications),
        };
        // A concurrent sync can see cache objects before add publishes the
        // new lock. Retire contradicted proofs even if a later input failed.
        batch
            .disproved
            .retire(self.layout)
            .map_err(WorktreeMutationError::from)?;
        if checkpoint {
            self.replacements
                .protect(
                    self.layout.root_path(),
                    publications.iter().map(LocalPublication::oid),
                )
                .map_err(WorktreeMutationError::from)?;
        }
        let published = batch
            .objects
            .finish(cache, publications)
            .map_err(|error| Error::Ingest(error.into()));
        prepared.and(published)?;
        Ok(entries)
    }
}

impl<S: Fn(u64) -> Option<IngestStrategy>> AddBatch<'_, S> {
    fn prepare(&self, path: GatPath, history: &RecoveryHistory) -> Prepared {
        let Some(&ReuseCandidate { oid, mut prior }) = self.candidates.get(&path) else {
            return self.ingest(path, None, None, Staging::Required);
        };

        // A previous window may have supplied the very object whose
        // absence would have forced this file to prove its bytes.
        let trusted = prior.filter(|prior| prior.oid != oid || !history.may_contain(&oid));
        let staging =
            match worktree::check_regular_file(self.root, &path, oid, trusted, &self.objects)? {
                FileReuse::Match(proof, reuse) => {
                    return Ok((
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
        self.ingest(path, Some(oid), prior, staging)
    }

    fn ingest(
        &self,
        path: GatPath,
        expected: Option<Oid>,
        prior: Option<FileIdentity>,
        staging: Staging,
    ) -> Prepared {
        let staged = worktree::stage_file(self.root, &self.writer, &path, &self.strategy, staging)
            .map_err(Error::Ingest)?;
        let oid = staged.value.oid();
        self.disproved.record(prior, &path, oid, staged.proof);
        if matches!(staging, Staging::Speculative)
            && expected == Some(oid)
            && let Some(reuse) = self
                .objects
                .check(&oid)
                .map_err(WorktreeMutationError::from)?
        {
            return Ok((
                PreparedMaterialization::matched(Entry { path, oid }, staged.proof, reuse),
                None,
            ));
        }

        let publication = self
            .objects
            .prepare_once(expected, staged.value, self.checkpoint)
            .map_err(|error| Error::Ingest(error.into()))?;
        let mut entry = PreparedMaterialization::new(Entry { path, oid }, Some(staged.proof));
        if expected == Some(oid) {
            entry.preparation = Preparation::Recached;
        }
        Ok((entry, publication))
    }

    /// The elected source may itself have changed. Keep its new bytes in
    /// the result and retry only the groups still missing a publisher.
    fn complete_shared(
        &self,
        entries: &mut [PreparedMaterialization],
        siblings: Vec<usize>,
        publications: &mut Vec<LocalPublication>,
    ) -> Result<(), Error> {
        for index in siblings {
            let sibling = &mut entries[index];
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
            let prior = self.candidates[path].prior;
            let (entry, publication) =
                self.ingest(path.clone(), Some(*oid), prior, Staging::Required)?;
            publications.extend(publication);
            *sibling = entry;
        }
        Ok(())
    }
}
