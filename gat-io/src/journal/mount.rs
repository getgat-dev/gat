//! Durable storage for crash-recoverable mount transactions.
//!
//! A transaction stages its rows in numbered windows, then publishes a journal
//! that declares them. Files are synced before their atomic rename, and each
//! directory change the next step depends on is synced too: the windows before
//! the journal, the journal before the mutation it describes, and the
//! journal's removal before the windows go. A power loss therefore never
//! leaves a journal without its windows, nor a mutation without its journal.

use gat_core::config::{Config, ConfigScope};
use gat_core::lexical_path::GatPath;
use gat_core::name::MountName;
use gat_core::oid::Oid;
use gat_core::selection::Selection;
use serde::{Deserialize, Serialize};
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};

use crate::{RepositoryLayout, ValidatedLock, WorktreeClient, WorktreePathError};

const MOUNT_TXN_VERSION: u32 = 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
enum MountTxnOp {
    Add,
    Update,
    Remove,
}

/// Structurally valid publication operations. Remove cannot carry staged rows;
/// add and update always carry their required targets.
///
/// ```compile_fail
/// use gat_core::lexical_path::GatPath;
/// use gat_io::MountTxnChange;
/// let remove = MountTxnChange::Remove {
///     target: GatPath::parse_canonical("models").unwrap(),
///     row_windows: 1,
/// };
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MountTxnChange {
    Add {
        target: GatPath,
        row_windows: usize,
    },
    Update {
        old_target: GatPath,
        new_target: GatPath,
        row_windows: usize,
    },
    Remove {
        target: GatPath,
    },
}
impl MountTxnChange {
    #[must_use]
    pub const fn row_windows(&self) -> usize {
        match self {
            Self::Add { row_windows, .. } | Self::Update { row_windows, .. } => *row_windows,
            Self::Remove { .. } => 0,
        }
    }
    #[must_use]
    pub const fn old_target(&self) -> Option<&GatPath> {
        match self {
            Self::Update { old_target, .. } => Some(old_target),
            Self::Remove { target } => Some(target),
            Self::Add { .. } => None,
        }
    }
    #[must_use]
    pub const fn new_target(&self) -> Option<&GatPath> {
        match self {
            Self::Update { new_target, .. } => Some(new_target),
            Self::Add { target, .. } => Some(target),
            Self::Remove { .. } => None,
        }
    }
    const fn operation(&self) -> MountTxnOp {
        match self {
            Self::Add { .. } => MountTxnOp::Add,
            Self::Update { .. } => MountTxnOp::Update,
            Self::Remove { .. } => MountTxnOp::Remove,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MountTxnPhase {
    /// Configuration and desired rows may be incomplete; replay uses staged rows.
    Publish,
    /// Publication is durable; only `.gitignore` reconciliation and journal cleanup remain.
    Regenerate,
}

#[derive(Debug, Clone)]
pub struct MountTxnRecord {
    pub change: MountTxnChange,
    pub scope: ConfigScope,
    pub name: MountName,
    pub post_config: Config,
    pub pre_config: Config,
    pub shard_levels: gat_core::lock::LockShardLevels,
    pub phase: MountTxnPhase,
}

#[derive(Serialize, Deserialize)]
struct StagedRow {
    path: GatPath,
    oid: Oid,
}

/// A parseable mount journal whose semantic operation shape is unsafe to
/// interpret.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum MountJournalValidationError {
    #[error("an add transaction unexpectedly names an old target")]
    AddHasOldTarget,
    #[error("an add transaction does not name a new target")]
    AddMissingNewTarget,
    #[error("an update transaction does not name an old target")]
    UpdateMissingOldTarget,
    #[error("an update transaction does not name a new target")]
    UpdateMissingNewTarget,
    #[error("a remove transaction does not name an old target")]
    RemoveMissingOldTarget,
    #[error("a remove transaction unexpectedly names a new target")]
    RemoveHasNewTarget,
    #[error("a remove transaction unexpectedly names staged row windows")]
    RemoveHasStagedWindows,
    #[error("staged row window {window} is missing")]
    MissingStagedWindow { window: usize },
    #[error("staged-row storage contains an undeclared entry")]
    UnexpectedStagedEntry,
    #[error("staged row window {window} is empty")]
    EmptyStagedWindow { window: usize },
    #[error("staged row window {window} contains a row outside the recorded target")]
    StagedRowOutsideTarget { window: usize },
}

#[derive(Serialize)]
struct EncodedMountTxnRecord<'a> {
    version: u32,
    op: MountTxnOp,
    scope: &'static str,
    name: &'a MountName,
    old_target: Option<&'a GatPath>,
    new_target: Option<&'a GatPath>,
    post_config: &'a Config,
    pre_config: &'a Config,
    row_windows: usize,
    shard_levels: gat_core::lock::LockShardLevels,
    published: bool,
}

/// The fields every journal version shares, decoded before the rest so that a
/// journal from another version is reported as such.
#[derive(Deserialize)]
struct MountTxnHeader {
    version: u32,
    name: String,
}

#[derive(Deserialize)]
struct DecodedMountTxnRecord {
    op: MountTxnOp,
    scope: String,
    name: MountName,
    old_target: Option<GatPath>,
    new_target: Option<GatPath>,
    post_config: Config,
    pre_config: Config,
    row_windows: usize,
    shard_levels: gat_core::lock::LockShardLevels,
    published: bool,
}

#[derive(Debug, thiserror::Error)]
pub enum MountJournalError {
    #[error(transparent)]
    Path(#[from] WorktreePathError),
    #[error("staged mount rows do not form a valid lock")]
    InvalidRows(#[from] gat_core::lock::LockDomainError),
    #[error("could not {operation} the mount transaction journal at `{}`", path.display())]
    Io {
        operation: &'static str,
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("could not {operation} the mount transaction journal at `{}`", path.display())]
    Serde {
        operation: &'static str,
        path: PathBuf,
        #[source]
        source: serde_json::Error,
    },
    #[error(
        "mount transaction journal at {} names unknown config scope `{tag}`; \
         it may have been written by an incompatible gat version",
        path.display()
    )]
    UnknownConfigScope { path: PathBuf, tag: String },
    #[error(
        "mount transaction journal at {} has an unsupported version ({found}); an interrupted \
         mutation for mount `{name}` cannot be safely recovered by this build",
        path.display()
    )]
    UnsupportedVersion {
        path: PathBuf,
        found: u32,
        name: String,
    },
    #[error("mount transaction journal at {} is semantically invalid", path.display())]
    InvalidRecord {
        path: PathBuf,
        #[source]
        reason: MountJournalValidationError,
    },
    #[error(transparent)]
    Atomic(#[from] crate::atomic::AtomicError),
}

