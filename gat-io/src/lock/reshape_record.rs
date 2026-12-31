//! The on-disk layout of reshape transactions and their durable record.

use super::persistence::OnDiskShape;
use super::{LockError, PersistenceError, Result};
use std::path::{Path, PathBuf};

pub(super) fn reshape_root(root: &Path) -> PathBuf {
    root.join(".gat").join("lock-reshape")
}

/// One transaction's directory. Its name is the transaction id and every path
/// inside it is fixed, so the transaction stays valid when the repository moves.
pub(super) struct TransactionDir(PathBuf);

impl TransactionDir {
    /// Create an empty transaction directory.
    ///
    /// # Errors
    ///
    /// Fails before anything is staged if `.gat` is a mount that the live lock
    /// cannot be renamed into.
    pub(super) fn create(root: &Path) -> Result<Self> {
        let since_epoch = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default();
        let id = format!("{}-{}", std::process::id(), since_epoch.as_nanos());
        let path = reshape_root(root).join(id);
        if let Some(beside) = super::persistence::create_private(root, &path)? {
            let _ = std::fs::remove_dir(beside);
            return Err(PersistenceError::ReshapeAcrossMounts.into());
        }
        Ok(Self(path))
    }

    /// The transaction called `id`, without following a symlinked namespace
    /// or transaction directory.
    pub(super) fn open(root: &Path, id: &str) -> Result<Self> {
        let namespace = reshape_root(root);
        let path = namespace.join(id);
        if path.file_name() != Some(id.as_ref()) || path.parent() != Some(namespace.as_path()) {
            return Err(PersistenceError::InvalidTransactionId { id: id.to_owned() }.into());
        }
        for directory in [&namespace, &path] {
            crate::local_directory::read_directory_if_present(directory)
                .map_err(|source| LockError::io("reading", directory, source))?;
        }
        Ok(Self(path))
    }

    pub(super) fn path(&self) -> &Path {
        &self.0
    }

    pub(super) fn id(&self) -> String {
        self.0
            .file_name()
            .expect("a transaction directory has a name")
            .to_string_lossy()
            .into_owned()
    }

    pub(super) fn record_path(&self) -> PathBuf {
        self.0.join("txn.json")
    }

    /// The old lock, moved aside.
    pub(super) fn backup_path(&self) -> PathBuf {
        self.0.join("backup")
    }

    /// The staged replacement.
    pub(super) fn staging_path(&self) -> PathBuf {
        self.0.join("new")
    }

    pub(super) fn remove(&self) -> Result<()> {
        std::fs::remove_dir_all(&self.0)
            .map_err(|source| LockError::io("removing", &self.0, source))
    }

    /// Absence means disposable scratch. A symlink or other non-file entry
    /// must never be mistaken for absent scratch, including a dangling symlink.
    pub(super) fn read_record(&self) -> Result<Option<TxnRecord>> {
        let record_path = self.record_path();
        let Some(text) =
            crate::journal::read_text_if_present(&record_path).map_err(|error| match error {
                crate::journal::JournalReadError::NotRegular => LockError::UnsupportedOnDiskKind {
                    path: record_path.clone(),
                    kind: crate::lock::OnDiskKind::NotRegularFile,
                },
                crate::journal::JournalReadError::Io(source) => {
                    LockError::io("reading", &record_path, source)
                }
            })?
        else {
            return Ok(None);
        };
        serde_json::from_str(&text).map(Some).map_err(|source| {
            PersistenceError::TxnRecordMalformed {
                record_path,
                source,
            }
            .into()
        })
    }

    pub(super) fn write_record(&self, record: &TxnRecord) -> Result<()> {
        let json = serde_json::to_string_pretty(record).expect("lock shapes encode as JSON");
        crate::atomic::write_atomic(&self.record_path(), &json)?;
        Ok(())
    }
}

/// Enumerate real transaction directories without following a symlinked
/// namespace. Child symlinks and unrelated files remain untouched.
pub(super) fn transaction_directories(
    root: &Path,
) -> Result<impl Iterator<Item = Result<TransactionDir>>> {
    let namespace = reshape_root(root);
    let entries = crate::local_directory::read_directory_if_present(&namespace)
        .map_err(|source| LockError::io("reading", &namespace, source))?;
    Ok(entries.into_iter().flatten().filter_map(move |entry| {
        let entry = match entry {
            Ok(entry) => entry,
            Err(source) => return Some(Err(LockError::io("reading", &namespace, source))),
        };
        match entry.file_type() {
            Ok(kind) if kind.is_dir() => Some(Ok(TransactionDir(entry.path()))),
            Ok(_) => None,
            Err(source) => Some(Err(LockError::io("reading", entry.path(), source))),
        }
    }))
}

/// Proof that a verified replacement was staged while a live lock existed,
/// with the shape each recovery candidate must have.
#[derive(serde::Serialize, serde::Deserialize)]
pub(super) struct TxnRecord {
    pub source_shape: OnDiskShape,
    pub target_shape: OnDiskShape,
}
