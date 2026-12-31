//! Read-only inspection of the live lock and interrupted reshape
//! transactions, plus the explicit recovery and cleanup entry points.

use super::persistence::OnDiskShape;
use super::reshape_record::{TransactionDir, transaction_directories};
use super::{LockError, LockShardLevels, ReshapeRecoveryChoice, Result, ValidatedLock};
use std::path::Path;

/// The live lock and every reshape transaction found beside it.
#[derive(Debug)]
pub struct LockMaintenanceState {
    pub live: LiveLockState,
    pub transactions: Vec<ReshapeTransactionState>,
}

/// The state of the live `gat.lock`.
#[derive(Debug)]
pub enum LiveLockState {
    /// There is no live lock file or populated shard directory.
    Missing,
    /// A complete lock that loads and validates.
    Valid {
        shard_levels: LockShardLevels,
        entries: usize,
    },
    /// Something exists at the live path but is not a valid lock.
    Invalid { reason: LiveLockInvalidReason },
}

/// Why the live lock is invalid.
#[derive(Debug)]
pub enum LiveLockInvalidReason {
    /// Observing or loading it failed.
    LoadFailed(LockError),
    /// A shard directory holding no shard file while a reshape needs attention.
    NeitherFileNorShardTree,
}

/// One reshape transaction directory, by its semantic id.
#[derive(Debug)]
pub struct ReshapeTransactionState {
    pub id: String,
    pub kind: ReshapeTransactionKind,
}

/// What a reshape transaction directory holds.
#[derive(Debug)]
pub enum ReshapeTransactionKind {
    /// Unrecorded scratch from staging or an atomic removal. No live lock
    /// depends on this directory for recovery.
    ScratchOnly,
    /// A record that does not decode, so it names no recovery candidates.
    Malformed { source: serde_json::Error },
    /// A valid prepared record and its recovery candidates.
    Prepared(Box<PreparedReshapeState>),
}

/// A prepared transaction's two recovery candidates and their combined
/// classification.
#[derive(Debug)]
pub struct PreparedReshapeState {
    pub backup: RecoveryCandidateState,
    pub staged: RecoveryCandidateState,
    pub status: PreparedReshapeStatus,
}

/// One recovery candidate and whether it would be safe to adopt.
#[derive(Debug)]
pub struct RecoveryCandidateState {
    pub choice: ReshapeRecoveryChoice,
    pub outcome: RecoveryCandidateOutcome,
}

impl RecoveryCandidateState {
    /// Whether the candidate has its recorded shape and loads cleanly.
    #[must_use]
    pub const fn is_valid(&self) -> bool {
        matches!(self.outcome, RecoveryCandidateOutcome::Valid { .. })
    }
}

/// The validation outcome of one recovery candidate.
#[derive(Debug)]
pub enum RecoveryCandidateOutcome {
    /// The candidate has its recorded shape and loads cleanly.
    Valid {
        shard_levels: LockShardLevels,
        entries: usize,
    },
    /// The candidate cannot be adopted.
    Invalid(CandidateInvalidReason),
}

/// Why a recovery candidate cannot be adopted.
#[derive(Debug)]
pub enum CandidateInvalidReason {
    /// Nothing exists at the candidate path.
    Missing,
    /// Its shape differs from the one recorded for it.
    ShapeMismatch,
    /// It has the recorded shape but does not load.
    LoadFailed(LockError),
    /// Its shape could not be observed.
    ShapeUnreadable(LockError),
}

/// The combined classification of a prepared transaction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PreparedReshapeStatus {
    /// The live lock is valid and was never moved aside; the scratch is
    /// disposable.
    CleanablePrepared,
    /// The live lock is valid and the backup remains; the commit completed
    /// but was not cleaned up.
    CompletedNotCleaned,
    /// The live lock is unusable and exactly one candidate is valid.
    RecoveryRequired,
    /// The live lock is unusable and both candidates are valid, so the
    /// choice is the operator's.
    AmbiguousRecovery,
    /// The live lock is unusable and neither candidate is valid.
    CorruptRecoveryState,
}

pub(super) fn inspect_live(root: &Path) -> Result<LiveLockState> {
    read_live(root).map(|(state, _)| state)
}