impl MountJournalError {
    fn io(operation: &'static str, path: impl Into<PathBuf>, source: std::io::Error) -> Self {
        Self::Io {
            operation,
            path: path.into(),
            source,
        }
    }

    fn serde(operation: &'static str, path: impl Into<PathBuf>, source: serde_json::Error) -> Self {
        Self::Serde {
            operation,
            path: path.into(),
            source,
        }
    }

    fn invalid(path: impl Into<PathBuf>, reason: MountJournalValidationError) -> Self {
        Self::InvalidRecord {
            path: path.into(),
            reason,
        }
    }
}

pub type Result<T> = std::result::Result<T, MountJournalError>;

#[derive(Debug, Clone)]
pub struct MountJournal {
    directory: std::sync::Arc<crate::local_directory::LocalDirectory>,
}

impl MountJournal {
    #[must_use]
    pub fn open(repository: &RepositoryLayout) -> Self {
        Self {
            directory: std::sync::Arc::clone(repository.local_directory()),
        }
    }

    fn path(&self) -> PathBuf {
        self.directory.path().join("mount-transaction.json")
    }

    fn staged_rows_dir(&self) -> PathBuf {
        self.directory.path().join("mount-transaction-rows")
    }

    fn staged_window_path(&self, window: usize) -> PathBuf {
        self.staged_rows_dir()
            .join(format!("window-{window:05}.json"))
    }

