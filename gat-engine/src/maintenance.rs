//! Semantic repository-maintenance capabilities for `gat system`.

use crate::gitignore::{self, GitIgnoreClean, GitIgnoreInspect};
use crate::repository::Repository;
use gat_core::progress::ProgressHandle;
use gat_io::{
    LockStore, PreparedReshapeStatus, ReshapeRecoveryChoice, ReshapeTransactionKind, ValidatedLock,
};
use gat_io::{
    StateStore, count_stale_sidecars, inspect_database, inspect_database_for_repair,
    rebuild_atomically, remove_stale_sidecars,
};
use rayon::prelude::*;
use std::cell::OnceCell;

pub use gat_io::{
    CacheDatabaseHealth as CacheDbState, CandidateInvalidReason,
    DatabaseUnreadable as DbUnreadableReason, DbIntegrityFailure, LiveLockInvalidReason,
    LiveLockState, LockMaintenanceState, PreparedReshapeStatus as PreparedTxnStatus,
    RecoveryCandidateOutcome as CandidateOutcome, ReshapeRecoveryChoice as RecoveryChoice,
    ReshapeTransactionKind as TransactionKind, ReshapeTransactionState as TransactionState,
    StateDatabaseHealth as StateDbState,
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MaintenanceErrorKind {
    Cancelled,
    Configuration(
        Option<gat_core::config::ConfigScope>,
        crate::ConfigAccessFailureKind,
    ),
    Lock,
    State,
    Cache,
    /// Another process is using the shared cache.
    CacheInUse,
    /// The root `.gitignore` could not be read or reconciled.
    GitIgnore(gitignore::GitIgnoreFailureKind),
    /// The repository could not be locked against other commands.
    RepositoryAccess(crate::RepositoryAccessFailureKind),
    UnsupportedCacheSchema {
        version: i64,
    },
}

#[derive(Debug)]
pub struct MaintenanceError {
    kind: MaintenanceErrorKind,
    source: Box<dyn std::error::Error + Send + Sync>,
    completed_cache_repair: Option<CacheRepair>,
}

impl MaintenanceError {
    fn new(
        kind: MaintenanceErrorKind,
        source: impl std::error::Error + Send + Sync + 'static,
    ) -> Self {
        Self {
            kind,
            source: Box::new(source),
            completed_cache_repair: None,
        }
    }

    fn lock(source: impl std::error::Error + Send + Sync + 'static) -> Self {
        Self::new(MaintenanceErrorKind::Lock, source)
    }

    fn state(source: impl std::error::Error + Send + Sync + 'static) -> Self {
        Self::new(MaintenanceErrorKind::State, source)
    }

    fn cache(source: impl std::error::Error + Send + Sync + 'static) -> Self {
        Self::new(MaintenanceErrorKind::Cache, source)
    }

    fn cache_lease(source: gat_io::CacheError) -> Self {
        let kind = if matches!(source, gat_io::CacheError::InUse { .. }) {
            MaintenanceErrorKind::CacheInUse
        } else {
            MaintenanceErrorKind::Cache
        };
        Self::new(kind, source)
    }

    fn cancelled(source: crate::RepositoryError) -> Self {
        Self::new(MaintenanceErrorKind::Cancelled, source)
    }

    fn configuration(source: crate::RepositoryError) -> Self {
        let kind = MaintenanceErrorKind::Configuration(
            source.config_scope(),
            source.config_failure_kind(),
        );
        Self::new(kind, source)
    }

    fn gitignore(source: gitignore::GitIgnoreError) -> Self {
        let kind = source.failure_kind();
        Self::new(MaintenanceErrorKind::GitIgnore(kind), source)
    }

    fn repository_access(source: gat_io::AtomicError) -> Self {
        let kind = crate::repository_access::classify_atomic(&source).into();
        Self::new(MaintenanceErrorKind::RepositoryAccess(kind), source)
    }

    #[must_use]
    pub const fn kind(&self) -> &MaintenanceErrorKind {
        &self.kind
    }

    /// Durable effects of a cache repair that failed partway through a batch.
    pub const fn take_completed_cache_repair(&mut self) -> Option<CacheRepair> {
        self.completed_cache_repair.take()
    }
}

impl std::fmt::Display for MaintenanceError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let domain = match self.kind {
            MaintenanceErrorKind::Cancelled => return formatter.write_str("maintenance cancelled"),
            MaintenanceErrorKind::Configuration(..) => "repository configuration",
            MaintenanceErrorKind::Lock => "lock state",
            MaintenanceErrorKind::State => "state metadata",
            MaintenanceErrorKind::Cache | MaintenanceErrorKind::CacheInUse => "cache state",
            MaintenanceErrorKind::GitIgnore(_) => ".gitignore",
            MaintenanceErrorKind::RepositoryAccess(_) => "a repository that cannot be locked",
            MaintenanceErrorKind::UnsupportedCacheSchema { .. } => "cache state",
        };
        write!(formatter, "could not maintain {domain}")
    }
}

impl std::error::Error for MaintenanceError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&*self.source)
    }
}

#[derive(Debug)]
pub struct StateInspect {
    pub db: StateDbState,
    pub stale_sidecars: usize,
}

#[derive(Debug)]
pub enum StateRepair {
    NewerVersion { version: i64 },
    AlreadyValid { validation_required: bool },
    Rebuilt,
}

#[derive(Debug)]
pub struct StateClean {
    pub removed: usize,
}

#[derive(Debug)]
pub struct CacheInspect {
    pub db: CacheDbState,
    pub temporary: usize,
}

#[derive(Debug)]
pub enum CacheRepair {
    UnsupportedVersion {
        version: i64,
    },
    Ready {
        metadata_rebuilt: bool,
        recovered: usize,
        /// Some tracked content may intentionally be absent in a sparse checkout.
        missing: usize,
    },
}

#[derive(Debug)]
pub enum TemporaryCleanOutcome {
    NonePresent,
    Preserved { count: usize },
    NoneToPurge,
    Purged { count: usize },
}

/// Cache content to delete beyond disposable artifacts.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CachePurge {
    pub temporary: bool,
    pub objects: bool,
}

#[derive(Debug)]
pub struct CacheClean {
    pub temporary: TemporaryCleanOutcome,
    pub objects_purged: Option<usize>,
}

#[derive(Debug)]
pub enum GitRepair {
    /// `git.manage_gitignore` is off.
    Unmanaged,
    Rebuilt,
    AlreadyCurrent,
}

