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
use super::{
    LockError, LockShardLevels, OnDiskShape, PersistenceError, ReshapeRecoveryChoice, Result,
    on_disk_shape_at, read_shape_at, save_file_atomic, save_sharded,
};
use crate::lock::ValidatedLock;
use crate::lock::reshape_record::{
    PREPARED_PHASE, PreparedRecord, TxnRecord, read_record, reshape_root, transaction_directories,
};
use gat_core::lock::Entry;
use gat_core::lock::validated::OrderedEntries;
use std::path::{Path, PathBuf};

/// Compare in path order without materializing a second lock or path index.
fn same_entries(staged: &ValidatedLock, expected: &OrderedEntries<'_>) -> bool {
    staged
        .ordered_entries(None)
        .eq(expected.rows().map(Entry::as_borrowed))
}

/// Transactionally replace the live `<root>/gat.lock` with `lock` in the
/// shape `target` calls for; a no-op when the live shape already matches.
/// The live path changes only by atomic rename after all replacement bytes
/// have been written and verified.
///
/// # Errors
///
/// Fails when nothing is tracked, the staged copy does not match `lock`,
/// or a leftover transaction needs explicit recovery.
pub(super) fn reshape_transactional(
    root: &Path,
    lock: &OrderedEntries<'_>,
    target: LockShardLevels,
) -> Result<()> {
    cleanup_completed_reshape(root)?;

    let (live_path, source_shape) = live_shape(root)?;
    let target_shape = OnDiskShape::for_levels(target);
    if source_shape == target_shape {
        return Ok(());
    }

    let (txn_dir, staging_path) =
        prepare_and_commit_first_rename(root, lock, source_shape, target_shape)?;

    if let Some(staging_path) = staging_path {
        std::fs::rename(&staging_path, &live_path)
            .map_err(|source| LockError::io("promoting", &staging_path, source))?;
        crate::atomic::sync_dir(root);
    }

    // The change is committed even if cleanup has to finish later.
    cleanup_txn_dir(&txn_dir);
    Ok(())
}

/// The live lock path and its shape, which a reshape requires to exist.
fn live_shape(root: &Path) -> Result<(PathBuf, OnDiskShape)> {
    let live_path = root.join("gat.lock");
    match on_disk_shape_at(&live_path)? {
        Some(shape) => Ok((live_path, shape)),
        None => Err(PersistenceError::NothingToReshape { live_path }.into()),
    }
}