    /// Whether no transaction record exists, without reading or validating
    /// one. Only a definite `NotFound` counts as absent; any other outcome
    /// (present, or unobservable) returns `false` so the caller takes the
    /// locked path, where [`Self::read`] reports the real state or error.
    #[must_use]
    pub fn is_absent(&self) -> bool {
        matches!(
            std::fs::symlink_metadata(self.path()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound
        )
    }

    pub fn read(&self) -> Result<Option<MountTxnRecord>> {
        let path = self.path();
        let Some(body) = read_journal_text(&path)? else {
            return Ok(None);
        };
        let header: MountTxnHeader = serde_json::from_str(&body)
            .map_err(|source| MountJournalError::serde("parsing", &path, source))?;
        if header.version != MOUNT_TXN_VERSION {
            return Err(MountJournalError::UnsupportedVersion {
                path,
                found: header.version,
                name: header.name,
            });
        }
        let decoded: DecodedMountTxnRecord = serde_json::from_str(&body)
            .map_err(|source| MountJournalError::serde("parsing", &path, source))?;
        let scope =
            decode_scope(&decoded.scope).ok_or_else(|| MountJournalError::UnknownConfigScope {
                path: path.clone(),
                tag: decoded.scope.clone(),
            })?;
        let change = decode_change(
            &path,
            decoded.op,
            decoded.old_target,
            decoded.new_target,
            decoded.row_windows,
        )?;
        let record = MountTxnRecord {
            change,
            scope,
            name: decoded.name,
            post_config: decoded.post_config,
            pre_config: decoded.pre_config,
            shard_levels: decoded.shard_levels,
            phase: if decoded.published {
                MountTxnPhase::Regenerate
            } else {
                MountTxnPhase::Publish
            },
        };
        if record.phase == MountTxnPhase::Publish {
            if let Some(target) = record.change.new_target() {
                WorktreeClient::reject_infrastructure(target)?;
            }
            self.validate_staged_files(record.change.row_windows())?;
            gat_core::lock::validated::validate_entry_windows(
                self.validated_staged_windows(&record),
            )?;
        }
        Ok(Some(record))
    }

    pub fn write(&self, record: &MountTxnRecord) -> Result<()> {
        let path = self.path();
        let encoded = EncodedMountTxnRecord {
            version: MOUNT_TXN_VERSION,
            op: record.change.operation(),
            scope: encode_scope(record.scope),
            name: &record.name,
            old_target: record.change.old_target(),
            new_target: record.change.new_target(),
            post_config: &record.post_config,
            pre_config: &record.pre_config,
            row_windows: record.change.row_windows(),
            shard_levels: record.shard_levels,
            published: record.phase == MountTxnPhase::Regenerate,
        };
        let body = serde_json::to_string_pretty(&encoded)
            .map_err(|source| MountJournalError::serde("serializing", &path, source))?;
        self.ensure_directory()?;
        // The record holds two configurations, whose URLs can carry credentials.
        crate::atomic::write_atomic_private(&path, &body)?;
        sync_directory(self.directory.path())
    }

    fn ensure_directory(&self) -> Result<()> {
        self.directory
            .ensure()
            .map_err(|error| MountJournalError::io("initializing", error.path, error.source))
    }

    pub fn reset_staged_rows(&self) -> Result<()> {
        self.ensure_directory()?;
        let rows_dir = self.staged_rows_dir();
        remove_dir_if_exists(&rows_dir, "clearing")?;
        std::fs::create_dir_all(&rows_dir)
            .map_err(|source| MountJournalError::io("creating", rows_dir, source))
    }

    fn write_staged_window(&self, window: usize, rows: &[StagedRow]) -> Result<()> {
        let path = self.staged_window_path(window);
        let body = serde_json::to_string(rows)
            .map_err(|source| MountJournalError::serde("serializing", &path, source))?;
        self.ensure_directory()?;
        crate::atomic::write_atomic(&path, &body)?;
        Ok(())
    }

    fn read_staged_window(&self, window: usize) -> Result<Vec<StagedRow>> {
        let path = self.staged_window_path(window);
        let body = read_journal_text(&path)?.ok_or_else(|| {
            MountJournalError::io(
                "reading",
                &path,
                std::io::Error::from(std::io::ErrorKind::NotFound),
            )
        })?;
        serde_json::from_str(&body)
            .map_err(|source| MountJournalError::serde("parsing", path, source))
    }

    /// Read exactly the declared windows, rejecting empty windows, reserved
    /// paths and rows outside the destination before exposing logical entries.
    /// Remove transactions have no destination and therefore yield no rows.
    ///
    /// ```compile_fail
    /// fn unchecked(journal: &gat_io::MountJournal) {
    ///     let rows = journal.staged_windows(3);
    /// }
    /// ```
    pub fn validated_staged_windows<'a>(
        &'a self,
        record: &'a MountTxnRecord,
    ) -> impl Iterator<Item = Result<Vec<gat_core::lock::Entry>>> + 'a {
        record
            .change
            .new_target()
            .into_iter()
            .flat_map(move |target| {
                (0..record.change.row_windows()).map(move |window| {
                    let rows = self.read_staged_window(window)?;
                    if rows.is_empty() {
                        return Err(MountJournalError::invalid(
                            self.staged_window_path(window),
                            MountJournalValidationError::EmptyStagedWindow { window },
                        ));
                    }
                    rows.into_iter()
                        .map(|row| {
                            if !row.path.is_or_under(target) {
                                return Err(MountJournalError::invalid(
                                    self.staged_window_path(window),
                                    MountJournalValidationError::StagedRowOutsideTarget { window },
                                ));
                            }
                            WorktreeClient::reject_infrastructure(&row.path)?;
                            Ok(gat_core::lock::Entry {
                                path: row.path,
                                oid: row.oid,
                            })
                        })
                        .collect()
                })
            })
    }

    /// Project validated source rows into bounded, durable staging windows.
    /// The caller must have recovered any pending transaction first.
    ///
    /// # Errors
    ///
    /// Returns an error if the target or any projected row is reserved by
    /// Gat or Git, or the staging directory and windows cannot be written.
    pub fn stage_selected(
        &self,
        source: &ValidatedLock,
        selection: &Selection,
        target: &GatPath,
        window_size: NonZeroUsize,
    ) -> Result<usize> {
        // Even a selection without files reserves its target. Check the
        // projected names too, since Git metadata is reserved at any depth.
        WorktreeClient::reject_infrastructure(target)?;
        self.reset_staged_rows()?;
        self.write_selected_windows(source, selection, target, window_size)
            .and_then(|windows| {
                sync_directory(&self.staged_rows_dir())?;
                Ok(windows)
            })
            .inspect_err(|_| {
                // A late validation error can leave many windows. No journal
                // references them until staging has succeeded.
                let _ = self.remove_staged_rows();
            })
    }

    fn write_selected_windows(
        &self,
        source: &ValidatedLock,
        selection: &Selection,
        target: &GatPath,
        window_size: NonZeroUsize,
    ) -> Result<usize> {
        let window_size = window_size.get();
        let mut rows = Vec::with_capacity(window_size.min(source.len()));
        let mut windows = 0usize;
        for (relative, oid) in source.relative_entries(selection) {
            let path = match relative {
                gat_core::lexical_path::GatSubpathRef::Root => target.clone(),
                gat_core::lexical_path::GatSubpathRef::Path(path) => target.join_rel(path),
            };
            WorktreeClient::reject_infrastructure(&path)?;
            rows.push(StagedRow { path, oid });
            if rows.len() == window_size {
                self.write_staged_window(windows, &rows)?;
                windows += 1;
                rows.clear();
            }
        }
        if !rows.is_empty() {
            self.write_staged_window(windows, &rows)?;
            windows += 1;
        }
        Ok(windows)
    }

    /// Durably remove the journal, after which its staged rows may go.
    pub fn remove_journal(&self) -> Result<()> {
        if remove_file_if_exists(&self.path(), "removing")? {
            sync_directory(self.directory.path())?;
        }
        Ok(())
    }

    pub fn remove_staged_rows(&self) -> Result<()> {
        remove_dir_if_exists(&self.staged_rows_dir(), "removing")
    }

    fn validate_staged_files(&self, count: usize) -> Result<()> {
        let directory = self.staged_rows_dir();
        let Some(entries) = crate::local_directory::read_directory_if_present(&directory)
            .map_err(|source| MountJournalError::io("validating", &directory, source))?
        else {
            return if count == 0 {
                Ok(())
            } else {
                Err(MountJournalError::invalid(
                    directory,
                    MountJournalValidationError::MissingStagedWindow { window: 0 },
                ))
            };
        };
        let unexpected_entry = || {
            MountJournalError::invalid(
                &directory,
                MountJournalValidationError::UnexpectedStagedEntry,
            )
        };
        // Grow from observed entries, never from an untrusted journal count.
        let mut found = Vec::new();
        for entry in entries {
            let entry =
                entry.map_err(|source| MountJournalError::io("validating", &directory, source))?;
            let name = entry.file_name();
            let window = name
                .to_str()
                .and_then(parse_staged_window_name)
                .filter(|window| *window < count)
                .ok_or_else(unexpected_entry)?;
            let kind = entry
                .file_type()
                .map_err(|source| MountJournalError::io("validating", entry.path(), source))?;
            if !kind.is_file() {
                return Err(unexpected_entry());
            }
            found.push(window);
        }
        found.sort_unstable();
        if found.windows(2).any(|pair| pair[0] == pair[1]) {
            return Err(unexpected_entry());
        }
        let mut expected = 0;
        for window in found {
            if window != expected {
                break;
            }
            expected += 1;
        }
        if expected != count {
            return Err(MountJournalError::invalid(
                directory,
                MountJournalValidationError::MissingStagedWindow { window: expected },
            ));
        }
        Ok(())
    }
}

