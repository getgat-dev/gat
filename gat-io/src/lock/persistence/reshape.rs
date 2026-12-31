//! Crash-safe `gat.lock` reshaping. A replacement is staged and verified
//! outside the live path before publishing a durable transaction record.
//! The first rename moves the old lock aside, and the second promotes the
//! replacement. An empty sharded lock needs only the first rename.
//!
//! Ordinary reads that find the live path missing call
//! [`fail_if_pending_reshape`], so an interrupted reshape fails closed
//! instead of reading as an empty lock. Reads never repair: restoring or
//! promoting an interrupted transaction is left to explicit maintenance
//! ([`recover_prepared_reshape`]). The only automatic cleanup,
//! [`cleanup_completed_reshape`], discards scratch proven harmless and
//! cannot restore a live path.

#[cfg(any(test, feature = "test-support"))]
use super::Lock;
use super::publish::{save_file_atomic, save_shard_tree};
use super::{
    LockError, LockShardLevels, OnDiskShape, PersistenceError, ReshapeRecoveryChoice, Result,
    is_present, on_disk_shape_at, read_shape_at, shard, sync_directory,
};
use crate::directory_sync::DirectorySync;
use crate::lock::maintenance::inspect_live;
use crate::lock::reshape_record::{
    TransactionDir, TxnRecord, reshape_root, transaction_directories,
};
use crate::lock::{LiveLockInvalidReason, LiveLockState, OnDiskKind, ValidatedLock};
use gat_core::lock::Entry;
use gat_core::lock::validated::OrderedEntries;
use std::path::{Path, PathBuf};

/// Compare in path order without materializing a second lock or path index.
fn same_entries(staged: &ValidatedLock, expected: &OrderedEntries<'_>) -> bool {
    staged
        .ordered_entries(None)
        .eq(expected.rows().map(Entry::as_borrowed))
}

/// Transactionally replace the live `<root>/gat.lock`, which the caller
/// observed in `source_shape` under the repository lock, with `lock` in the
/// shape `target` calls for. The live path changes only by atomic rename
/// after all replacement bytes have been written and verified.
///
/// # Errors
///
/// Fails when the staged copy does not match `lock`, a rename fails, `.gat` is
/// a separate mount, or a leftover transaction needs explicit recovery. The
/// old lock stays live unless restoring it after a failed promotion also
/// fails, which leaves the transaction for explicit recovery.
pub(super) fn reshape_transactional(
    root: &Path,
    lock: &OrderedEntries<'_>,
    source_shape: OnDiskShape,
    target: LockShardLevels,
) -> Result<()> {
    cleanup_completed_reshape(root)?;
    let target_shape = OnDiskShape::for_levels(target);
    let (txn, staged) = prepare_and_commit_first_rename(root, lock, source_shape, target_shape)?;
    if let Some(staged) = staged {
        promote_or_restore(root, &txn, &staged)?;
    }
    // The change is committed even if cleanup has to finish later. Keep the
    // backup unless the promotion is known to survive a power loss.
    if DirectorySync::Required.sync(root).is_ok() {
        let _ = txn.remove();
    }
    Ok(())
}

/// Prepare any replacement, then move the live lock aside. Return the
/// transaction and the staged path if a second rename is needed. On failure
/// the live lock is still in place, so the transaction is discarded.
fn prepare_and_commit_first_rename(
    root: &Path,
    lock: &OrderedEntries<'_>,
    source_shape: OnDiskShape,
    target_shape: OnDiskShape,
) -> Result<(TransactionDir, Option<PathBuf>)> {
    let txn = TransactionDir::create(root)?;
    // Zero shards have no physical depth. Moving the old lock aside commits
    // the empty set atomically. No recovery record is needed on either side
    // of that rename, and the transaction directory is disposable throughout.
    let removes_lock =
        matches!(target_shape, OnDiskShape::Sharded(_)) && lock.rows().next().is_none();
    let prepare = || {
        let staged = if removes_lock {
            None
        } else {
            Some(stage_replacement(
                root,
                &txn,
                lock,
                source_shape,
                target_shape,
            )?)
        };
        let live = root.join("gat.lock");
        crate::atomic::rename(&live, &txn.backup_path()).map_err(|source| match source.kind() {
            // An overlay filesystem can refuse to move a directory.
            std::io::ErrorKind::CrossesDevices => PersistenceError::ReshapeAcrossMounts.into(),
            _ => LockError::io("moving aside", &live, source),
        })?;
        Ok(staged)
    };
    match prepare() {
        Ok(staged) => Ok((txn, staged)),
        Err(error) => {
            let _ = txn.remove();
            Err(error)
        }
    }
}

/// Stage and verify the complete replacement, then record the transaction.
/// Everything is durable before the caller touches the live path.
fn stage_replacement(
    root: &Path,
    txn: &TransactionDir,
    lock: &OrderedEntries<'_>,
    source_shape: OnDiskShape,
    target_shape: OnDiskShape,
) -> Result<PathBuf> {
    let staging_path = txn.staging_path();
    match target_shape {
        OnDiskShape::Flat => save_file_atomic(lock, &staging_path)?,
        OnDiskShape::Sharded(levels) => {
            save_shard_tree(lock, &staging_path, levels)?;
            shard::sync_directories(&staging_path)?;
        }
    }

    let staged_shape = on_disk_shape_at(&staging_path)?;
    if staged_shape != Some(target_shape) {
        return Err(PersistenceError::StagedShapeMismatch {
            staging_path,
            actual: staged_shape.map(OnDiskShape::shard_levels),
            expected: target_shape.shard_levels(),
        }
        .into());
    }
    let staged_lock = read_shape_at(&staging_path, target_shape).map_err(|err| {
        PersistenceError::StagedLockInvalid {
            staging_path: staging_path.clone(),
            source: Box::new(err),
        }
    })?;
    if !same_entries(&staged_lock, lock) {
        return Err(PersistenceError::StagedOidMapMismatch { staging_path }.into());
    }

    txn.write_record(&TxnRecord {
        source_shape,
        target_shape,
    })?;
    for directory in [txn.path(), &reshape_root(root), &root.join(".gat")] {
        sync_directory(directory)?;
    }
    Ok(staging_path)
}