#[derive(Debug)]
pub enum LockRepair {
    NothingToDo,
    CleanScratch {
        count: usize,
    },
    Recovered {
        txn_id: String,
        choice: RecoveryChoice,
        /// Post-recovery inspection, including unrelated transaction findings.
        state: LockMaintenanceState,
    },
    /// Inspection found state that automatic repair cannot resolve.
    Unresolved {
        state: LockMaintenanceState,
    },
    /// The request did not select exactly one eligible transaction.
    RecoveryNotSelected {
        state: LockMaintenanceState,
        reason: RecoverySelectionFailure,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RecoverySelectionFailure {
    NoMatch,
    Ambiguous,
}

impl LockRepair {
    /// Whether repair resolved blocking lock state. Disposable scratch does not
    /// block later repairs; it remains the responsibility of explicit cleanup.
    #[must_use]
    pub fn is_complete(&self) -> bool {
        match self {
            Self::NothingToDo | Self::CleanScratch { .. } => true,
            Self::Recovered { state, .. } => !lock_requires_repair(state),
            Self::Unresolved { .. } | Self::RecoveryNotSelected { .. } => false,
        }
    }
}

#[derive(Debug)]
pub struct LockClean {
    pub removed: usize,
    pub unresolved: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LockRepairRequest {
    pub choice: Option<RecoveryChoice>,
    pub transaction: Option<String>,
}

pub struct MaintenanceService<'repo> {
    repo: &'repo Repository,
}

/// Read-only state for a single inspection. Each call to [`Self::lock`]
/// records the generation for subsequent Git checks. Repairs and cleanup
/// always read afresh.
pub struct RepositoryInspection<'repo> {
    repo: &'repo Repository,
    // A failed validation is a finding too. Git must not silently retry
    // against a different generation after reporting an invalid lock.
    lock: OnceCell<Option<ValidatedLock>>,
}

impl Repository {
    #[must_use]
    pub const fn maintenance(&self) -> MaintenanceService<'_> {
        MaintenanceService { repo: self }
    }

    #[must_use]
    pub const fn inspection(&self) -> RepositoryInspection<'_> {
        RepositoryInspection {
            repo: self,
            lock: OnceCell::new(),
        }
    }
}

impl RepositoryInspection<'_> {
    pub fn lock(&mut self) -> Result<LockMaintenanceState, MaintenanceError> {
        self.lock.take();
        let (report, lock) =
            LockStore::inspect_repository(self.repo.layout()).map_err(MaintenanceError::lock)?;
        self.lock = OnceCell::from(lock);
        Ok(report)
    }

    pub fn state(&self) -> Result<StateInspect, MaintenanceError> {
        let db = inspect_database(self.repo.layout()).map_err(MaintenanceError::state)?;
        let stale_sidecars =
            count_stale_sidecars(self.repo.layout()).map_err(MaintenanceError::state)?;
        Ok(StateInspect { db, stale_sidecars })
    }

    pub fn cache(&self) -> Result<CacheInspect, MaintenanceError> {
        let cache_root = self.repo.maintenance().cache_root()?;
        let cache = cache_root.maintenance();
        let db = inspect_cache_db(&cache, None)?;
        let temporary = cache
            .count_temporary_objects()
            .map_err(MaintenanceError::cache)?;
        Ok(CacheInspect { db, temporary })
    }

    /// Compare the managed block in the root `.gitignore` with the current
    /// lock.
    ///
    /// # Errors
    ///
    /// Returns an error if `.gitignore` cannot be read. An unreadable
    /// configuration or lock is reported as an unvalidated inspection.
    pub fn git(&self) -> Result<GitIgnoreInspect, MaintenanceError> {
        gitignore::inspect(self.repo, &self.lock).map_err(MaintenanceError::gitignore)
    }
}