fn parse_staged_window_name(name: &str) -> Option<usize> {
    let digits = name.strip_prefix("window-")?.strip_suffix(".json")?;
    if digits.len() < 5
        || (digits.len() > 5 && digits.starts_with('0'))
        || !digits.bytes().all(|byte| byte.is_ascii_digit())
    {
        return None;
    }
    digits.parse().ok()
}

fn read_journal_text(path: &Path) -> Result<Option<String>> {
    super::read_text_if_present(path).map_err(|error| {
        let source = match error {
            super::JournalReadError::Io(source) => source,
            super::JournalReadError::NotRegular => std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "expected a regular journal file",
            ),
        };
        MountJournalError::io("reading", path, source)
    })
}

fn decode_change(
    path: &Path,
    op: MountTxnOp,
    old: Option<GatPath>,
    new: Option<GatPath>,
    windows: usize,
) -> Result<MountTxnChange> {
    use MountJournalValidationError as E;
    let invalid = |reason| MountJournalError::invalid(path, reason);
    match op {
        MountTxnOp::Add => {
            if old.is_some() {
                return Err(invalid(E::AddHasOldTarget));
            }
            Ok(MountTxnChange::Add {
                target: new.ok_or_else(|| invalid(E::AddMissingNewTarget))?,
                row_windows: windows,
            })
        }
        MountTxnOp::Update => Ok(MountTxnChange::Update {
            old_target: old.ok_or_else(|| invalid(E::UpdateMissingOldTarget))?,
            new_target: new.ok_or_else(|| invalid(E::UpdateMissingNewTarget))?,
            row_windows: windows,
        }),
        MountTxnOp::Remove => {
            let target = old.ok_or_else(|| invalid(E::RemoveMissingOldTarget))?;
            if new.is_some() {
                return Err(invalid(E::RemoveHasNewTarget));
            }
            if windows != 0 {
                return Err(invalid(E::RemoveHasStagedWindows));
            }
            Ok(MountTxnChange::Remove { target })
        }
    }
}