/// Promote the staged replacement to the vacated live path. If that fails,
/// move the old lock back and report the original error.
fn promote_or_restore(root: &Path, txn: &TransactionDir, staged: &Path) -> Result<()> {
    let live = root.join("gat.lock");
    let Err(source) = crate::atomic::rename(staged, &live) else {
        return Ok(());
    };
    // Never replace a lock that another program put there meanwhile.
    if matches!(is_present(&live), Ok(false))
        && crate::atomic::rename(&txn.backup_path(), &live).is_ok()
        && DirectorySync::Required.sync(root).is_ok()
    {
        let _ = txn.remove();
    }
    Err(LockError::io("promoting", staged, source))
}

/// Test-only crash immediately after moving the live lock aside, before
/// any staged replacement is promoted or scratch is cleaned up.
///
/// # Panics
///
/// Panics if there is no live lock to reshape.
#[cfg(any(test, feature = "test-support"))]
pub fn simulate_crash_after_first_rename(
    root: &Path,
    lock: &Lock,
    target_levels: LockShardLevels,
) -> Result<()> {
    let source_shape = super::on_disk_shape(root)?.expect("a live lock to reshape");
    let target_shape = OnDiskShape::for_levels(target_levels);
    prepare_and_commit_first_rename(root, &lock.ordered_entries(), source_shape, target_shape)?;
    Ok(())
}

/// Before reshaping or removing the last lock file, discard unrecorded
/// scratch and fully committed transactions. Otherwise a completed record
/// would make a later empty lock look interrupted. Never run on reads.
///
/// Incapable of restoring a missing live path: a transaction interrupted
/// between the commit renames is preserved and reported.
pub fn cleanup_completed_reshape(root: &Path) -> Result<()> {
    let mut transactions = transaction_directories(root)?.peekable();
    if transactions.peek().is_none() {
        return Ok(());
    }
    let live_valid = match inspect_live(root)? {
        LiveLockState::Valid { .. } => true,
        LiveLockState::Missing => false,
        LiveLockState::Invalid {
            reason: LiveLockInvalidReason::LoadFailed(error),
        } => return Err(error),
        LiveLockState::Invalid { .. } => {
            return Err(LockError::UnsupportedOnDiskKind {
                path: root.join("gat.lock"),
                kind: OnDiskKind::Directory,
            });
        }
    };
    for txn in transactions {
        let txn = txn?;
        if txn.read_record()?.is_some() && !live_valid {
            let record_path = txn.record_path();
            let live_path = root.join("gat.lock");
            let backup_path = txn.backup_path();
            return Err(if is_present(&backup_path)? {
                PersistenceError::ReshapeInterruptedAfterBackup {
                    record_path,
                    live_path,
                    backup_path,
                }
            } else {
                PersistenceError::ReshapeInterruptedLiveMissing {
                    record_path,
                    live_path,
                }
            }
            .into());
        }
        txn.remove()?;
    }
    Ok(())
}

/// Remove unrecorded scratch (including committed empty locks) and prepared
/// transactions with an intact live lock. Interrupted or malformed
/// transactions are preserved for explicit inspection and recovery.
pub fn clean_disposable_reshape_scratch(root: &Path) -> Result<usize> {
    let mut transactions = transaction_directories(root)?.peekable();
    if transactions.peek().is_none() {
        return Ok(0);
    }
    let mut removed = 0usize;
    let live_valid = matches!(inspect_live(root)?, LiveLockState::Valid { .. });
    for txn in transactions {
        let txn = txn?;
        let disposable = match txn.read_record() {
            Ok(record) => record.is_none() || live_valid,
            Err(LockError::Persistence(PersistenceError::TxnRecordMalformed { .. })) => false,
            Err(error) => return Err(error),
        };
        if disposable {
            txn.remove()?;
            removed += 1;
        }
    }
    Ok(removed)
}

/// Explicit maintenance-only interrupted-reshape recovery: validate the
/// chosen `choice` candidate independently, then promote it to the live
/// `gat.lock` path. Never guesses a choice for the caller. Anything but a
/// valid lock at the live path, including a symlink, is moved into the
/// transaction directory unread; a valid live lock is never displaced.
///
/// The transaction directory stays behind for `clean`, which recognizes a
/// record with a valid live lock as disposable: `repair` restores
/// correctness and `clean` discards leftovers.
pub fn recover_prepared_reshape(
    root: &Path,
    transaction_id: &str,
    choice: ReshapeRecoveryChoice,
) -> Result<()> {
    let txn = TransactionDir::open(root, transaction_id)?;
    let record = txn.read_record()?.ok_or_else(|| {
        LockError::io(
            "reading",
            txn.record_path(),
            std::io::Error::from(std::io::ErrorKind::NotFound),
        )
    })?;

    let live_path = root.join("gat.lock");
    if matches!(inspect_live(root)?, LiveLockState::Valid { .. }) {
        return Err(PersistenceError::LiveAlreadyValid { live_path }.into());
    }

    let (candidate_path, expected_shape) = match choice {
        ReshapeRecoveryChoice::RestoreBackup => (txn.backup_path(), record.source_shape),
        ReshapeRecoveryChoice::PromoteStaged => (txn.staging_path(), record.target_shape),
    };
    let detected = on_disk_shape_at(&candidate_path)?;
    if detected != Some(expected_shape) {
        return Err(PersistenceError::CandidateShapeMismatch {
            candidate_path,
            actual: detected.map(OnDiskShape::shard_levels),
            expected: expected_shape.shard_levels(),
        }
        .into());
    }
    read_shape_at(&candidate_path, expected_shape).map_err(|err| {
        PersistenceError::CandidateInvalid {
            candidate_path: candidate_path.clone(),
            source: Box::new(err),
        }
    })?;
    if is_present(&live_path)? {
        let displaced_live = txn.path().join("replaced-live");
        if is_present(&displaced_live)? {
            return Err(PersistenceError::DisplacedLiveAlreadyExists { displaced_live }.into());
        }
        crate::atomic::rename(&live_path, &displaced_live)
            .map_err(|source| LockError::io("moving aside", &live_path, source))?;
    }
    crate::atomic::rename(&candidate_path, &live_path)
        .map_err(|source| LockError::io("promoting", &candidate_path, source))?;
    crate::atomic::sync_dir(root);
    Ok(())
}

