//! Operation-scoped lazy cache access.
//!
//! The optional proof-index client is coordinator-owned mutable state, reused
//! across all phases of an operation.

use gat_core::lexical_path::GatPath;
use gat_core::oid::Oid;
use gat_io::{
    CacheClient, CacheError, CachePublication, CacheRoot, CacheVerificationFailure,
    CompletedCacheVerification, DesiredStateSession, IngestStrategy,
    MaterializationPreparationError, ObjectVerification, PreparedCacheVerification,
    PreparedMaterialization,
};

#[derive(Debug, thiserror::Error)]
pub(crate) enum CacheVerificationError {
    #[error(transparent)]
    Verification(#[from] CacheVerificationFailure),
    #[error("cache verification worker did not complete")]
    Worker(#[from] tokio::task::JoinError),
}

impl CacheVerificationError {
    pub(crate) const fn oid(&self) -> Option<Oid> {
        match self {
            Self::Verification(source) => Some(source.oid()),
            Self::Worker(_) => None,
        }
    }
}

/// One operation's lazily opened,
/// shared [`CacheClient`].
#[derive(Default)]
pub struct CacheSession {
    /// Lazy, coordinator-thread-only [`gat_io::CacheClient`]: the
    /// operation's single proof-index connection, opened at most once
    /// across the whole command on first genuine use, shared by every
    /// phase (push/fetch verification, materialization, repair) that
    /// needs it rather than each phase opening (and threading through
    /// `&mut Option<..>`) its own.
    cache: Option<CacheClient>,
    evidence: gat_io::RecoveryEvidence,
}

impl CacheSession {
    /// Open the proof client lazily and reuse it across all operation phases.
    fn cache(&mut self, cache_root: &CacheRoot) -> &CacheClient {
        self.cache.get_or_insert_with(|| cache_root.open_client())
    }

    /// Reconciliation needs scoped access to the shared proof client while
    /// streaming its plan. Other workflows use the named capabilities below.
    pub(crate) fn sync_scoped_cache<T>(
        &mut self,
        cache_root: &CacheRoot,
        f: impl FnOnce(&CacheClient) -> T,
    ) -> T {
        f(self.cache(cache_root))
    }

    /// Prepare owned cache-verification work on the coordinator.
    pub(crate) fn prepare_verification(
        &mut self,
        cache_root: &CacheRoot,
        oids: &[Oid],
    ) -> PreparedCacheVerification {
        self.cache(cache_root).prepare_verification(oids)
    }

    /// Commit completed cache verification to the operation-scoped memo.
    pub(crate) fn commit_verification(
        &mut self,
        cache_root: &CacheRoot,
        completed: CompletedCacheVerification,
    ) -> Result<Vec<gat_io::VerifiedCacheEntry>, CacheVerificationError> {
        self.cache(cache_root)
            .commit_verified_objects(completed)
            .map_err(Into::into)
    }

    /// Verifies callers' already globally deduplicated `oids` without
    /// memoization -- an explicit, named unmemoized verification operation
    /// instead of every such caller reaching for the private cache escape
    /// hatch itself. Statuses align with `oids`.
    /// Append the ordered, successfully verified prefix. On error the
    /// first object without a status is the one that failed.
    pub(crate) fn verify_unmemoized(
        &mut self,
        cache_root: &CacheRoot,
        oids: &[Oid],
        on_hit: impl Fn(usize) + Sync,
        statuses: &mut Vec<ObjectVerification>,
    ) -> Result<(), CacheError> {
        self.cache(cache_root)
            .verify_windows_with_hits(oids, on_hit, |_, window| {
                statuses.extend_from_slice(window);
                Ok(())
            })
    }

    pub(crate) fn record_publications(
        &mut self,
        cache_root: &CacheRoot,
        publications: &mut Vec<CachePublication>,
    ) {
        if publications.is_empty() {
            return;
        }
        let mut batch = std::mem::take(publications);
        #[cfg(test)]
        test_support::record_publications_call();
        self.cache(cache_root).record_publications(&batch);
        batch.clear();
        *publications = batch;
    }

    /// Preserve contradictions even if the transfer stopped or will never
    /// validate a checkout. An empty selection opens no proof database.
    pub(crate) fn finish_recovery(&mut self, sources: Option<gat_io::RecoverySources<'_>>) {
        if let (Some(cache), Some(sources)) = (&self.cache, sources) {
            self.evidence.merge(cache.prepare_checkout(sources));
        }
    }

    pub(crate) fn take_recovery_evidence(&mut self) -> gat_io::RecoveryEvidence {
        std::mem::take(&mut self.evidence)
    }

    /// Ingest one bounded add batch through this operation's shared proof
    /// client. Worker-side file ingestion remains database-free; the I/O
    /// session consumes opaque publication receipts on the coordinator.
    pub(crate) fn prepare_materializations(
        &mut self,
        state: &DesiredStateSession<'_>,
        cache_root: &CacheRoot,
        files: Vec<GatPath>,
        strategy: impl Fn(u64) -> Option<IngestStrategy> + Sync,
        progress: &gat_core::progress::ProgressHandle,
    ) -> Result<Vec<PreparedMaterialization>, MaterializationPreparationError> {
        state.prepare_materializations(
            self.cache
                .get_or_insert_with(|| cache_root.deferred_client()),
            files,
            strategy,
            progress,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Constructing a session (which owns a default `CacheSession`) must
    /// not create any remote operator.
    #[test]
    fn default_performs_no_side_effects() {
        let remote_opens_before = crate::remote_session::test_support::remote_opens();
        let _session = CacheSession::default();
        let _unrelated = crate::session::Session::for_test();
        let remote_opens_after = crate::remote_session::test_support::remote_opens();

        assert_eq!(remote_opens_after, remote_opens_before);
    }

    /// Cache access across phases opens the proof database at most once.
    #[test]
    fn cache_opens_the_proof_database_at_most_once_per_session() {
        let tmp = tempfile::tempdir().unwrap();
        let objects_dir = tmp.path().join(".gat/cache/objects");
        std::fs::create_dir_all(&objects_dir).unwrap();
        let layout = gat_io::RepositoryLayout::at(tmp.path().to_path_buf());
        let cache_root = layout.resolve_cache_root(Some(
            &gat_core::cache_location::CacheLocation::try_from_path(std::path::PathBuf::from(
                objects_dir.as_os_str(),
            ))
            .expect("nonempty fixture cache path"),
        ));

        let mut session = CacheSession::default();
        let before = gat_io::cache_proof_test_support::snapshot().cache_db_opens;

        for _ in 0..5 {
            session.cache(&cache_root);
        }

        let after = gat_io::cache_proof_test_support::snapshot().cache_db_opens;
        assert_eq!(
            after - before,
            1,
            "one session must open cache.sqlite3 exactly once regardless of how many phases use it"
        );
    }
}

/// Observes proof persistence on the calling thread.
#[cfg(test)]
pub(crate) mod test_support {
    use std::cell::Cell;

    thread_local! {
        static RECORD_CALLS: Cell<usize> = const { Cell::new(0) };
        static PANIC_ON_NEXT_RECORD: Cell<bool> = const { Cell::new(false) };
    }

    pub(crate) fn record_publications_call() {
        RECORD_CALLS.with(|calls| calls.set(calls.get() + 1));
        assert!(
            !PANIC_ON_NEXT_RECORD.with(|panic| panic.replace(false)),
            "injected proof persistence panic"
        );
    }

    /// Calls to persist publications on this thread so far.
    pub(crate) fn record_calls() -> usize {
        RECORD_CALLS.with(Cell::get)
    }

    /// Makes the next persistence on this thread panic before recording.
    pub(crate) fn panic_on_next_record() {
        PANIC_ON_NEXT_RECORD.with(|panic| panic.set(true));
    }
}