impl MaintenanceService<'_> {
    pub fn repair_lock(&self, request: &LockRepairRequest) -> Result<LockRepair, MaintenanceError> {
        let _guard = self.lock_repository()?;
        let state = self.repo.inspection().lock()?;
        match build_lock_repair_plan(state, request) {
            LockRepairPlan::Report(report) => Ok(report),
            LockRepairPlan::Recover { txn_id, choice } => {
                LockStore::recover_repository_reshape(self.repo.layout(), &txn_id, choice)
                    .map_err(MaintenanceError::lock)?;
                let state = self.repo.inspection().lock()?;
                Ok(LockRepair::Recovered {
                    txn_id,
                    choice,
                    state,
                })
            }
        }
    }

    pub fn clean_lock(&self) -> Result<LockClean, MaintenanceError> {
        let _guard = self.lock_repository()?;
        let state = self.repo.inspection().lock()?;
        let removable = removable_transaction_count(&state);
        let unresolved = has_preserved_transaction_state(&state);
        let removed = if removable == 0 {
            0
        } else {
            LockStore::clean_repository_reshape_scratch(self.repo.layout())
                .map_err(MaintenanceError::lock)?
        };
        Ok(LockClean {
            removed,
            unresolved,
        })
    }

    pub fn repair_state(&self) -> Result<StateRepair, MaintenanceError> {
        let _guard = self.lock_repository()?;
        match inspect_database_for_repair(self.repo.layout()).map_err(MaintenanceError::state)? {
            StateDbState::NewerVersion(version) => Ok(StateRepair::NewerVersion { version }),
            StateDbState::Healthy {
                validation_required,
            } => Ok(StateRepair::AlreadyValid {
                validation_required,
            }),
            StateDbState::Absent | StateDbState::Outdated(_) | StateDbState::Unreadable(_) => {
                rebuild_atomically(self.repo.layout()).map_err(MaintenanceError::state)?;
                Ok(StateRepair::Rebuilt)
            }
        }
    }

    pub fn clean_state(&self) -> Result<StateClean, MaintenanceError> {
        let _guard = self.lock_repository()?;
        let removed = remove_stale_sidecars(self.repo.layout()).map_err(MaintenanceError::state)?;
        Ok(StateClean { removed })
    }

    /// Repair cache metadata and reconstruct missing objects from this
    /// lock's regular working files. A usable ledger may contain stat
    /// shortcuts to invalidate, but never decides which copies to try.
    pub fn repair_cache(&self, progress: &ProgressHandle) -> Result<CacheRepair, MaintenanceError> {
        self.repo
            .check_cancelled()
            .map_err(MaintenanceError::cancelled)?;
        let cache_root = self.cache_root()?;
        let cache = cache_root.maintenance();
        // The claim must end before this operation takes its own lease.
        let metadata_rebuilt = {
            let claim = cache_root.claim().map_err(MaintenanceError::cache_lease)?;
            match (inspect_cache_db(&cache, claim.as_ref())?, claim) {
                (CacheDbState::UnsupportedVersion(version), _) => {
                    return Ok(CacheRepair::UnsupportedVersion { version });
                }
                (CacheDbState::Unreadable(_), Some(claim)) => {
                    cache
                        .rebuild_database(&claim)
                        .map_err(MaintenanceError::cache)?;
                    true
                }
                // Recording the first proof creates an absent database.
                _ => false,
            }
        };
        let prepare = || {
            let lease = cache_root.lease().map_err(MaintenanceError::cache_lease)?;
            let lock =
                LockStore::read_repository(self.repo.layout()).map_err(MaintenanceError::lock)?;
            self.repo
                .check_cancelled()
                .map_err(MaintenanceError::cancelled)?;
            Ok((lease, lock))
        };
        let (_lease, lock) = prepare().map_err(|mut failure: MaintenanceError| {
            failure.completed_cache_repair = metadata_rebuilt.then_some(CacheRepair::Ready {
                metadata_rebuilt,
                recovered: 0,
                missing: 0,
            });
            failure
        })?;
        // One presence check per object, with every copy available for recovery.
        let copies = lock.copies_by_oid(None);
        let mut groups = copies.chunk_by(|a, b| a.oid == b.oid);
        let source = self.repo.recovery_source();
        let presence = cache_root.presence();
        let client = cache_root.open_client();
        let mut recovered = 0;
        let mut missing = 0;
        let mut batch = Vec::new();
        let mut absent = Vec::new();
        loop {
            batch.extend(groups.by_ref().take(gat_io::VERIFY_WINDOW));
            if batch.is_empty() {
                break;
            }
            let checks = batch
                .par_iter()
                .filter(|_| !self.repo.cancellation.is_cancelled())
                .filter_map(|entries| match presence.inspect_regular(&entries[0].oid) {
                    Ok(true) => {
                        progress.inc(entries.len() as u64);
                        None
                    }
                    Ok(false) => Some(Ok(*entries)),
                    Err(error) => Some(Err(error)),
                })
                .collect::<Vec<_>>();
            let mut failure = None;
            for check in checks {
                match check {
                    Ok(entries) => absent.push(entries),
                    Err(error) => {
                        failure.get_or_insert_with(|| MaintenanceError::cache(error));
                    }
                }
            }
            if !absent.is_empty() {
                let repair = match StateStore::open_for_cache_repair(self.repo.layout()) {
                    Ok(prior) => {
                        client.repair_files(source.clone(), &absent, prior.as_ref(), |paths| {
                            progress.inc(paths as u64);
                        })
                    }
                    Err(error) => gat_io::CacheRepairBatch {
                        state_error: Some(error),
                        ..Default::default()
                    },
                };
                for result in repair.results {
                    match result {
                        Ok(true) => recovered += 1,
                        Ok(false) => missing += 1,
                        Err(error) => {
                            failure.get_or_insert_with(|| MaintenanceError::cache(error));
                        }
                    }
                }
                if let Some(error) = repair.state_error {
                    failure = Some(MaintenanceError::state(error));
                }
                if let Err(error) = self
                    .repo
                    .invalidate_recovery_proofs(&repair.disproved, None)
                {
                    failure = Some(MaintenanceError::state(error));
                }
                absent.clear();
            }
            let failure = self
                .repo
                .check_cancelled()
                .err()
                .map(MaintenanceError::cancelled)
                .or(failure);
            if let Some(mut failure) = failure {
                if metadata_rebuilt || recovered != 0 {
                    failure.completed_cache_repair = Some(CacheRepair::Ready {
                        metadata_rebuilt,
                        recovered,
                        missing,
                    });
                }
                return Err(failure);
            }
            batch.clear();
        }
        Ok(CacheRepair::Ready {
            metadata_rebuilt,
            recovered,
            missing,
        })
    }

    pub fn clean_cache(&self, purge: CachePurge) -> Result<CacheClean, MaintenanceError> {
        let cache_root = self.cache_root()?;
        let cache = cache_root.maintenance();
        let claim = if purge.objects || purge.temporary {
            cache_root.claim().map_err(MaintenanceError::cache_lease)?
        } else {
            None
        };
        if purge.objects
            && let CacheDbState::UnsupportedVersion(version) =
                inspect_cache_db(&cache, claim.as_ref())?
        {
            return Err(MaintenanceError::new(
                MaintenanceErrorKind::UnsupportedCacheSchema { version },
                UnsupportedCacheSchema { version },
            ));
        }
        let temporary = if purge.temporary {
            let purged = claim
                .as_ref()
                .map_or(Ok(0), |claim| cache.purge_temporary_objects(claim));
            match purged.map_err(MaintenanceError::cache)? {
                0 => TemporaryCleanOutcome::NoneToPurge,
                count => TemporaryCleanOutcome::Purged { count },
            }
        } else {
            match cache
                .count_temporary_objects()
                .map_err(MaintenanceError::cache)?
            {
                0 => TemporaryCleanOutcome::NonePresent,
                count => TemporaryCleanOutcome::Preserved { count },
            }
        };
        let objects_purged = match claim {
            Some(claim) if purge.objects => Some(
                cache
                    .purge_objects(&claim)
                    .map_err(MaintenanceError::cache)?,
            ),
            _ => purge.objects.then_some(0),
        };
        Ok(CacheClean {
            temporary,
            objects_purged,
        })
    }

    /// Reconcile the managed block against the repository's current lock.
    ///
    /// # Errors
    ///
    /// Returns an error if the repository cannot be locked or its
    /// configuration, lock or ignore file cannot be read or updated.
    pub fn repair_git(&self) -> Result<GitRepair, MaintenanceError> {
        // Keep the lock generation stable through publication. A retry of
        // an ignore-file edit alone cannot detect a concurrent add or rm.
        let _guard = self.lock_repository()?;
        Ok(
            match gitignore::reconcile(self.repo).map_err(MaintenanceError::gitignore)? {
                None => GitRepair::Unmanaged,
                Some(status) if status.changed => GitRepair::Rebuilt,
                Some(_) => GitRepair::AlreadyCurrent,
            },
        )
    }

    /// Removes a stale managed block. An unmanaged `.gitignore` is left
    /// alone.
    ///
    /// # Errors
    ///
    /// Returns an error when inspection or the file update fails.
    pub fn clean_git(&self) -> Result<GitIgnoreClean, MaintenanceError> {
        let _guard = self.lock_repository()?;
        gitignore::clean(self.repo).map_err(MaintenanceError::gitignore)
    }

    fn lock_repository(&self) -> Result<gat_io::RepoLock, MaintenanceError> {
        self.repo
            .acquire_repository_lock()
            .map_err(MaintenanceError::repository_access)
    }

    fn cache_root(&self) -> Result<gat_io::CacheRoot, MaintenanceError> {
        self.repo
            .resolved_cache_root()
            .map_err(MaintenanceError::configuration)
    }
}