/// Read-only check run by every live-lock read entry point once it found
/// the live path missing: fail closed when a reshape transaction may be
/// responsible, without changing anything on disk.
///
/// A durable record proves a live representation existed when the
/// transaction was prepared, so with the live path missing it is never
/// "nothing tracked", whether or not the backup exists yet. Scratch without
/// a record needs no recovery, including after an atomic removal.
pub fn fail_if_pending_reshape(root: &Path) -> Result<()> {
    for txn in transaction_directories(root)? {
        let txn = txn?;
        if txn.read_record()?.is_some() {
            return Err(PersistenceError::ReshapeInterruptedLiveMissing {
                record_path: txn.record_path(),
                live_path: root.join("gat.lock"),
            }
            .into());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lock::persistence::load;
    use crate::lock::persistence::tests::save;
    use crate::lock::{
        Entry, LiveLockInvalidReason, LiveLockState, PreparedReshapeStatus, ReshapeTransactionKind,
        maintenance::inspect,
    };

    fn sample_lock() -> Lock {
        Lock {
            entries: vec![
                Entry {
                    path: gat_core::lexical_path::GatPath::parse_canonical("a.bin").unwrap(),
                    oid: gat_core::oid::Oid::from_hex(&"a".repeat(64)).unwrap(),
                },
                Entry {
                    path: gat_core::lexical_path::GatPath::parse_canonical("dir/b.bin").unwrap(),
                    oid: gat_core::oid::Oid::from_hex(&"b".repeat(64)).unwrap(),
                },
                Entry {
                    path: gat_core::lexical_path::GatPath::parse_canonical("dir/c.bin").unwrap(),
                    oid: gat_core::oid::Oid::from_hex(&"c".repeat(64)).unwrap(),
                },
            ],
        }
    }

    /// Reshape from the shape currently on disk.
    fn reshape(root: &Path, lock: &Lock, target: LockShardLevels) -> Result<()> {
        let source = super::super::on_disk_shape(root)?.unwrap();
        reshape_transactional(root, &lock.ordered_entries(), source, target)
    }

    fn oids(lock: &Lock) -> std::collections::BTreeMap<String, String> {
        lock.entries
            .iter()
            .map(|e: &Entry| (e.path.to_string(), e.oid.to_hex()))
            .collect()
    }

    #[test]
    fn staged_comparison_checks_paths_and_oids_in_both_shapes() {
        let mut expected = sample_lock();
        assert!(expected.entries.len() >= 2);
        expected
            .entries
            .sort_unstable_by(|a, b| b.path.cmp(&a.path));
        let ordered = expected.ordered_entries();
        for shape in [
            OnDiskShape::Flat,
            OnDiskShape::Sharded(LockShardLevels::new(1).unwrap()),
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let matches = |lock: &Lock| {
                save(lock, tmp.path(), shape.shard_levels()).unwrap();
                let staged = read_shape_at(&tmp.path().join("gat.lock"), shape).unwrap();
                same_entries(&staged, &ordered)
            };
            let mut staged = expected.clone();
            assert!(matches(&staged));
            let original = staged.entries[0].oid;
            staged.entries[0].oid = gat_core::oid::Oid::from_bytes([17; 32]);
            assert!(!matches(&staged));
            staged.entries[0].oid = original;
            staged.entries.pop();
            assert!(!matches(&staged));
        }
    }

    #[test]
    fn reshape_transactional_flat_to_sharded_preserves_entries_and_cleans_up_scratch_space() {
        let tmp = tempfile::tempdir().unwrap();
        let lock = sample_lock();
        save(
            &lock,
            tmp.path(),
            crate::lock::LockShardLevels::new(0).unwrap(),
        )
        .unwrap();

        reshape(
            tmp.path(),
            &lock,
            crate::lock::LockShardLevels::new(2).unwrap(),
        )
        .unwrap();

        assert_eq!(
            on_disk_shape_at(&tmp.path().join("gat.lock")).unwrap(),
            Some(OnDiskShape::Sharded(
                crate::lock::LockShardLevels::new(2).unwrap()
            ))
        );
        assert_eq!(oids(&load(tmp.path()).unwrap()), oids(&lock));
        assert!(
            std::fs::read_dir(reshape_root(tmp.path())).map_or(true, |mut it| it.next().is_none()),
            "committed reshape must leave no scratch space behind"
        );
    }

    #[test]
    fn reshape_transactional_sharded_to_flat_preserves_entries() {
        let tmp = tempfile::tempdir().unwrap();
        let lock = sample_lock();
        save(
            &lock,
            tmp.path(),
            crate::lock::LockShardLevels::new(1).unwrap(),
        )
        .unwrap();

        reshape(
            tmp.path(),
            &lock,
            crate::lock::LockShardLevels::new(0).unwrap(),
        )
        .unwrap();

        assert_eq!(
            on_disk_shape_at(&tmp.path().join("gat.lock")).unwrap(),
            Some(OnDiskShape::Flat)
        );
        assert_eq!(oids(&load(tmp.path()).unwrap()), oids(&lock));
    }

    #[test]
    fn reshape_transactional_between_two_sharded_depths_preserves_entries() {
        let tmp = tempfile::tempdir().unwrap();
        let lock = sample_lock();
        save(
            &lock,
            tmp.path(),
            crate::lock::LockShardLevels::new(1).unwrap(),
        )
        .unwrap();

        reshape(
            tmp.path(),
            &lock,
            crate::lock::LockShardLevels::new(2).unwrap(),
        )
        .unwrap();

        assert_eq!(
            on_disk_shape_at(&tmp.path().join("gat.lock")).unwrap(),
            Some(OnDiskShape::Sharded(
                crate::lock::LockShardLevels::new(2).unwrap()
            ))
        );
        assert_eq!(oids(&load(tmp.path()).unwrap()), oids(&lock));
    }

    #[test]
    fn reshaping_to_zero_shards_removes_the_live_lock() {
        let target = LockShardLevels::new(2).unwrap();
        let empty = Lock::default();
        for (source, original) in [
            (LockShardLevels::FLAT, Lock::default()),
            (LockShardLevels::FLAT, sample_lock()),
            (LockShardLevels::new(1).unwrap(), sample_lock()),
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let root = tmp.path();
            save(&original, root, source).unwrap();
            reshape(root, &empty, target).unwrap();

            assert!(!root.join("gat.lock").exists());
            let (report, view) = inspect(root).unwrap();
            assert!(matches!(report.live, LiveLockState::Missing));
            assert!(report.transactions.is_empty());
            assert!(view.unwrap().is_empty());
        }
    }

    #[test]
    fn interrupted_cleanup_of_zero_shards_leaves_only_disposable_scratch() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        save(&sample_lock(), root, LockShardLevels::new(1).unwrap()).unwrap();
        simulate_crash_after_first_rename(root, &Lock::default(), LockShardLevels::new(2).unwrap())
            .unwrap();

        assert!(super::super::on_disk_shape(root).unwrap().is_none());
        assert!(load(root).unwrap().entries.is_empty());
        let (report, view) = inspect(root).unwrap();
        assert!(view.unwrap().is_empty());
        assert_eq!(report.transactions.len(), 1);
        assert!(matches!(
            report.transactions[0].kind,
            ReshapeTransactionKind::ScratchOnly
        ));
        let txn = reshape_root(root).join(&report.transactions[0].id);
        assert!(txn.join("backup").is_dir());
        assert_eq!(clean_disposable_reshape_scratch(root).unwrap(), 1);
        assert!(!txn.exists());
        assert!(load(root).unwrap().entries.is_empty());
    }

    /// Write a prepared `<txn>/txn.json` record without running
    /// [`reshape_transactional`], so each recovery test can hand-place the
    /// disk state of a crash at one exact point.
    fn write_prepared_txn(
        root: &Path,
        source_shape: OnDiskShape,
        target_shape: OnDiskShape,
    ) -> (PathBuf, PathBuf, PathBuf) {
        let txn_dir = reshape_root(root).join("txn-under-test");
        std::fs::create_dir_all(&txn_dir).unwrap();
        let txn = TransactionDir::open(root, "txn-under-test").unwrap();
        txn.write_record(&TxnRecord {
            source_shape,
            target_shape,
        })
        .unwrap();
        (txn_dir, txn.staging_path(), txn.backup_path())
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_transaction_namespace_never_exposes_external_scratch_to_cleanup() {
        let root = tempfile::tempdir().unwrap();
        let external = tempfile::tempdir().unwrap();
        let payload = external.path().join("scratch/backup");
        std::fs::create_dir_all(payload.parent().unwrap()).unwrap();
        std::fs::write(&payload, b"preserve recovery data").unwrap();
        let namespace = reshape_root(root.path());
        std::fs::create_dir_all(namespace.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(external.path(), &namespace).unwrap();
        assert!(clean_disposable_reshape_scratch(root.path()).is_err());
        assert!(cleanup_completed_reshape(root.path()).is_err());
        assert!(fail_if_pending_reshape(root.path()).is_err());
        assert!(crate::lock::maintenance::inspect(root.path()).is_err());
        assert_eq!(std::fs::read(&payload).unwrap(), b"preserve recovery data");
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_record_is_never_treated_as_disposable_scratch() {
        for dangling in [false, true] {
            let root = tempfile::tempdir().unwrap();
            let (txn, _, backup) =
                write_prepared_txn(root.path(), OnDiskShape::Flat, OnDiskShape::Flat);
            save_file_atomic(&sample_lock().ordered_entries(), &backup).unwrap();
            let record = txn.join("txn.json");
            let target = root.path().join("record-target");
            std::fs::rename(&record, &target).unwrap();
            if dangling {
                std::fs::remove_file(&target).unwrap();
            }
            std::os::unix::fs::symlink(&target, &record).unwrap();
            assert!(clean_disposable_reshape_scratch(root.path()).is_err());
            assert!(cleanup_completed_reshape(root.path()).is_err());
            assert!(fail_if_pending_reshape(root.path()).is_err());
            assert!(backup.is_file());
            assert!(std::fs::symlink_metadata(&record).unwrap().is_symlink());
        }
    }

    const FLAT_RECORD: &str = r#"{"source_shape":"Flat","target_shape":"Flat"}"#;

    #[test]
    fn explicit_recovery_rejects_absolute_and_parent_traversing_transaction_ids() {
        let root = tempfile::tempdir().unwrap();
        let outside = root.path().join("outside");
        std::fs::create_dir(&outside).unwrap();
        std::fs::create_dir_all(reshape_root(root.path())).unwrap();
        let backup = outside.join("backup");
        save_file_atomic(&sample_lock().ordered_entries(), &backup).unwrap();
        std::fs::write(outside.join("txn.json"), FLAT_RECORD).unwrap();
        for id in [outside.to_str().unwrap(), "../../outside", "..", "a/", ""] {
            assert!(matches!(
                recover_prepared_reshape(root.path(), id, ReshapeRecoveryChoice::RestoreBackup),
                Err(LockError::Persistence(
                    PersistenceError::InvalidTransactionId { .. }
                ))
            ));
            assert!(backup.is_file());
            assert!(!root.path().join("gat.lock").exists());
        }
    }

    #[cfg(unix)]
    #[test]
    fn explicit_recovery_rejects_a_symlinked_transaction_directory() {
        let root = tempfile::tempdir().unwrap();
        let external = tempfile::tempdir().unwrap();
        let namespace = reshape_root(root.path());
        std::fs::create_dir_all(&namespace).unwrap();
        let txn = namespace.join("linked");
        std::os::unix::fs::symlink(external.path(), &txn).unwrap();
        save_file_atomic(&sample_lock().ordered_entries(), &txn.join("backup")).unwrap();
        std::fs::write(txn.join("txn.json"), FLAT_RECORD).unwrap();
        assert!(
            recover_prepared_reshape(root.path(), "linked", ReshapeRecoveryChoice::RestoreBackup)
                .is_err()
        );
        assert!(external.path().join("backup").is_file());
        assert!(!root.path().join("gat.lock").exists());
    }

    #[test]
    fn cleanup_preserves_undecodable_records_beside_a_valid_lock() {
        let tmp = tempfile::tempdir().unwrap();
        save(&sample_lock(), tmp.path(), LockShardLevels::FLAT).unwrap();
        let (txn_dir, _, _) = write_prepared_txn(tmp.path(), OnDiskShape::Flat, OnDiskShape::Flat);
        let record_path = txn_dir.join("txn.json");
        let malformed = br#"{"source_shape":"Flat"}"#;
        std::fs::write(&record_path, malformed).unwrap();
        let scratch = txn_dir.parent().unwrap().join("disposable");
        std::fs::create_dir(&scratch).unwrap();

        assert_eq!(clean_disposable_reshape_scratch(tmp.path()).unwrap(), 1);
        assert!(!scratch.exists());
        assert!(cleanup_completed_reshape(tmp.path()).is_err());
        assert_eq!(std::fs::read(&record_path).unwrap(), malformed);
    }

    #[test]
    fn recovery_survives_moving_the_repository() {
        for choice in [
            ReshapeRecoveryChoice::RestoreBackup,
            ReshapeRecoveryChoice::PromoteStaged,
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let before = tmp.path().join("before");
            let after = tmp.path().join("after");
            std::fs::create_dir(&before).unwrap();
            let lock = sample_lock();
            save(&lock, &before, LockShardLevels::FLAT).unwrap();
            let levels = LockShardLevels::new(1).unwrap();
            simulate_crash_after_first_rename(&before, &lock, levels).unwrap();
            std::fs::rename(&before, &after).unwrap();

            let id = inspect(&after).unwrap().0.transactions.remove(0).id;
            recover_prepared_reshape(&after, &id, choice).unwrap();
            assert_eq!(oids(&load(&after).unwrap()), oids(&lock));
            assert_eq!(clean_disposable_reshape_scratch(&after).unwrap(), 1);
        }
    }

    #[test]
    fn recovery_displaces_an_unclassifiable_live_lock() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let lock = sample_lock();
        save(&lock, root, LockShardLevels::FLAT).unwrap();
        simulate_crash_after_first_rename(root, &lock, LockShardLevels::new(1).unwrap()).unwrap();
        // Deeper than any shard tree, so its shape cannot be classified.
        let nested = root.join("gat.lock/a/b/c/d/e");
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::write(nested.join("f.tsv"), b"").unwrap();

        let id = inspect(root).unwrap().0.transactions.remove(0).id;
        recover_prepared_reshape(root, &id, ReshapeRecoveryChoice::RestoreBackup).unwrap();
        assert_eq!(oids(&load(root).unwrap()), oids(&lock));
        let displaced = reshape_root(root).join(id).join("replaced-live");
        assert!(displaced.join("a/b/c/d/e/f.tsv").is_file());
    }

    #[cfg(unix)]
    #[test]
    fn recovery_moves_a_symlinked_live_lock_aside_without_following_it() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let lock = sample_lock();
        save(&lock, root, LockShardLevels::FLAT).unwrap();
        simulate_crash_after_first_rename(root, &lock, LockShardLevels::new(1).unwrap()).unwrap();
        // Dangling, so following it would report a missing live lock.
        std::os::unix::fs::symlink(root.join("missing"), root.join("gat.lock")).unwrap();

        let id = inspect(root).unwrap().0.transactions.remove(0).id;
        recover_prepared_reshape(root, &id, ReshapeRecoveryChoice::RestoreBackup).unwrap();
        assert_eq!(oids(&load(root).unwrap()), oids(&lock));
        let displaced = reshape_root(root).join(id).join("replaced-live");
        assert!(std::fs::symlink_metadata(displaced).unwrap().is_symlink());
    }

    #[test]
    fn failed_promotion_restores_the_old_lock() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let lock = sample_lock();
        save(&lock, root, LockShardLevels::FLAT).unwrap();
        let (txn, staged) = prepare_and_commit_first_rename(
            root,
            &lock.ordered_entries(),
            OnDiskShape::Flat,
            OnDiskShape::Sharded(LockShardLevels::new(1).unwrap()),
        )
        .unwrap();
        let staged = staged.unwrap();
        std::fs::remove_dir_all(&staged).unwrap();

        assert!(matches!(
            promote_or_restore(root, &txn, &staged),
            Err(LockError::Io { path, .. }) if path == staged
        ));
        assert_eq!(oids(&load(root).unwrap()), oids(&lock));
        assert!(root.join("gat.lock").is_file());
        assert!(!txn.path().exists());
    }

    #[test]
    fn failure_before_the_first_rename_leaves_no_transaction() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        // There is no live lock to move aside.
        let result = prepare_and_commit_first_rename(
            root,
            &sample_lock().ordered_entries(),
            OnDiskShape::Flat,
            OnDiskShape::Sharded(LockShardLevels::new(1).unwrap()),
        );
        assert!(result.is_err());
        assert_eq!(std::fs::read_dir(reshape_root(root)).unwrap().count(), 0);
    }

    #[test]
    fn cleanup_discards_staging_scratch_left_by_a_crash_before_any_record_was_written() {
        let tmp = tempfile::tempdir().unwrap();
        let lock = sample_lock();
        save(
            &lock,
            tmp.path(),
            crate::lock::LockShardLevels::new(0).unwrap(),
        )
        .unwrap();
        let before = std::fs::read_to_string(tmp.path().join("gat.lock")).unwrap();

        // A crash while staging, before step 3 ever writes a
        // transaction record: just a bare txn dir with scratch
        // content and no `txn.json`.
        let txn_dir = reshape_root(tmp.path()).join("orphan");
        std::fs::create_dir_all(&txn_dir).unwrap();
        std::fs::write(txn_dir.join("new"), "partial garbage").unwrap();

        cleanup_completed_reshape(tmp.path()).unwrap();

        assert_eq!(
            std::fs::read_to_string(tmp.path().join("gat.lock")).unwrap(),
            before,
            "live gat.lock must be untouched by a crash that never got past staging"
        );
        assert!(!txn_dir.exists());
    }

    #[test]
    fn cleanup_discards_the_transaction_when_the_live_path_was_never_moved_aside() {
        let tmp = tempfile::tempdir().unwrap();
        let lock = sample_lock();
        save(
            &lock,
            tmp.path(),
            crate::lock::LockShardLevels::new(0).unwrap(),
        )
        .unwrap();
        let before = std::fs::read_to_string(tmp.path().join("gat.lock")).unwrap();

        // A crash right after the transaction record was made durable
        // but before either commit rename: `backup_path` doesn't exist
        // yet, so the live path is still the complete old
        // representation.
        let (txn_dir, staging_path, _backup_path) = write_prepared_txn(
            tmp.path(),
            OnDiskShape::Flat,
            OnDiskShape::Sharded(crate::lock::LockShardLevels::new(2).unwrap()),
        );
        save_shard_tree(
            &lock.ordered_entries(),
            &staging_path,
            LockShardLevels::new(2).unwrap(),
        )
        .unwrap();

        cleanup_completed_reshape(tmp.path()).unwrap();

        assert_eq!(
            std::fs::read_to_string(tmp.path().join("gat.lock")).unwrap(),
            before,
            "live gat.lock must be untouched when neither commit rename ran yet"
        );
        assert!(!txn_dir.exists());
    }

    #[test]
    fn cleanup_fails_closed_when_only_the_first_commit_rename_ran() {
        let tmp = tempfile::tempdir().unwrap();
        let lock = sample_lock();
        save(
            &lock,
            tmp.path(),
            crate::lock::LockShardLevels::new(0).unwrap(),
        )
        .unwrap();

        // A crash right after `rename(live, backup)` but before
        // `rename(staged, live)`: the live path is gone, and the
        // complete old representation sits at `backup_path` instead.
        // `cleanup_completed_reshape` is deliberately incapable of
        // restoring it -- that's a policy decision left to a
        // dedicated recovery command instead (see doc comment on
        // `cleanup_completed_reshape`).
        let (txn_dir, staging_path, backup_path) = write_prepared_txn(
            tmp.path(),
            OnDiskShape::Flat,
            OnDiskShape::Sharded(crate::lock::LockShardLevels::new(2).unwrap()),
        );
        save_shard_tree(
            &lock.ordered_entries(),
            &staging_path,
            LockShardLevels::new(2).unwrap(),
        )
        .unwrap();
        std::fs::rename(tmp.path().join("gat.lock"), &backup_path).unwrap();
        assert!(!tmp.path().join("gat.lock").exists());

        let err = cleanup_completed_reshape(tmp.path()).unwrap_err();

        assert!(
            matches!(
                err,
                LockError::Persistence(PersistenceError::ReshapeInterruptedAfterBackup { .. })
            ),
            "expected a fail-closed diagnostic, got {err:#}"
        );
        assert!(
            !tmp.path().join("gat.lock").exists(),
            "cleanup must never restore the live path itself"
        );
        assert!(backup_path.exists(), "cleanup must never touch the backup");
        assert!(
            txn_dir.exists(),
            "cleanup must never remove unresolved transaction state"
        );
    }

    #[test]
    fn cleanup_finishes_the_commit_when_the_staged_target_was_already_promoted() {
        let tmp = tempfile::tempdir().unwrap();
        let lock = sample_lock();
        save(
            &lock,
            tmp.path(),
            crate::lock::LockShardLevels::new(0).unwrap(),
        )
        .unwrap();

        // A crash right after `rename(staged, live)` but before
        // cleanup: both the (now-redundant) backup and the promoted
        // live path exist.
        let (txn_dir, staging_path, backup_path) = write_prepared_txn(
            tmp.path(),
            OnDiskShape::Flat,
            OnDiskShape::Sharded(crate::lock::LockShardLevels::new(2).unwrap()),
        );
        save_shard_tree(
            &lock.ordered_entries(),
            &staging_path,
            LockShardLevels::new(2).unwrap(),
        )
        .unwrap();
        std::fs::rename(tmp.path().join("gat.lock"), &backup_path).unwrap();
        std::fs::rename(&staging_path, tmp.path().join("gat.lock")).unwrap();

        cleanup_completed_reshape(tmp.path()).unwrap();

        assert_eq!(
            on_disk_shape_at(&tmp.path().join("gat.lock")).unwrap(),
            Some(OnDiskShape::Sharded(
                crate::lock::LockShardLevels::new(2).unwrap()
            )),
            "recovery must keep the already-promoted new representation"
        );
        assert_eq!(oids(&load(tmp.path()).unwrap()), oids(&lock));
        assert!(!txn_dir.exists());
        assert!(!backup_path.exists());
    }

    #[test]
    fn cleanup_fails_closed_on_a_malformed_transaction_record() {
        let tmp = tempfile::tempdir().unwrap();
        let lock = sample_lock();
        save(
            &lock,
            tmp.path(),
            crate::lock::LockShardLevels::new(0).unwrap(),
        )
        .unwrap();

        let txn_dir = reshape_root(tmp.path()).join("corrupt");
        std::fs::create_dir_all(&txn_dir).unwrap();
        crate::atomic::write_atomic(&txn_dir.join("txn.json"), "not valid json").unwrap();

        let err = cleanup_completed_reshape(tmp.path()).unwrap_err();
        assert!(
            matches!(
                err,
                LockError::Persistence(PersistenceError::TxnRecordMalformed { .. })
            ),
            "expected a fail-closed recovery error, got {err:#}"
        );
    }

    #[test]
    fn on_disk_shape_and_load_both_fail_closed_on_a_pending_reshape_instead_of_reading_it() {
        let tmp = tempfile::tempdir().unwrap();
        let lock = sample_lock();
        save(
            &lock,
            tmp.path(),
            crate::lock::LockShardLevels::new(0).unwrap(),
        )
        .unwrap();

        let (_txn_dir, staging_path, backup_path) = write_prepared_txn(
            tmp.path(),
            OnDiskShape::Flat,
            OnDiskShape::Sharded(crate::lock::LockShardLevels::new(2).unwrap()),
        );
        save_shard_tree(
            &lock.ordered_entries(),
            &staging_path,
            LockShardLevels::new(2).unwrap(),
        )
        .unwrap();
        std::fs::rename(tmp.path().join("gat.lock"), &backup_path).unwrap();

        // Neither `on_disk_shape` nor `load` may silently repair
        // the missing-live-path window an interrupted reshape can
        // leave behind -- both must detect it and fail closed instead,
        // leaving every on-disk byte untouched for an explicit
        // recovery command to inspect later.
        let shape_err = super::super::on_disk_shape(tmp.path()).unwrap_err();
        assert!(
            format!("{shape_err:#}").contains("interrupted"),
            "expected a fail-closed diagnostic, got {shape_err:#}"
        );
        let load_err = load(tmp.path()).unwrap_err();
        assert!(
            format!("{load_err:#}").contains("interrupted"),
            "expected a fail-closed diagnostic, got {load_err:#}"
        );
        assert!(
            !tmp.path().join("gat.lock").exists(),
            "a fail-closed read must never restore the live path itself"
        );
        assert!(
            backup_path.exists(),
            "a fail-closed read must never touch the backup either"
        );
    }

    /// Desired-state refresh reads through
    /// [`super::super::list_shard_files`], which must fail closed on a
    /// pending reshape like `on_disk_shape` and `load` instead of
    /// reporting zero shards in the crash window between the commit
    /// renames.
    #[test]
    fn list_shard_files_fails_closed_on_a_pending_reshape_instead_of_reporting_empty() {
        let tmp = tempfile::tempdir().unwrap();
        let lock = sample_lock();
        save(
            &lock,
            tmp.path(),
            crate::lock::LockShardLevels::new(0).unwrap(),
        )
        .unwrap();

        let (_txn_dir, staging_path, backup_path) = write_prepared_txn(
            tmp.path(),
            OnDiskShape::Flat,
            OnDiskShape::Sharded(crate::lock::LockShardLevels::new(2).unwrap()),
        );
        save_shard_tree(
            &lock.ordered_entries(),
            &staging_path,
            LockShardLevels::new(2).unwrap(),
        )
        .unwrap();
        // Simulate a crash right after the first commit rename: the
        // live path is missing, exactly the window the refresh path
        // must never mistake for "nothing tracked".
        std::fs::rename(tmp.path().join("gat.lock"), &backup_path).unwrap();
        assert!(!tmp.path().join("gat.lock").exists());

        let err = super::super::list_shard_files(tmp.path()).unwrap_err();
        assert!(
            matches!(
                err,
                LockError::Persistence(PersistenceError::ReshapeInterruptedLiveMissing { .. })
            ),
            "expected a fail-closed diagnostic instead of an empty shard list, got {err:#}"
        );
        assert!(
            !tmp.path().join("gat.lock").exists(),
            "a fail-closed read must never restore the live path itself"
        );
    }

    /// Ordinary scratch left behind by a crash *before* a durable
    /// transaction record was ever published (no `txn.json` at all) is
    /// harmless: the live path being missing in that case just means
    /// nothing has ever been tracked, so every read entry point must
    /// keep reporting the ordinary empty state rather than failing
    /// closed.
    #[test]
    fn read_entry_points_ignore_harmless_pre_record_scratch_and_report_the_ordinary_empty_state() {
        let tmp = tempfile::tempdir().unwrap();

        let orphan = reshape_root(tmp.path()).join("orphan");
        std::fs::create_dir_all(&orphan).unwrap();
        std::fs::write(orphan.join("new"), "partial garbage").unwrap();

        for empty_directory in [false, true] {
            if empty_directory {
                std::fs::create_dir(tmp.path().join("gat.lock")).unwrap();
            }
            assert_eq!(super::super::on_disk_shape(tmp.path()).unwrap(), None);
            assert!(load(tmp.path()).unwrap().entries.is_empty());
            assert!(
                super::super::list_shard_files(tmp.path())
                    .unwrap()
                    .is_empty()
            );
            let (report, lock) = inspect(tmp.path()).unwrap();
            assert!(matches!(report.live, LiveLockState::Missing));
            assert!(lock.unwrap().is_empty());
        }
    }

    #[test]
    fn empty_shard_directory_cannot_mask_a_prepared_or_malformed_reshape() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let lock = sample_lock();
        let levels = LockShardLevels::new(1).unwrap();
        let (txn, staged, backup) =
            write_prepared_txn(root, OnDiskShape::Flat, OnDiskShape::Sharded(levels));
        save_file_atomic(&lock.ordered_entries(), &backup).unwrap();
        save_shard_tree(&lock.ordered_entries(), &staged, levels).unwrap();
        std::fs::create_dir(root.join("gat.lock")).unwrap();

        for malformed in [false, true] {
            if malformed {
                std::fs::write(txn.join("txn.json"), b"{").unwrap();
            }
            assert!(matches!(load(root), Err(LockError::Persistence(_))));
            let (report, view) = inspect(root).unwrap();
            assert!(view.is_none());
            assert!(matches!(
                report.live,
                LiveLockState::Invalid {
                    reason: LiveLockInvalidReason::NeitherFileNorShardTree
                }
            ));
            let kind = &report.transactions[0].kind;
            if malformed {
                assert!(matches!(kind, ReshapeTransactionKind::Malformed { .. }));
            } else {
                assert!(matches!(kind, ReshapeTransactionKind::Prepared(state)
                    if state.status == PreparedReshapeStatus::AmbiguousRecovery));
            }
            assert_eq!(clean_disposable_reshape_scratch(root).unwrap(), 0);
            assert!(backup.is_file() && staged.is_dir());
        }
    }

    /// A valid, durable `PREPARED` transaction record is itself proof
    /// that a live representation existed when the reshape started --
    /// `reshape_transactional` never publishes one before snapshotting
    /// a real on-disk shape. So once the live path is confirmed
    /// missing, every read entry point must fail closed even if the
    /// crash happened before the first commit rename ever ran (i.e.
    /// `backup_path` was never created): a missing live path alongside
    /// a durable record is never "nothing tracked".
    #[test]
    fn read_entry_points_fail_closed_on_a_prepared_record_with_no_backup_and_no_live_path() {
        let tmp = tempfile::tempdir().unwrap();

        write_prepared_txn(
            tmp.path(),
            OnDiskShape::Flat,
            OnDiskShape::Sharded(crate::lock::LockShardLevels::new(2).unwrap()),
        );

        let err = super::super::on_disk_shape(tmp.path()).unwrap_err();
        assert!(matches!(
            err,
            LockError::Persistence(PersistenceError::ReshapeInterruptedLiveMissing { .. })
        ));
        let err = load(tmp.path()).unwrap_err();
        assert!(matches!(
            err,
            LockError::Persistence(PersistenceError::ReshapeInterruptedLiveMissing { .. })
        ));
        let err = super::super::list_shard_files(tmp.path()).unwrap_err();
        assert!(matches!(
            err,
            LockError::Persistence(PersistenceError::ReshapeInterruptedLiveMissing { .. })
        ));
    }

    /// Complete the reshape after the reader sees the missing live path but
    /// before its transaction scan. With `cleaned`, no evidence of the first
    /// rename remains; otherwise the record still looks interrupted. Either
    /// way only a second observation can find the live lock.
    fn finish_reshape_before_record_scan(
        root: &Path,
        lock: &Lock,
        source: LockShardLevels,
        target: LockShardLevels,
        cleaned: bool,
    ) {
        save(lock, root, source).unwrap();
        let (txn, staged) = prepare_and_commit_first_rename(
            root,
            &lock.ordered_entries(),
            OnDiskShape::for_levels(source),
            OnDiskShape::for_levels(target),
        )
        .unwrap();
        let live = root.join("gat.lock");
        assert!(!live.exists());
        super::super::set_load_missing_path_hook_for_test(move || {
            std::fs::rename(staged.expect("nonempty target"), live).unwrap();
            if cleaned {
                txn.remove().unwrap();
            }
        });
    }

    #[test]
    fn reads_reobserve_a_live_path_promoted_during_the_record_scan() {
        let lock = sample_lock();
        let sharded = LockShardLevels::new(2).unwrap();
        for (source, target) in [
            (LockShardLevels::FLAT, sharded),
            (sharded, LockShardLevels::FLAT),
        ] {
            for cleaned in [true, false] {
                let tmp = tempfile::tempdir().unwrap();
                finish_reshape_before_record_scan(tmp.path(), &lock, source, target, cleaned);
                assert_eq!(oids(&load(tmp.path()).unwrap()), oids(&lock));

                let tmp = tempfile::tempdir().unwrap();
                finish_reshape_before_record_scan(tmp.path(), &lock, source, target, cleaned);
                assert_eq!(
                    super::super::on_disk_shape(tmp.path()).unwrap(),
                    Some(OnDiskShape::for_levels(target))
                );
            }
        }
    }

    #[test]
    fn inspection_observes_the_promoted_lock_when_reshape_finishes_before_the_record_scan() {
        let tmp = tempfile::tempdir().unwrap();
        let lock = sample_lock();
        let target = LockShardLevels::new(2).unwrap();
        finish_reshape_before_record_scan(tmp.path(), &lock, LockShardLevels::FLAT, target, true);

        let (report, view) = inspect(tmp.path()).unwrap();
        assert!(report.transactions.is_empty());
        assert!(
            matches!(report.live, LiveLockState::Valid { shard_levels, entries }
            if shard_levels == target && entries == lock.entries.len())
        );
        assert!(
            view.unwrap()
                .ordered_entries(None)
                .eq(lock.entries.iter().map(Entry::as_borrowed))
        );
    }
}