const fn encode_scope(scope: ConfigScope) -> &'static str {
    match scope {
        ConfigScope::Global => "global",
        ConfigScope::Project => "project",
        ConfigScope::Local => "local",
    }
}

fn decode_scope(tag: &str) -> Option<ConfigScope> {
    match tag {
        "global" => Some(ConfigScope::Global),
        "project" => Some(ConfigScope::Project),
        "local" => Some(ConfigScope::Local),
        _ => None,
    }
}

/// Durably record the entries of `path`.
fn sync_directory(path: &Path) -> Result<()> {
    crate::directory_sync::DirectorySync::Required
        .sync(path)
        .map_err(|source| MountJournalError::io("syncing", path, source))
}

/// Returns whether there was a file to remove.
fn remove_file_if_exists(path: &Path, operation: &'static str) -> Result<bool> {
    crate::local_directory::remove_file_if_present(path)
        .map_err(|source| MountJournalError::io(operation, path, source))
}

fn remove_dir_if_exists(path: &Path, operation: &'static str) -> Result<()> {
    match std::fs::remove_dir_all(path) {
        Ok(()) => Ok(()),
        Err(source) if source.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(source) => Err(MountJournalError::io(operation, path, source)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn layout(root: &Path) -> RepositoryLayout {
        RepositoryLayout::at(root.to_path_buf())
    }

    fn record() -> MountTxnRecord {
        MountTxnRecord {
            change: MountTxnChange::Add {
                target: GatPath::parse_canonical("data").unwrap(),
                row_windows: 0,
            },
            scope: ConfigScope::Project,
            name: MountName::from_string("data".to_string()),
            post_config: Config::default(),
            pre_config: Config::default(),
            shard_levels: gat_core::lock::LockShardLevels::FLAT,
            phase: MountTxnPhase::Publish,
        }
    }

    #[cfg(unix)]
    fn special_entry(path: &Path, kind: &str) {
        match kind {
            "directory" => std::fs::create_dir(path).unwrap(),
            "symlink" => {
                let target = path
                    .parent()
                    .unwrap()
                    .parent()
                    .unwrap()
                    .join("special-target.json");
                std::fs::write(&target, b"[]").unwrap();
                std::os::unix::fs::symlink(target, path).unwrap();
            }
            "dangling" => std::os::unix::fs::symlink(path.with_extension("missing"), path).unwrap(),
            "fifo" => assert!(
                std::process::Command::new("mkfifo")
                    .arg(path)
                    .status()
                    .unwrap()
                    .success()
            ),
            _ => unreachable!(),
        }
    }

    #[cfg(unix)]
    #[test]
    fn journal_entries_must_be_regular_files_even_when_symlink_targets_are_absent() {
        for kind in ["directory", "symlink", "dangling", "fifo"] {
            let tmp = tempfile::tempdir().unwrap();
            let journal = MountJournal::open(&layout(tmp.path()));
            journal.ensure_directory().unwrap();
            special_entry(&journal.path(), kind);
            assert!(
                matches!(journal.read(), Err(MountJournalError::Io { source, .. }) if source.kind() == std::io::ErrorKind::InvalidData),
                "{kind}"
            );
            assert!(std::fs::symlink_metadata(journal.path()).is_ok());
        }
    }

    #[cfg(unix)]
    #[test]
    fn staged_entries_are_checked_during_inventory_and_again_during_replay() {
        for kind in ["directory", "symlink", "dangling", "fifo"] {
            let tmp = tempfile::tempdir().unwrap();
            let journal = MountJournal::open(&layout(tmp.path()));
            journal.reset_staged_rows().unwrap();
            let mut transaction = record();
            transaction.change = MountTxnChange::Add {
                target: GatPath::parse_canonical("data").unwrap(),
                row_windows: 1,
            };
            journal.write(&transaction).unwrap();
            special_entry(&journal.staged_window_path(0), kind);
            assert!(
                matches!(
                    journal.read(),
                    Err(MountJournalError::InvalidRecord {
                        reason: MountJournalValidationError::UnexpectedStagedEntry,
                        ..
                    })
                ),
                "{kind}"
            );
            assert!(
                matches!(journal.validated_staged_windows(&transaction).next().unwrap(), Err(MountJournalError::Io { source, .. }) if source.kind() == std::io::ErrorKind::InvalidData),
                "{kind}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn staged_directory_symlinks_are_rejected_before_reading_external_rows() {
        let tmp = tempfile::tempdir().unwrap();
        let external = tempfile::tempdir().unwrap();
        let journal = MountJournal::open(&layout(tmp.path()));
        let mut transaction = record();
        transaction.change = MountTxnChange::Add {
            target: GatPath::parse_canonical("data").unwrap(),
            row_windows: 1,
        };
        journal.write(&transaction).unwrap();
        std::fs::write(external.path().join("window-00000.json"), b"[]").unwrap();
        std::os::unix::fs::symlink(external.path(), journal.staged_rows_dir()).unwrap();
        assert!(
            matches!(journal.read(), Err(MountJournalError::Io { source, .. }) if source.kind() == std::io::ErrorKind::InvalidData)
        );
        assert_eq!(
            std::fs::read(external.path().join("window-00000.json")).unwrap(),
            b"[]"
        );
    }

    #[test]
    fn window_inventory_requires_canonical_indices_and_reports_the_first_gap() {
        for index in [0, 1, 99_999, 100_000, usize::MAX] {
            assert_eq!(
                parse_staged_window_name(&format!("window-{index:05}.json")),
                Some(index)
            );
        }
        for invalid in [
            "window-0.json",
            "window-000001.json",
            "window-+0001.json",
            "window-00000.json.bak",
            "window-999999999999999999999999999999.json",
        ] {
            assert_eq!(parse_staged_window_name(invalid), None);
        }
        let tmp = tempfile::tempdir().unwrap();
        let journal = MountJournal::open(&layout(tmp.path()));
        journal.reset_staged_rows().unwrap();
        for window in [0, 2] {
            journal.write_staged_window(window, &[]).unwrap();
        }
        assert!(matches!(
            journal.validate_staged_files(usize::MAX),
            Err(MountJournalError::InvalidRecord {
                reason: MountJournalValidationError::MissingStagedWindow { window: 1 },
                ..
            })
        ));
        assert!(matches!(
            journal.validate_staged_files(1),
            Err(MountJournalError::InvalidRecord {
                reason: MountJournalValidationError::UnexpectedStagedEntry,
                ..
            })
        ));
    }

    #[test]
    fn replay_rejects_empty_windows_and_remove_has_no_row_source() {
        let tmp = tempfile::tempdir().unwrap();
        let journal = MountJournal::open(&layout(tmp.path()));
        journal.reset_staged_rows().unwrap();
        journal.write_staged_window(0, &[]).unwrap();
        let mut transaction = record();
        transaction.change = MountTxnChange::Add {
            target: GatPath::parse_canonical("data").unwrap(),
            row_windows: 1,
        };
        assert!(matches!(
            journal
                .validated_staged_windows(&transaction)
                .next()
                .unwrap(),
            Err(MountJournalError::InvalidRecord {
                reason: MountJournalValidationError::EmptyStagedWindow { window: 0 },
                ..
            })
        ));
        transaction.change = MountTxnChange::Remove {
            target: GatPath::parse_canonical("data").unwrap(),
        };
        assert!(
            journal
                .validated_staged_windows(&transaction)
                .next()
                .is_none()
        );
    }

    #[test]
    fn derives_stable_paths_and_window_names() {
        let repository = RepositoryLayout::at(PathBuf::from("/repo"));
        let journal = MountJournal::open(&repository);
        assert_eq!(
            journal.path(),
            PathBuf::from("/repo/.gat/mount-transaction.json")
        );
        assert_eq!(
            journal.staged_rows_dir(),
            PathBuf::from("/repo/.gat/mount-transaction-rows")
        );
        assert_eq!(
            journal.staged_window_path(12),
            PathBuf::from("/repo/.gat/mount-transaction-rows/window-00012.json")
        );
    }

    #[test]
    fn missing_journal_and_idempotent_removal_succeed() {
        let tmp = tempfile::tempdir().unwrap();
        let repository = layout(tmp.path());
        let journal = MountJournal::open(&repository);
        assert!(journal.read().unwrap().is_none());
        journal.remove_journal().unwrap();
        journal.remove_staged_rows().unwrap();
    }

    #[test]
    fn journal_round_trip_preserves_typed_payload_and_stable_scope_tag() {
        let tmp = tempfile::tempdir().unwrap();
        let repository = layout(tmp.path());
        let journal = MountJournal::open(&repository);
        journal.write(&record()).unwrap();

        let text = std::fs::read_to_string(journal.path()).unwrap();
        assert!(text.contains("\"scope\": \"project\""));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(journal.path())
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        let decoded = journal.read().unwrap().unwrap();
        assert_eq!(decoded.change.operation(), MountTxnOp::Add);
        assert_eq!(decoded.scope, ConfigScope::Project);
        assert_eq!(decoded.name.as_str(), "data");
        assert_eq!(decoded.change.new_target().unwrap().as_str(), "data");
        assert_eq!(decoded.change.row_windows(), 0);
    }

    /// Without read permission a directory still accepts renames but cannot be
    /// opened to be synced.
    #[cfg(unix)]
    #[test]
    fn journal_changes_report_a_failed_directory_sync() {
        use std::os::unix::fs::PermissionsExt as _;
        if !test_support_git::permission_denial_is_enforced() {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let journal = MountJournal::open(&layout(tmp.path()));
        journal.ensure_directory().unwrap();
        let mode = |mode| {
            let permissions = std::fs::Permissions::from_mode(mode);
            std::fs::set_permissions(journal.directory.path(), permissions).unwrap();
        };
        mode(0o300);
        let written = journal.write(&record());
        let removed = journal.remove_journal();
        mode(0o700);
        for result in [written, removed] {
            assert!(matches!(
                result,
                Err(MountJournalError::Io {
                    operation: "syncing",
                    ..
                })
            ));
        }
    }

    #[test]
    fn unsupported_version_and_unknown_scope_fail_closed() {
        let tmp = tempfile::tempdir().unwrap();
        let repository = layout(tmp.path());
        let journal = MountJournal::open(&repository);

        journal.write(&record()).unwrap();
        let mut wire: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(journal.path()).unwrap()).unwrap();
        wire["version"] = (MOUNT_TXN_VERSION + 1).into();
        // Another version may lack fields that this one requires.
        wire.as_object_mut().unwrap().remove("post_config");
        std::fs::write(journal.path(), serde_json::to_vec(&wire).unwrap()).unwrap();
        assert!(matches!(
            journal.read(),
            Err(MountJournalError::UnsupportedVersion { .. })
        ));

        journal.write(&record()).unwrap();
        let path = journal.path();
        let text = std::fs::read_to_string(&path)
            .unwrap()
            .replace("\"scope\": \"project\"", "\"scope\": \"future\"");
        std::fs::write(path, text).unwrap();
        assert!(matches!(
            journal.read(),
            Err(MountJournalError::UnknownConfigScope { .. })
        ));
    }

    #[test]
    fn staged_windows_round_trip_in_bounded_order() {
        let tmp = tempfile::tempdir().unwrap();
        let repository = layout(tmp.path());
        let journal = MountJournal::open(&repository);
        journal.reset_staged_rows().unwrap();
        let oid = Oid::from_hex(&"0".repeat(64)).unwrap();
        for window in 0..3 {
            journal
                .write_staged_window(
                    window,
                    &[StagedRow {
                        path: GatPath::from_canonical_string(format!("data/file-{window}"))
                            .unwrap(),
                        oid,
                    }],
                )
                .unwrap();
        }
        let mut transaction = record();
        transaction.change = MountTxnChange::Add {
            target: GatPath::parse_canonical("data").unwrap(),
            row_windows: 3,
        };
        let paths: Vec<_> = journal
            .validated_staged_windows(&transaction)
            .map(|rows| rows.unwrap().pop().unwrap().path)
            .collect();
        assert_eq!(
            paths,
            ["data/file-0", "data/file-1", "data/file-2"]
                .map(|path| GatPath::from_canonical_string(path.to_string()).unwrap())
        );
    }

    #[test]
    fn recovery_rejects_reserved_targets_and_projected_paths() {
        let tmp = tempfile::tempdir().unwrap();
        let journal = MountJournal::open(&layout(tmp.path()));
        let mut transaction = record();
        for (target, row) in [("gat.lock", None), ("data", Some("data/.git/config"))] {
            journal.reset_staged_rows().unwrap();
            transaction.change = MountTxnChange::Add {
                target: GatPath::parse_canonical(target).unwrap(),
                row_windows: usize::from(row.is_some()),
            };
            if let Some(path) = row {
                journal
                    .write_staged_window(
                        0,
                        &[StagedRow {
                            path: GatPath::parse_canonical(path).unwrap(),
                            oid: Oid::from_bytes([7; 32]),
                        }],
                    )
                    .unwrap();
            }
            journal.write(&transaction).unwrap();
            assert!(matches!(journal.read(), Err(MountJournalError::Path(
                WorktreePathError::ForbiddenInfrastructurePath { path }
            )) if path == row.unwrap_or(target)));
        }
    }

    #[test]
    fn journal_read_rejects_conflicts_across_staged_windows() {
        let tmp = tempfile::tempdir().unwrap();
        let journal = MountJournal::open(&layout(tmp.path()));
        journal.reset_staged_rows().unwrap();
        let mut transaction = record();
        transaction.change = MountTxnChange::Add {
            target: GatPath::parse_canonical("data").unwrap(),
            row_windows: 3,
        };
        journal.write(&transaction).unwrap();
        for last in ["data/file.bin", "data/a", "data/file/child"] {
            for (window, path) in ["data/file", "data/file.bin", last].into_iter().enumerate() {
                journal
                    .write_staged_window(
                        window,
                        &[StagedRow {
                            path: GatPath::parse_canonical(path).unwrap(),
                            oid: Oid::from_bytes([7; 32]),
                        }],
                    )
                    .unwrap();
            }
            assert!(
                matches!(journal.read(), Err(MountJournalError::InvalidRows(_))),
                "{last}"
            );
        }
    }

    #[test]
    fn operation_target_and_window_combinations_fail_closed_at_decoding() {
        use MountJournalValidationError as E;
        let tmp = tempfile::tempdir().unwrap();
        let journal = MountJournal::open(&layout(tmp.path()));
        for (op, old, new, windows, expected) in [
            ("Add", Some("data"), Some("data"), 0, E::AddHasOldTarget),
            ("Add", None, None, 0, E::AddMissingNewTarget),
            ("Update", None, Some("data"), 0, E::UpdateMissingOldTarget),
            ("Update", Some("data"), None, 0, E::UpdateMissingNewTarget),
            ("Remove", None, None, 0, E::RemoveMissingOldTarget),
            (
                "Remove",
                Some("data"),
                Some("data"),
                0,
                E::RemoveHasNewTarget,
            ),
            ("Remove", Some("data"), None, 1, E::RemoveHasStagedWindows),
        ] {
            journal.write(&record()).unwrap();
            let mut wire: serde_json::Value =
                serde_json::from_str(&std::fs::read_to_string(journal.path()).unwrap()).unwrap();
            wire["op"] = op.into();
            wire["old_target"] = old.into();
            wire["new_target"] = new.into();
            wire["row_windows"] = windows.into();
            std::fs::write(journal.path(), serde_json::to_vec(&wire).unwrap()).unwrap();
            assert!(
                matches!(journal.read(), Err(MountJournalError::InvalidRecord { reason, .. }) if reason == expected)
            );
        }
    }

    #[test]
    fn completed_publication_does_not_require_staged_rows() {
        let tmp = tempfile::tempdir().unwrap();
        let repository = layout(tmp.path());
        let journal = MountJournal::open(&repository);
        let mut completed = record();
        completed.change = MountTxnChange::Add {
            target: GatPath::parse_canonical("data").unwrap(),
            row_windows: 1,
        };
        completed.phase = MountTxnPhase::Regenerate;
        journal.write(&completed).unwrap();
        assert_eq!(
            journal.read().unwrap().unwrap().phase,
            MountTxnPhase::Regenerate
        );
        completed.phase = MountTxnPhase::Publish;
        journal.write(&completed).unwrap();
        assert!(matches!(
            journal.read(),
            Err(MountJournalError::InvalidRecord {
                reason: MountJournalValidationError::MissingStagedWindow { window: 0 },
                ..
            })
        ));
    }

    #[test]
    fn journal_read_rejects_missing_and_extra_staged_windows() {
        let tmp = tempfile::tempdir().unwrap();
        let repository = layout(tmp.path());
        let journal = MountJournal::open(&repository);
        let mut missing = record();
        missing.change = MountTxnChange::Add {
            target: GatPath::parse_canonical("data").unwrap(),
            row_windows: 1,
        };
        journal.write(&missing).unwrap();
        assert!(matches!(
            journal.read(),
            Err(MountJournalError::InvalidRecord {
                reason: MountJournalValidationError::MissingStagedWindow { window: 0 },
                ..
            })
        ));

        journal.reset_staged_rows().unwrap();
        journal
            .write_staged_window(
                0,
                &[StagedRow {
                    path: GatPath::parse_canonical("data/a.bin").unwrap(),
                    oid: Oid::from_hex(&"a".repeat(64)).unwrap(),
                }],
            )
            .unwrap();
        journal.write(&record()).unwrap();
        assert!(matches!(
            journal.read(),
            Err(MountJournalError::InvalidRecord {
                reason: MountJournalValidationError::UnexpectedStagedEntry,
                ..
            })
        ));
    }

    #[test]
    fn staged_rows_must_stay_within_the_recorded_target() {
        let tmp = tempfile::tempdir().unwrap();
        let repository = layout(tmp.path());
        let journal = MountJournal::open(&repository);
        journal.reset_staged_rows().unwrap();
        journal
            .write_staged_window(
                0,
                &[StagedRow {
                    path: GatPath::parse_canonical("outside/a.bin").unwrap(),
                    oid: Oid::from_hex(&"a".repeat(64)).unwrap(),
                }],
            )
            .unwrap();
        let mut transaction = record();
        transaction.change = MountTxnChange::Add {
            target: GatPath::parse_canonical("data").unwrap(),
            row_windows: 1,
        };
        journal.write(&transaction).unwrap();
        assert!(matches!(
            journal.read(),
            Err(MountJournalError::InvalidRecord {
                reason: MountJournalValidationError::StagedRowOutsideTarget { window: 0 },
                ..
            })
        ));
    }
}