#[derive(Debug, thiserror::Error)]
#[error("cache database has unsupported schema version {version}")]
struct UnsupportedCacheSchema {
    version: i64,
}

enum LockRepairPlan {
    Report(LockRepair),
    Recover {
        txn_id: String,
        choice: RecoveryChoice,
    },
}

fn build_lock_repair_plan(
    state: LockMaintenanceState,
    request: &LockRepairRequest,
) -> LockRepairPlan {
    if let Some(choice) = request.choice {
        return match select_explicit_transaction(&state, request.transaction.as_deref(), choice) {
            Ok(index) => LockRepairPlan::Recover {
                txn_id: state.transactions[index].id.clone(),
                choice,
            },
            Err(reason) => {
                LockRepairPlan::Report(LockRepair::RecoveryNotSelected { state, reason })
            }
        };
    }
    if lock_requires_repair(&state) {
        return LockRepairPlan::Report(LockRepair::Unresolved { state });
    }
    let count = removable_transaction_count(&state);
    if count > 0 {
        LockRepairPlan::Report(LockRepair::CleanScratch { count })
    } else {
        LockRepairPlan::Report(LockRepair::NothingToDo)
    }
}

fn select_explicit_transaction(
    state: &LockMaintenanceState,
    transaction: Option<&str>,
    choice: RecoveryChoice,
) -> Result<usize, RecoverySelectionFailure> {
    let mut candidates = state
        .transactions
        .iter()
        .enumerate()
        .filter(|(_, transaction)| match &transaction.kind {
            ReshapeTransactionKind::Prepared(prepared) if requires_recovery(prepared.status) => {
                match choice {
                    ReshapeRecoveryChoice::RestoreBackup => prepared.backup.is_valid(),
                    ReshapeRecoveryChoice::PromoteStaged => prepared.staged.is_valid(),
                }
            }
            _ => false,
        });
    if let Some(id) = transaction {
        candidates
            .find(|(_, transaction)| transaction.id == id)
            .map(|(index, _)| index)
            .ok_or(RecoverySelectionFailure::NoMatch)
    } else {
        let (index, _) = candidates.next().ok_or(RecoverySelectionFailure::NoMatch)?;
        if candidates.next().is_some() {
            Err(RecoverySelectionFailure::Ambiguous)
        } else {
            Ok(index)
        }
    }
}

fn removable_transaction_count(state: &LockMaintenanceState) -> usize {
    state
        .transactions
        .iter()
        .filter(|transaction| match &transaction.kind {
            ReshapeTransactionKind::ScratchOnly => true,
            ReshapeTransactionKind::Malformed { .. } => false,
            ReshapeTransactionKind::Prepared(prepared) => matches!(
                prepared.status,
                PreparedReshapeStatus::CleanablePrepared
                    | PreparedReshapeStatus::CompletedNotCleaned
            ),
        })
        .count()
}

fn lock_requires_repair(state: &LockMaintenanceState) -> bool {
    matches!(state.live, LiveLockState::Invalid { .. }) || has_preserved_transaction_state(state)
}

fn has_preserved_transaction_state(state: &LockMaintenanceState) -> bool {
    state
        .transactions
        .iter()
        .any(|transaction| match &transaction.kind {
            ReshapeTransactionKind::Malformed { .. } => true,
            ReshapeTransactionKind::Prepared(prepared) => requires_recovery(prepared.status),
            ReshapeTransactionKind::ScratchOnly => false,
        })
}

/// Prepared reshapes in these states are preserved until an explicit
/// recovery choice resolves them.
const fn requires_recovery(status: PreparedReshapeStatus) -> bool {
    matches!(
        status,
        PreparedReshapeStatus::RecoveryRequired
            | PreparedReshapeStatus::AmbiguousRecovery
            | PreparedReshapeStatus::CorruptRecoveryState
    )
}

fn inspect_cache_db(
    cache: &gat_io::CacheMaintenance<'_>,
    claim: Option<&gat_io::CacheClaim>,
) -> Result<CacheDbState, MaintenanceError> {
    claim
        .map_or_else(
            || cache.inspect_database(),
            |claim| cache.inspect_database_for_repair(claim),
        )
        .map_err(MaintenanceError::cache)
}

#[cfg(test)]
mod tests {
    use super::*;
    use gat_core::lexical_path::GatPath;
    use gat_core::lock::{Entry, Lock, LockShardLevels};
    use gat_core::oid::Oid;
    use gat_io::LockStore;
    use std::fs;
    use std::path::{Path, PathBuf};

    fn tracked_repo() -> (tempfile::TempDir, Repository) {
        let tmp = tempfile::tempdir().unwrap();
        let repo = crate::test_harness::repository(tmp.path());
        let lock = Lock {
            entries: vec![
                Entry {
                    path: GatPath::parse_canonical("a.bin").unwrap(),
                    oid: Oid::from_hex(&"1".repeat(64)).unwrap(),
                },
                Entry {
                    path: GatPath::parse_canonical("b.bin").unwrap(),
                    oid: Oid::from_hex(&"2".repeat(64)).unwrap(),
                },
            ],
        };
        gat_io::StateStore::publish_repository_for_test(
            repo.layout(),
            &lock,
            LockShardLevels::FLAT,
        )
        .unwrap();
        (tmp, repo)
    }

    #[test]
    fn cache_repair_neither_requires_nor_rebuilds_an_absent_or_corrupt_ledger() {
        for damaged in [false, true] {
            let tmp = tempfile::tempdir().unwrap();
            let repo = crate::test_harness::repository(tmp.path());
            let oid = Oid::from_bytes(*blake3::hash(b"payload").as_bytes());
            let lock = Lock {
                entries: ["a", "b"]
                    .map(|name| Entry {
                        path: GatPath::parse_canonical(name).unwrap(),
                        oid,
                    })
                    .into(),
            };
            repo.publish_lock_fixture(&lock).unwrap();
            fs::write(tmp.path().join("a"), b"changed").unwrap();
            fs::write(tmp.path().join("b"), b"payload").unwrap();
            let ledger = tmp.path().join(".gat/state/state.sqlite3");
            fs::remove_file(&ledger).unwrap();
            if damaged {
                fs::write(&ledger, b"unreadable database").unwrap();
            }

            let result = repo
                .maintenance()
                .repair_cache(&ProgressHandle::default())
                .unwrap();
            assert!(matches!(
                result,
                CacheRepair::Ready {
                    recovered: 1,
                    missing: 0,
                    ..
                }
            ));
            assert!(
                repo.resolved_cache_root()
                    .unwrap()
                    .presence()
                    .contains(&oid)
            );
            if damaged {
                assert_eq!(fs::read(&ledger).unwrap(), b"unreadable database");
            } else {
                assert!(!ledger.exists());
            }
        }
    }