fn read_live(root: &Path) -> Result<(LiveLockState, Option<ValidatedLock>)> {
    // Discovery rechecks the live path after scanning for pending reshapes.
    // A preliminary existence check could mistake the gap between renames
    // for an empty lock if the writer finishes and cleans up its record.
    let (levels, lock) = match super::persistence::read_with_levels(root) {
        Ok(read) => read,
        Err(error) => {
            if !super::persistence::is_present(&root.join("gat.lock"))? {
                return Ok((LiveLockState::Missing, None));
            }
            let reason = match super::persistence::on_disk_shape_at(&root.join("gat.lock")) {
                Ok(None) => LiveLockInvalidReason::NeitherFileNorShardTree,
                _ => LiveLockInvalidReason::LoadFailed(error),
            };
            return Ok((LiveLockState::Invalid { reason }, None));
        }
    };
    let state = match levels {
        Some(shard_levels) => LiveLockState::Valid {
            shard_levels,
            entries: lock.len(),
        },
        None => LiveLockState::Missing,
    };
    Ok((state, Some(lock)))
}

pub(super) fn inspect(root: &Path) -> Result<(LockMaintenanceState, Option<ValidatedLock>)> {
    let (live, mut lock) = read_live(root)?;
    let mut transactions = Vec::new();
    let live_intact = matches!(live, LiveLockState::Valid { .. });
    for txn in transaction_directories(root)? {
        transactions.push(inspect_transaction(&txn?, live_intact)?);
    }
    transactions.sort_by(|a, b| a.id.cmp(&b.id));

    // A record may have appeared since discovery. Never expose an empty
    // desired set alongside an interrupted or malformed transaction.
    if matches!(live, LiveLockState::Missing)
        && transactions
            .iter()
            .any(|txn| !matches!(txn.kind, ReshapeTransactionKind::ScratchOnly))
    {
        lock = None;
    }
    Ok((LockMaintenanceState { live, transactions }, lock))
}

pub(super) fn recover(
    root: &Path,
    transaction_id: &str,
    choice: ReshapeRecoveryChoice,
) -> Result<()> {
    super::persistence::recover_prepared_reshape(root, transaction_id, choice)
}

pub(super) fn clean(root: &Path) -> Result<usize> {
    super::persistence::clean_disposable_reshape_scratch(root)
}

fn inspect_transaction(txn: &TransactionDir, live_intact: bool) -> Result<ReshapeTransactionState> {
    let state = |kind| ReshapeTransactionState { id: txn.id(), kind };
    let record = match txn.read_record() {
        Ok(Some(record)) => record,
        Ok(None) => return Ok(state(ReshapeTransactionKind::ScratchOnly)),
        Err(LockError::Persistence(super::PersistenceError::TxnRecordMalformed {
            source, ..
        })) => return Ok(state(ReshapeTransactionKind::Malformed { source })),
        Err(error) => return Err(error),
    };

    let backup = inspect_candidate(
        &txn.backup_path(),
        record.source_shape,
        ReshapeRecoveryChoice::RestoreBackup,
    );
    let staged = inspect_candidate(
        &txn.staging_path(),
        record.target_shape,
        ReshapeRecoveryChoice::PromoteStaged,
    );
    let status = classify_prepared(live_intact, &backup, &staged);
    Ok(state(ReshapeTransactionKind::Prepared(Box::new(
        PreparedReshapeState {
            backup,
            staged,
            status,
        },
    ))))
}

fn inspect_candidate(
    path: &Path,
    expected_shape: OnDiskShape,
    choice: ReshapeRecoveryChoice,
) -> RecoveryCandidateState {
    let outcome = match super::persistence::on_disk_shape_at(path) {
        Ok(None) => RecoveryCandidateOutcome::Invalid(CandidateInvalidReason::Missing),
        Ok(Some(found)) if found != expected_shape => {
            RecoveryCandidateOutcome::Invalid(CandidateInvalidReason::ShapeMismatch)
        }
        Ok(Some(_)) => match super::persistence::read_shape_at(path, expected_shape) {
            Ok(lock) => RecoveryCandidateOutcome::Valid {
                shard_levels: expected_shape.shard_levels(),
                entries: lock.len(),
            },
            Err(err) => RecoveryCandidateOutcome::Invalid(CandidateInvalidReason::LoadFailed(err)),
        },
        Err(err) => RecoveryCandidateOutcome::Invalid(CandidateInvalidReason::ShapeUnreadable(err)),
    };
    RecoveryCandidateState { choice, outcome }
}

const fn classify_prepared(
    live_intact: bool,
    backup: &RecoveryCandidateState,
    staged: &RecoveryCandidateState,
) -> PreparedReshapeStatus {
    if live_intact {
        if backup.is_valid() {
            PreparedReshapeStatus::CompletedNotCleaned
        } else {
            PreparedReshapeStatus::CleanablePrepared
        }
    } else {
        match (backup.is_valid(), staged.is_valid()) {
            (true, true) => PreparedReshapeStatus::AmbiguousRecovery,
            (true, false) | (false, true) => PreparedReshapeStatus::RecoveryRequired,
            (false, false) => PreparedReshapeStatus::CorruptRecoveryState,
        }
    }
}