/// Prepare any replacement, then move the live lock aside. Return the
/// transaction directory and the staged path if a second rename is needed.
fn prepare_and_commit_first_rename(
    root: &Path,
    lock: &OrderedEntries<'_>,
    source_shape: OnDiskShape,
    target_shape: OnDiskShape,
) -> Result<(PathBuf, Option<PathBuf>)> {
    let root_dir = reshape_root(root);
    std::fs::create_dir_all(&root_dir)
        .map_err(|source| LockError::io("creating", &root_dir, source))?;
    let txn_id = format!(
        "{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    );
    let txn_dir = root_dir.join(&txn_id);
    std::fs::create_dir_all(&txn_dir)
        .map_err(|source| LockError::io("creating", &txn_dir, source))?;
    let backup_path = txn_dir.join("backup");
    // Zero shards have no physical depth. Moving the old lock aside commits
    // the empty set atomically. No recovery record is needed on either side
    // of that rename, and the transaction directory is disposable throughout.
    if matches!(target_shape, OnDiskShape::Sharded(_)) && lock.rows().next().is_none() {
        move_live_aside(root, &backup_path)?;
        return Ok((txn_dir, None));
    }
    let staging_path = txn_dir.join("new");
    let record_path = txn_dir.join("txn.json");

    // 1. Stage the complete destination outside the live path.
    match target_shape {
        OnDiskShape::Flat => save_file_atomic(lock, &staging_path)?,
        OnDiskShape::Sharded(levels) => save_sharded(lock, &staging_path, levels)?,
    }

    // 2. Validate before ever touching the live path: staged shape
    // and staged entries must exactly match the source.
    let staged_shape = on_disk_shape_at(&staging_path)?;
    if staged_shape != Some(target_shape) {
        return Err(LockError::Persistence(
            PersistenceError::StagedShapeMismatch {
                staging_path,
                actual: staged_shape.map(OnDiskShape::shard_levels),
                expected: target_shape.shard_levels(),
            },
        ));
    }
    let staged_lock = read_shape_at(&staging_path, target_shape).map_err(|err| {
        LockError::Persistence(PersistenceError::StagedLockInvalid {
            staging_path: staging_path.clone(),
            source: Box::new(err),
        })
    })?;
    if !same_entries(&staged_lock, lock) {
        return Err(LockError::Persistence(
            PersistenceError::StagedOidMapMismatch { staging_path },
        ));
    }

    // 3. Persist the transaction record before touching the live path.
    let record = TxnRecord {
        id: txn_id,
        source_shape,
        target_shape,
        staging_path: staging_path.clone(),
        backup_path: backup_path.clone(),
        phase: PREPARED_PHASE.to_string(),
    };
    let record_json = serde_json::to_string_pretty(&record)
        .map_err(|source| LockError::Persistence(PersistenceError::TxnRecordEncode { source }))?;
    crate::atomic::write_atomic(&record_path, &record_json)?;
    crate::atomic::sync_dir(&txn_dir);
    crate::atomic::sync_dir(&root_dir);

    move_live_aside(root, &backup_path)?;
    Ok((txn_dir, Some(staging_path)))
}

fn move_live_aside(root: &Path, backup_path: &Path) -> Result<()> {
    let live_path = root.join("gat.lock");
    std::fs::rename(&live_path, backup_path)
        .map_err(|source| LockError::io("moving aside", &live_path, source))?;
    crate::atomic::sync_dir(root);
    Ok(())
}

fn cleanup_txn_dir(txn_dir: &Path) {
    let _ = std::fs::remove_dir_all(txn_dir);
}

/// Test-only crash immediately after moving the live lock aside, before
/// any staged replacement is promoted or scratch is cleaned up.
#[cfg(any(test, feature = "test-support"))]
pub fn simulate_crash_after_first_rename(
    root: &Path,
    lock: &Lock,
    target_levels: LockShardLevels,
) -> Result<()> {
    let (_, source_shape) = live_shape(root)?;
    let target_shape = OnDiskShape::for_levels(target_levels);
    prepare_and_commit_first_rename(root, &lock.ordered_entries(), source_shape, target_shape)?;
    Ok(())
}

/// Before a new reshape, discard unrecorded scratch and fully committed
/// transactions. Never invoked from a read path.
///
/// Incapable of restoring a missing live path: a transaction interrupted
/// between the commit renames is preserved and reported. Callers reach this
/// only after [`super::on_disk_shape`] has already failed closed on that
/// state, so this is a second line of defense.
pub fn cleanup_completed_reshape(root: &Path) -> Result<()> {
    let mut transactions = transaction_directories(root)?.peekable();
    if transactions.peek().is_none() {
        return Ok(());
    }
    let live_valid = match crate::lock::maintenance::inspect_live(root)? {
        crate::lock::LiveLockState::Valid { .. } => true,
        crate::lock::LiveLockState::Missing => false,
        crate::lock::LiveLockState::Invalid {
            reason: crate::lock::LiveLockInvalidReason::LoadFailed(error),
        } => return Err(error),
        crate::lock::LiveLockState::Invalid { .. } => {
            return Err(LockError::UnsupportedOnDiskKind {
                path: root.join("gat.lock"),
                kind: crate::lock::OnDiskKind::Directory,
            });
        }
    };
    for txn_dir in transactions {
        cleanup_completed_txn_dir(root, &txn_dir?, live_valid)?;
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
    let live_valid = matches!(
        crate::lock::maintenance::inspect_live(root)?,
        crate::lock::LiveLockState::Valid { .. }
    );
    for txn_dir in transactions {
        if clean_txn_dir_if_disposable(&txn_dir?, live_valid)? {
            removed += 1;
        }
    }
    Ok(removed)
}

/// Explicit maintenance-only interrupted-reshape recovery: validate the
/// chosen `choice` candidate independently, then promote it back to the
/// live `gat.lock` path. Never guesses a choice for the caller, and
/// refuses to overwrite an already-valid live lock.
pub fn recover_prepared_reshape(
    root: &Path,
    txn_dir: &Path,
    choice: ReshapeRecoveryChoice,
) -> Result<()> {
    let namespace = reshape_root(root);
    if txn_dir.parent() != Some(namespace.as_path()) {
        return Err(PersistenceError::TxnIdMismatch {
            txn_dir: txn_dir.to_path_buf(),
            record_path: txn_dir.join("txn.json"),
            record_id: txn_dir
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned(),
        }
        .into());
    }
    for directory in [&namespace, txn_dir] {
        crate::local_directory::read_directory_if_present(directory)
            .map_err(|source| LockError::io("reading", directory, source))?;
    }
    let record = read_prepared_record(txn_dir)?;

    let live_path = root.join("gat.lock");
    if live_path.exists()
        && let Some(shape) = on_disk_shape_at(&live_path)?
        && read_shape_at(&live_path, shape).is_ok()
    {
        return Err(LockError::Persistence(PersistenceError::LiveAlreadyValid {
            live_path: live_path.clone(),
        }));
    }

    let (candidate_path, expected_shape) = match choice {
        ReshapeRecoveryChoice::RestoreBackup => {
            (record.backup_path().to_path_buf(), record.source_shape())
        }
        ReshapeRecoveryChoice::PromoteStaged => {
            (record.staging_path().to_path_buf(), record.target_shape())
        }
    };
    let detected = on_disk_shape_at(&candidate_path)?;
    if detected != Some(expected_shape) {
        return Err(LockError::Persistence(
            PersistenceError::CandidateShapeMismatch {
                candidate_path,
                actual: detected.map(OnDiskShape::shard_levels),
                expected: expected_shape.shard_levels(),
            },
        ));
    }
    read_shape_at(&candidate_path, expected_shape).map_err(|err| {
        LockError::Persistence(PersistenceError::CandidateInvalid {
            candidate_path: candidate_path.clone(),
            source: Box::new(err),
        })
    })?;
    if live_path.exists() {
        let displaced_live = txn_dir.join("replaced-live");
        if displaced_live.exists() {
            return Err(LockError::Persistence(
                PersistenceError::DisplacedLiveAlreadyExists { displaced_live },
            ));
        }
        std::fs::rename(&live_path, &displaced_live)
            .map_err(|source| LockError::io("moving aside", &live_path, source))?;
        crate::atomic::sync_dir(root);
    }
    std::fs::rename(&candidate_path, &live_path)
        .map_err(|source| LockError::io("promoting", &candidate_path, source))?;
    crate::atomic::sync_dir(root);
    // Deliberately do *not* clean up `txn_dir` here: `repair` restores
    // correctness, `clean` discards leftovers -- keeping that split
    // observable even right after an explicit recovery means the now-
    // completed transaction scratch is left for `gat system clean
    // lock` (`clean_disposable_reshape_scratch`) to remove, which
    // already recognizes this exact post-recovery state (a `PREPARED`
    // record with the live path now present) as disposable.
    Ok(())
}

/// Read-only check run by every live-lock read entry point once it found
/// the live path missing: fail closed when a reshape transaction may be
/// responsible, without changing anything on disk.
///
/// A valid durable record proves a live representation existed when the
/// transaction was prepared, so with the live path missing it is never
/// "nothing tracked", whether or not the backup exists yet. Scratch without
/// a record needs no recovery, including after an atomic removal.
pub fn fail_if_pending_reshape(root: &Path) -> Result<()> {
    for txn_dir in transaction_directories(root)? {
        fail_if_txn_dir_is_pending(root, &txn_dir?)?;
    }
    Ok(())
}

fn fail_if_txn_dir_is_pending(root: &Path, txn_dir: &Path) -> Result<()> {
    let Some(record) = read_record(txn_dir)? else {
        return Ok(());
    };
    record
        .validate(txn_dir)
        .map_err(|error| error.into_lock_error(txn_dir))?;
    Err(PersistenceError::ReshapeInterruptedLiveMissing {
        record_path: txn_dir.join("txn.json"),
        live_path: root.join("gat.lock"),
    }
    .into())
}

fn read_prepared_record(txn_dir: &Path) -> Result<PreparedRecord> {
    read_record(txn_dir)?
        .ok_or_else(|| {
            LockError::io(
                "reading",
                txn_dir.join("txn.json"),
                std::io::Error::from(std::io::ErrorKind::NotFound),
            )
        })?
        .validate(txn_dir)
        .map_err(|error| error.into_lock_error(txn_dir))
}

fn remove_txn_dir(txn_dir: &Path) -> Result<()> {
    std::fs::remove_dir_all(txn_dir).map_err(|source| LockError::io("removing", txn_dir, source))
}

fn clean_txn_dir_if_disposable(txn_dir: &Path, live_valid: bool) -> Result<bool> {
    match read_record(txn_dir) {
        Ok(None) => {}
        Ok(Some(record)) => {
            if !live_valid || record.validate(txn_dir).is_err() {
                return Ok(false);
            }
        }
        Err(LockError::Persistence(PersistenceError::TxnRecordMalformed { .. })) => {
            return Ok(false);
        }
        Err(error) => return Err(error),
    }
    remove_txn_dir(txn_dir)?;
    Ok(true)
}

fn cleanup_completed_txn_dir(root: &Path, txn_dir: &Path, live_valid: bool) -> Result<()> {
    let Some(record) = read_record(txn_dir)? else {
        return remove_txn_dir(txn_dir);
    };
    let record = record
        .validate(txn_dir)
        .map_err(|error| error.into_lock_error(txn_dir))?;
    if live_valid {
        return remove_txn_dir(txn_dir);
    }
    let record_path = txn_dir.join("txn.json");
    let live_path = root.join("gat.lock");
    if record
        .backup_path()
        .try_exists()
        .map_err(|source| LockError::io("reading", record.backup_path(), source))?
    {
        Err(PersistenceError::ReshapeInterruptedAfterBackup {
            record_path,
            live_path,
            backup_path: record.backup_path().to_path_buf(),
        }
        .into())
    } else {
        Err(PersistenceError::ReshapeInterruptedLiveMissing {
            record_path,
            live_path,
        }
        .into())
    }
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
        let mut lock = Lock::default();
        lock.upsert_many([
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
        ]);
        lock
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

        reshape_transactional(
            tmp.path(),
            &lock.ordered_entries(),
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

        reshape_transactional(
            tmp.path(),
            &lock.ordered_entries(),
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

        reshape_transactional(
            tmp.path(),
            &lock.ordered_entries(),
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
            reshape_transactional(root, &empty.ordered_entries(), target).unwrap();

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
        let staging_path = txn_dir.join("new");
        let backup_path = txn_dir.join("backup");
        let record = TxnRecord {
            id: "txn-under-test".to_string(),
            source_shape,
            target_shape,
            staging_path: staging_path.clone(),
            backup_path: backup_path.clone(),
            phase: PREPARED_PHASE.to_string(),
        };
        crate::atomic::write_atomic(
            &txn_dir.join("txn.json"),
            &serde_json::to_string_pretty(&record).unwrap(),
        )
        .unwrap();
        (txn_dir, staging_path, backup_path)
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

    #[test]
    fn explicit_recovery_rejects_absolute_and_parent_traversing_transaction_ids() {
        for absolute in [false, true] {
            let root = tempfile::tempdir().unwrap();
            let outside = root.path().join("outside");
            let id = if absolute {
                outside.to_str().unwrap().to_owned()
            } else {
                "../../outside".into()
            };
            let txn = reshape_root(root.path()).join(&id);
            std::fs::create_dir_all(&txn).unwrap();
            let record = TxnRecord {
                id,
                source_shape: OnDiskShape::Flat,
                target_shape: OnDiskShape::Flat,
                backup_path: txn.join("backup"),
                staging_path: txn.join("new"),
                phase: PREPARED_PHASE.into(),
            };
            save_file_atomic(&sample_lock().ordered_entries(), &record.backup_path).unwrap();
            std::fs::write(txn.join("txn.json"), serde_json::to_vec(&record).unwrap()).unwrap();
            assert!(matches!(
                recover_prepared_reshape(root.path(), &txn, ReshapeRecoveryChoice::RestoreBackup),
                Err(LockError::Persistence(
                    PersistenceError::TxnIdMismatch { .. }
                ))
            ));
            assert!(record.backup_path.is_file());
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
        let record = TxnRecord {
            id: "linked".into(),
            source_shape: OnDiskShape::Flat,
            target_shape: OnDiskShape::Flat,
            backup_path: txn.join("backup"),
            staging_path: txn.join("new"),
            phase: PREPARED_PHASE.into(),
        };
        save_file_atomic(&sample_lock().ordered_entries(), &record.backup_path).unwrap();
        std::fs::write(txn.join("txn.json"), serde_json::to_vec(&record).unwrap()).unwrap();
        assert!(
            recover_prepared_reshape(root.path(), &txn, ReshapeRecoveryChoice::RestoreBackup)
                .is_err()
        );
        assert!(external.path().join("backup").is_file());
        assert!(!root.path().join("gat.lock").exists());
    }

    #[test]
    fn cleanup_preserves_records_with_invalid_identity_or_candidate_paths() {
        for field in ["id", "backup_path", "staging_path"] {
            let tmp = tempfile::tempdir().unwrap();
            save(&sample_lock(), tmp.path(), LockShardLevels::FLAT).unwrap();
            let (txn_dir, _, _) =
                write_prepared_txn(tmp.path(), OnDiskShape::Flat, OnDiskShape::Flat);
            let record_path = txn_dir.join("txn.json");
            let mut record: serde_json::Value =
                serde_json::from_slice(&std::fs::read(&record_path).unwrap()).unwrap();
            record[field] = serde_json::Value::String("outside-transaction".into());
            let malformed = serde_json::to_vec(&record).unwrap();
            std::fs::write(&record_path, &malformed).unwrap();
            let scratch = txn_dir.parent().unwrap().join("disposable");
            std::fs::create_dir(&scratch).unwrap();

            assert_eq!(
                clean_disposable_reshape_scratch(tmp.path()).unwrap(),
                1,
                "{field}"
            );
            assert!(!scratch.exists());
            assert_eq!(std::fs::read(&record_path).unwrap(), malformed);
            assert!(cleanup_completed_reshape(tmp.path()).is_err());
            assert_eq!(std::fs::read(&record_path).unwrap(), malformed);
        }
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
        save_sharded(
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
        save_sharded(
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
        save_sharded(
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
        save_sharded(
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
        save_sharded(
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
        save_sharded(&lock.ordered_entries(), &staged, levels).unwrap();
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

    /// Complete the reshape after the reader sees the missing live path
    /// but before its transaction scan. Cleanup removes all evidence of the
    /// first rename, so only a second observation can find the live lock.
    fn finish_reshape_before_record_scan(root: &Path, lock: &Lock, levels: LockShardLevels) {
        save(lock, root, LockShardLevels::FLAT).unwrap();
        let (txn, staged) = prepare_and_commit_first_rename(
            root,
            &lock.ordered_entries(),
            OnDiskShape::Flat,
            OnDiskShape::Sharded(levels),
        )
        .unwrap();
        let live = root.join("gat.lock");
        assert!(!live.exists());
        super::super::set_load_missing_path_hook_for_test(move || {
            std::fs::rename(staged.expect("nonempty target"), live).unwrap();
            std::fs::remove_dir_all(txn).unwrap();
        });
    }

    #[test]
    fn load_reobserves_the_live_path_if_a_reshape_completes_in_the_missing_path_window() {
        let tmp = tempfile::tempdir().unwrap();
        let lock = sample_lock();
        finish_reshape_before_record_scan(tmp.path(), &lock, LockShardLevels::new(2).unwrap());
        assert_eq!(oids(&load(tmp.path()).unwrap()), oids(&lock));
        assert!(tmp.path().join("gat.lock").is_dir());
    }

    #[test]
    fn inspection_observes_the_promoted_lock_when_reshape_finishes_before_the_record_scan() {
        let tmp = tempfile::tempdir().unwrap();
        let lock = sample_lock();
        let target = LockShardLevels::new(2).unwrap();
        finish_reshape_before_record_scan(tmp.path(), &lock, target);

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