    #[test]
    fn cache_repair_preserves_completed_metadata_work_when_the_ledger_cannot_be_used() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = crate::test_harness::repository(tmp.path());
        let oid = Oid::from_bytes(*blake3::hash(b"payload").as_bytes());
        let lock = Lock {
            entries: vec![Entry {
                path: GatPath::parse_canonical("file").unwrap(),
                oid,
            }],
        };
        repo.publish_lock_fixture(&lock).unwrap();
        fs::write(tmp.path().join("file"), b"payload").unwrap();
        let objects = tmp.path().join(".gat/objects");
        fs::create_dir_all(&objects).unwrap();
        fs::write(objects.join("cache.sqlite3"), b"unreadable database").unwrap();
        let version = gat_io::state_current_schema_version_for_test() + 1;
        gat_io::state_set_schema_version_for_test(repo.layout(), version).unwrap();
        let error = repo
            .maintenance()
            .repair_cache(&ProgressHandle::default())
            .unwrap_err();
        assert_eq!(error.kind, MaintenanceErrorKind::State);
        assert!(matches!(
            error.completed_cache_repair,
            Some(CacheRepair::Ready {
                metadata_rebuilt: true,
                recovered: 0,
                missing: 0
            })
        ));
        assert!(
            !repo
                .resolved_cache_root()
                .unwrap()
                .presence()
                .contains(&oid)
        );
    }

    #[test]
    fn interrupted_cache_repair_preserves_completed_objects_and_stops_before_the_next_copy() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = crate::test_harness::repository(tmp.path());
        let mut entries = ["one", "two"].map(|name| {
            fs::write(tmp.path().join(name), name).unwrap();
            Entry {
                path: GatPath::parse_canonical(name).unwrap(),
                oid: Oid::from_bytes(*blake3::hash(name.as_bytes()).as_bytes()),
            }
        });
        entries.sort_by_key(|entry| entry.oid);
        let fallback = Entry {
            path: GatPath::parse_canonical("z").unwrap(),
            oid: entries[1].oid,
        };
        fs::copy(
            tmp.path().join(entries[1].path.as_str()),
            tmp.path().join("z"),
        )
        .unwrap();
        let mut lock = Lock {
            entries: entries.to_vec(),
        };
        lock.entries.push(fallback);
        lock.entries.sort_by(|a, b| a.path.cmp(&b.path));
        gat_io::StateStore::publish_repository_for_test(
            repo.layout(),
            &lock,
            LockShardLevels::FLAT,
        )
        .unwrap();

        let token = repo.cancellation.clone();
        let _interrupt = gat_io::cache_race_test_hooks::install(
            tmp.path().join(entries[1].path.as_str()),
            move |_| token.cancel(),
        );
        let _fallback = gat_io::cache_race_test_hooks::install(tmp.path().join("z"), |_| {
            panic!("tried another copy after cancellation")
        });
        let worker = rayon::ThreadPoolBuilder::new()
            .num_threads(1)
            .build()
            .unwrap();
        let mut error = worker
            .install(|| repo.maintenance().repair_cache(&ProgressHandle::default()))
            .unwrap_err();
        assert_eq!(error.kind(), &MaintenanceErrorKind::Cancelled);
        assert!(matches!(
            error.take_completed_cache_repair(),
            Some(CacheRepair::Ready {
                recovered: 1,
                missing: 0,
                ..
            })
        ));
        let presence = repo.resolved_cache_root().unwrap().presence();
        assert!(presence.contains(&entries[0].oid));
        assert!(!presence.contains(&entries[1].oid));
    }

    fn simulated_txn(root: &Path, repo: &Repository, target_levels: LockShardLevels) -> PathBuf {
        let lock = LockStore::load_repository(repo.layout()).unwrap();
        gat_io::simulate_lock_crash_after_first_rename(root, &lock, target_levels).unwrap();
        let reshape_root = root.join(".gat").join("lock-reshape");
        let mut transactions = fs::read_dir(&reshape_root)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect::<Vec<_>>();
        transactions.sort();
        assert_eq!(transactions.len(), 1);
        transactions.pop().unwrap()
    }

    fn txn_id(transaction: &Path) -> String {
        transaction
            .file_name()
            .unwrap()
            .to_string_lossy()
            .into_owned()
    }

    #[test]
    fn git_inspection_uses_the_reported_lock_and_repair_reads_afresh() {
        for depth in [0, 1, 2] {
            let tmp = crate::test_harness::git_repo();
            let repo = crate::test_harness::repository(tmp.path());
            let levels = LockShardLevels::new(depth).unwrap();
            let publish = |name| {
                let lock = Lock {
                    entries: vec![Entry {
                        path: GatPath::parse_canonical(name).unwrap(),
                        oid: Oid::from_bytes([1; 32]),
                    }],
                };
                gat_io::lock_test_support::write_lock_externally(repo.layout(), &lock, levels)
                    .unwrap();
            };
            publish("first.bin");
            let maintenance = repo.maintenance();
            assert!(matches!(
                maintenance.repair_git().unwrap(),
                GitRepair::Rebuilt
            ));

            let mut inspection = repo.inspection();
            assert!(matches!(
                inspection.lock().unwrap().live,
                LiveLockState::Valid { entries: 1, .. }
            ));
            publish("second.bin");
            assert_eq!(inspection.git().unwrap(), GitIgnoreInspect::Current);
            assert_eq!(repo.inspection().git().unwrap(), GitIgnoreInspect::Stale);
            assert!(matches!(
                maintenance.repair_git().unwrap(),
                GitRepair::Rebuilt
            ));
            assert_eq!(inspection.git().unwrap(), GitIgnoreInspect::Stale);
            assert_eq!(repo.inspection().git().unwrap(), GitIgnoreInspect::Current);
        }
    }

    #[test]
    fn git_inspection_preserves_invalid_and_missing_lock_findings() {
        let tmp = crate::test_harness::git_repo();
        let repo = crate::test_harness::repository(tmp.path());
        let path = tmp.path().join("gat.lock");
        let text = format!("{}\n{}\ta.bin\n", gat_core::lock::VERSION, "a".repeat(64));
        fs::write(&path, &text).unwrap();
        repo.maintenance().repair_git().unwrap();
        let mut inspection = repo.inspection();
        let reads = crate::test_harness::observe_lock_shard_content_access(&path);

        fs::write(&path, "invalid").unwrap();
        assert!(matches!(
            inspection.lock().unwrap().live,
            LiveLockState::Invalid { .. }
        ));
        fs::write(&path, &text).unwrap();
        assert_eq!(
            inspection.git().unwrap(),
            GitIgnoreInspect::PresentButUnvalidated
        );

        fs::remove_file(&path).unwrap();
        assert!(matches!(
            inspection.lock().unwrap().live,
            LiveLockState::Missing
        ));
        fs::write(&path, &text).unwrap();
        assert_eq!(inspection.git().unwrap(), GitIgnoreInspect::Stale);
        assert_eq!(reads.count(), 1);
        assert_eq!(repo.inspection().git().unwrap(), GitIgnoreInspect::Current);
        assert_eq!(reads.count(), 2);
    }

    #[test]
    fn inspect_lock_is_read_only_for_an_interrupted_reshape() {
        let (tmp, repo) = tracked_repo();
        let transaction = simulated_txn(tmp.path(), &repo, LockShardLevels::new(2).unwrap());
        let before_backup = fs::metadata(transaction.join("backup")).unwrap().len();
        let before_staged_entries = fs::read_dir(transaction.join("new")).unwrap().count();

        let (state, lock) = LockStore::inspect_repository(repo.layout()).unwrap();

        assert!(lock.is_none(), "a pending reshape is not an empty lock");
        assert!(state.transactions.iter().any(|transaction| matches!(
            &transaction.kind,
            TransactionKind::Prepared(prepared) if requires_recovery(prepared.status)
        )));
        assert!(!tmp.path().join("gat.lock").exists());
        assert_eq!(
            fs::metadata(transaction.join("backup")).unwrap().len(),
            before_backup
        );
        assert_eq!(
            fs::read_dir(transaction.join("new")).unwrap().count(),
            before_staged_entries
        );
    }

    #[test]
    fn repair_plan_retains_invalid_state_alongside_disposable_scratch() {
        for invalid_live in [false, true] {
            for malformed in [false, true] {
                let live = if invalid_live {
                    LiveLockState::Invalid {
                        reason: LiveLockInvalidReason::NeitherFileNorShardTree,
                    }
                } else {
                    LiveLockState::Valid {
                        shard_levels: LockShardLevels::FLAT,
                        entries: 0,
                    }
                };
                let mut transactions = vec![TransactionState {
                    id: "scratch".into(),
                    kind: TransactionKind::ScratchOnly,
                }];
                if malformed {
                    transactions.push(TransactionState {
                        id: "malformed".into(),
                        kind: TransactionKind::Malformed {
                            source: serde_json::from_str::<()>("").unwrap_err(),
                        },
                    });
                }
                let plan = build_lock_repair_plan(
                    LockMaintenanceState { live, transactions },
                    &LockRepairRequest {
                        choice: None,
                        transaction: None,
                    },
                );
                if invalid_live || malformed {
                    let LockRepairPlan::Report(LockRepair::Unresolved { state }) = plan else {
                        panic!("invalid state must remain in an unresolved report");
                    };
                    assert_eq!(
                        matches!(state.live, LiveLockState::Invalid { .. }),
                        invalid_live
                    );
                    assert_eq!(state.transactions.len(), 1 + usize::from(malformed));
                    assert_eq!(state.transactions[0].id, "scratch");
                } else {
                    assert!(matches!(
                        plan,
                        LockRepairPlan::Report(LockRepair::CleanScratch { count: 1 })
                    ));
                }
            }
        }
    }

    #[test]
    fn recovery_selection_distinguishes_ambiguity_from_no_match() {
        let candidate = |choice| gat_io::RecoveryCandidateState {
            choice,
            outcome: CandidateOutcome::Valid {
                shard_levels: LockShardLevels::FLAT,
                entries: 1,
            },
        };
        let transaction = |id: &str| TransactionState {
            id: id.into(),
            kind: TransactionKind::Prepared(Box::new(gat_io::PreparedReshapeState {
                backup: candidate(RecoveryChoice::RestoreBackup),
                staged: candidate(RecoveryChoice::PromoteStaged),
                status: PreparedTxnStatus::AmbiguousRecovery,
            })),
        };
        let mut state = LockMaintenanceState {
            live: LiveLockState::Missing,
            transactions: vec![transaction("first"), transaction("second")],
        };
        for choice in [RecoveryChoice::RestoreBackup, RecoveryChoice::PromoteStaged] {
            assert_eq!(
                select_explicit_transaction(&state, None, choice),
                Err(RecoverySelectionFailure::Ambiguous)
            );
            assert_eq!(
                select_explicit_transaction(&state, Some("second"), choice),
                Ok(1)
            );
            assert_eq!(
                select_explicit_transaction(&state, Some("unknown"), choice),
                Err(RecoverySelectionFailure::NoMatch)
            );
        }
        state.transactions.pop();
        assert_eq!(
            select_explicit_transaction(&state, None, RecoveryChoice::RestoreBackup),
            Ok(0)
        );
        state.transactions.clear();
        assert_eq!(
            select_explicit_transaction(&state, None, RecoveryChoice::RestoreBackup),
            Err(RecoverySelectionFailure::NoMatch)
        );
    }

    #[test]
    fn unmatched_recovery_preserves_the_inspected_transactions() {
        let plan = build_lock_repair_plan(
            LockMaintenanceState {
                live: LiveLockState::Missing,
                transactions: vec![TransactionState {
                    id: "scratch".into(),
                    kind: TransactionKind::ScratchOnly,
                }],
            },
            &LockRepairRequest {
                choice: Some(RecoveryChoice::RestoreBackup),
                transaction: Some("missing".into()),
            },
        );
        let LockRepairPlan::Report(LockRepair::RecoveryNotSelected { state, reason }) = plan else {
            panic!("expected an unmatched recovery report");
        };
        assert_eq!(reason, RecoverySelectionFailure::NoMatch);
        assert_eq!(state.transactions.len(), 1);
        assert_eq!(state.transactions[0].id, "scratch");
    }

    #[test]
    fn repair_lock_requires_an_explicit_choice_for_ambiguous_recovery() {
        let (tmp, repo) = tracked_repo();
        let transaction = simulated_txn(tmp.path(), &repo, LockShardLevels::new(2).unwrap());

        let report = repo
            .maintenance()
            .repair_lock(&LockRepairRequest {
                choice: None,
                transaction: None,
            })
            .unwrap();

        let LockRepair::Unresolved { state } = report else {
            panic!("expected explicit recovery choice");
        };
        assert!(
            state
                .transactions
                .iter()
                .any(|candidate| candidate.id == txn_id(&transaction))
        );
        assert!(!tmp.path().join("gat.lock").exists());
    }

    #[test]
    fn repair_lock_can_restore_the_validated_backup_explicitly() {
        let (tmp, repo) = tracked_repo();
        let transaction = simulated_txn(tmp.path(), &repo, LockShardLevels::new(2).unwrap());

        let report = repo
            .maintenance()
            .repair_lock(&LockRepairRequest {
                choice: Some(RecoveryChoice::RestoreBackup),
                transaction: Some(txn_id(&transaction)),
            })
            .unwrap();

        assert!(report.is_complete());
        assert!(matches!(
            report,
            LockRepair::Recovered {
                choice: RecoveryChoice::RestoreBackup,
                ..
            }
        ));
        assert_eq!(
            LockStore::current_repository_shard_levels(repo.layout()).unwrap(),
            Some(LockShardLevels::FLAT)
        );
        assert!(transaction.exists());
    }

    #[test]
    fn explicit_recovery_retains_unrelated_malformed_transactions() {
        let (tmp, repo) = tracked_repo();
        let transaction = simulated_txn(tmp.path(), &repo, LockShardLevels::new(2).unwrap());
        let other = transaction.parent().unwrap().join("unrelated");
        fs::create_dir(&other).unwrap();
        let malformed = b"not a transaction record";
        fs::write(other.join("txn.json"), malformed).unwrap();

        let report = repo
            .maintenance()
            .repair_lock(&LockRepairRequest {
                choice: Some(RecoveryChoice::RestoreBackup),
                transaction: Some(txn_id(&transaction)),
            })
            .unwrap();

        assert!(!report.is_complete());
        let LockRepair::Recovered { state, .. } = report else {
            panic!("the requested transaction should still be recovered");
        };
        assert!(matches!(state.live, LiveLockState::Valid { .. }));
        assert!(
            state.transactions.iter().any(|txn| txn.id == "unrelated"
                && matches!(txn.kind, TransactionKind::Malformed { .. }))
        );
        assert_eq!(fs::read(other.join("txn.json")).unwrap(), malformed);
    }

    #[test]
    fn repair_lock_can_promote_the_validated_staged_lock_explicitly() {
        let (tmp, repo) = tracked_repo();
        let target = LockShardLevels::new(2).unwrap();
        let transaction = simulated_txn(tmp.path(), &repo, target);

        let report = repo
            .maintenance()
            .repair_lock(&LockRepairRequest {
                choice: Some(RecoveryChoice::PromoteStaged),
                transaction: Some(txn_id(&transaction)),
            })
            .unwrap();

        assert!(report.is_complete());
        assert!(matches!(
            report,
            LockRepair::Recovered {
                choice: RecoveryChoice::PromoteStaged,
                ..
            }
        ));
        assert_eq!(
            LockStore::current_repository_shard_levels(repo.layout()).unwrap(),
            Some(target)
        );
        assert!(transaction.exists());
    }

    #[test]
    fn clean_lock_preserves_interrupted_recovery_state() {
        let (tmp, repo) = tracked_repo();
        let transaction = simulated_txn(tmp.path(), &repo, LockShardLevels::new(2).unwrap());

        let report = repo.maintenance().clean_lock().unwrap();

        assert!(report.unresolved);
        assert!(transaction.exists());
        assert!(!tmp.path().join("gat.lock").exists());
    }

    #[test]
    fn cleaning_scratch_preserves_recovery_candidates_beside_an_invalid_live_lock() {
        let (tmp, repo) = tracked_repo();
        let transaction = simulated_txn(tmp.path(), &repo, LockShardLevels::new(2).unwrap());
        let backup = fs::read(transaction.join("backup")).unwrap();
        fs::write(tmp.path().join("gat.lock"), b"corrupt live lock").unwrap();
        let scratch = transaction.parent().unwrap().join("disposable");
        fs::create_dir(&scratch).unwrap();

        let report = repo.maintenance().clean_lock().unwrap();

        assert_eq!(report.removed, 1);
        assert!(report.unresolved);
        assert!(!scratch.exists());
        assert_eq!(fs::read(transaction.join("backup")).unwrap(), backup);
        assert!(transaction.join("new").is_dir());
    }

    #[test]
    fn clean_lock_removes_completed_transaction_scratch() {
        let (tmp, repo) = tracked_repo();
        let transaction = simulated_txn(tmp.path(), &repo, LockShardLevels::new(2).unwrap());
        fs::rename(transaction.join("new"), tmp.path().join("gat.lock")).unwrap();

        let report = repo.maintenance().clean_lock().unwrap();

        assert!(!report.unresolved);
        assert_eq!(report.removed, 1);
        assert!(!transaction.exists());
    }

    #[test]
    fn repair_lock_reports_completed_scratch_without_removing_it() {
        let (tmp, repo) = tracked_repo();
        let transaction = simulated_txn(tmp.path(), &repo, LockShardLevels::new(2).unwrap());
        fs::rename(transaction.join("new"), tmp.path().join("gat.lock")).unwrap();

        let report = repo
            .maintenance()
            .repair_lock(&LockRepairRequest {
                choice: None,
                transaction: None,
            })
            .unwrap();

        assert!(matches!(report, LockRepair::CleanScratch { count: 1 }));
        assert!(transaction.exists());
    }

    #[test]
    fn clean_lock_serializes_with_a_concurrent_repo_lock_holder() {
        let (tmp, repo) = tracked_repo();
        let transaction = simulated_txn(tmp.path(), &repo, LockShardLevels::new(2).unwrap());
        fs::rename(transaction.join("new"), tmp.path().join("gat.lock")).unwrap();
        let guard = repo.acquire_repository_lock().unwrap();
        let root = tmp.path().to_path_buf();
        let progressed = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let progressed_writer = progressed.clone();
        let (start_tx, start_rx) = std::sync::mpsc::channel::<()>();
        let (attempted_tx, attempted_rx) = std::sync::mpsc::channel::<()>();
        let handle = std::thread::spawn(move || {
            start_rx.recv().unwrap();
            let repo = crate::test_harness::repository(&root);
            let report = repo.maintenance().clean_lock().unwrap();
            progressed_writer.store(true, std::sync::atomic::Ordering::SeqCst);
            report
        });

        gat_io::atomic_test_support::with_acquire_attempt_hook(
            handle.thread().id(),
            attempted_tx,
            || {
                start_tx.send(()).unwrap();
                attempted_rx
                    .recv_timeout(std::time::Duration::from_secs(5))
                    .expect("maintenance must reach the repository lock boundary");
            },
        );
        assert!(!progressed.load(std::sync::atomic::Ordering::SeqCst));
        drop(guard);

        let report = handle.join().unwrap();
        assert!(progressed.load(std::sync::atomic::Ordering::SeqCst));
        assert!(!report.unresolved);
        assert!(!transaction.exists());
    }

    #[test]
    fn repair_state_refuses_to_rewrite_a_newer_schema_database() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = crate::test_harness::repository(tmp.path());
        let db_path = tmp.path().join(".gat/state/state.sqlite3");
        fs::create_dir_all(db_path.parent().unwrap()).unwrap();
        let version = gat_io::state_current_schema_version_for_test() + 1;
        gat_io::state_set_schema_version_for_test(repo.layout(), version).unwrap();
        let before = fs::read(&db_path).unwrap();

        let report = repo.maintenance().repair_state().unwrap();

        assert!(matches!(report, StateRepair::NewerVersion { version: found } if found == version));
        assert_eq!(fs::read(&db_path).unwrap(), before);
    }

    #[test]
    fn failed_state_rebuild_preserves_the_live_database_and_removes_its_temp_file() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = crate::test_harness::repository(tmp.path());
        let db_path = tmp.path().join(".gat/state/state.sqlite3");
        fs::create_dir_all(db_path.parent().unwrap()).unwrap();
        // An uninitialized database requires a rebuild, even when older
        // released schemas are eligible for automatic migration.
        gat_io::state_set_schema_version_for_test(repo.layout(), 0).unwrap();
        let before = fs::read(&db_path).unwrap();
        fs::write(tmp.path().join("gat.lock"), "not a gat lock\n").unwrap();

        assert!(repo.maintenance().repair_state().is_err());
        assert_eq!(fs::read(&db_path).unwrap(), before);
        assert_eq!(count_stale_sidecars(repo.layout()).unwrap(), 0);
    }

    #[test]
    fn a_repository_that_cannot_be_locked_is_no_finding_of_any_domain() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = crate::test_harness::repository(tmp.path());
        fs::create_dir_all(tmp.path().join(".gat/state/sync.lock")).unwrap();
        let maintenance = repo.maintenance();
        let request = LockRepairRequest {
            choice: None,
            transaction: None,
        };
        for error in [
            maintenance.repair_lock(&request).map(drop).unwrap_err(),
            maintenance.clean_lock().map(drop).unwrap_err(),
            maintenance.repair_state().map(drop).unwrap_err(),
            maintenance.clean_state().map(drop).unwrap_err(),
            maintenance.repair_git().map(drop).unwrap_err(),
            maintenance.clean_git().map(drop).unwrap_err(),
        ] {
            assert!(matches!(
                error.kind(),
                MaintenanceErrorKind::RepositoryAccess(
                    crate::RepositoryAccessFailureKind::Filesystem(_)
                )
            ));
        }
    }

    #[test]
    fn inspect_state_reports_a_wrong_filesystem_type_as_unreadable() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = crate::test_harness::repository(tmp.path());
        fs::create_dir_all(tmp.path().join(".gat/state/state.sqlite3")).unwrap();

        let report = repo.inspection().state().unwrap();

        assert!(matches!(report.db, StateDbState::Unreadable(_)));
    }

    #[test]
    fn repair_state_leaves_an_already_healthy_database_untouched() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = crate::test_harness::repository(tmp.path());
        let mut store = StateStore::open(repo.layout()).unwrap();
        crate::test_support::refresh_desired_index(&repo, &mut store).unwrap();
        drop(store);
        let db_path = tmp.path().join(".gat/state/state.sqlite3");
        let before = fs::read(&db_path).unwrap();

        let report = repo.maintenance().repair_state().unwrap();

        assert!(matches!(
            report,
            StateRepair::AlreadyValid {
                validation_required: false
            }
        ));
        assert_eq!(fs::read(&db_path).unwrap(), before);
    }

    #[test]
    fn destructive_state_rebuild_marks_provenance_for_validation() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = crate::test_harness::repository(tmp.path());

        let report = repo.maintenance().repair_state().unwrap();

        assert!(matches!(report, StateRepair::Rebuilt));
        assert!(
            StateStore::open(repo.layout())
                .unwrap()
                .validation_required()
        );
        let inspect = repo.inspection().state().unwrap();
        assert!(matches!(
            inspect.db,
            StateDbState::Healthy {
                validation_required: true
            }
        ));
    }

    #[test]
    fn clean_state_serializes_with_a_concurrent_repo_lock_holder() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = crate::test_harness::repository(tmp.path());
        let db_path = tmp.path().join(".gat/state/state.sqlite3");
        fs::create_dir_all(db_path.parent().unwrap()).unwrap();
        gat_io::state_create_stale_sidecar_for_test(repo.layout()).unwrap();
        let guard = repo.acquire_repository_lock().unwrap();
        let root = tmp.path().to_path_buf();
        let progressed = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let progressed_writer = progressed.clone();
        let (start_tx, start_rx) = std::sync::mpsc::channel::<()>();
        let (attempted_tx, attempted_rx) = std::sync::mpsc::channel::<()>();
        let handle = std::thread::spawn(move || {
            start_rx.recv().unwrap();
            let repo = crate::test_harness::repository(&root);
            let report = repo.maintenance().clean_state().unwrap();
            progressed_writer.store(true, std::sync::atomic::Ordering::SeqCst);
            report
        });

        gat_io::atomic_test_support::with_acquire_attempt_hook(
            handle.thread().id(),
            attempted_tx,
            || {
                start_tx.send(()).unwrap();
                attempted_rx
                    .recv_timeout(std::time::Duration::from_secs(5))
                    .expect("maintenance must reach the repository lock boundary");
            },
        );
        assert!(!progressed.load(std::sync::atomic::Ordering::SeqCst));
        drop(guard);

        let report = handle.join().unwrap();
        assert!(progressed.load(std::sync::atomic::Ordering::SeqCst));
        assert_eq!(report.removed, 1);
    }
}
