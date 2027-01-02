//! The lock files recorded in a repository's history and in the Git indexes
//! of its worktrees.

use std::path::{Path, PathBuf};

use gat_core::history::HistorySelection;
use gat_core::lock::validated::ValidatedLockFile;
use gix::bstr::{BStr, ByteSlice};
use gix::index::entry::{Flags, Stage};

use super::{LockSnapshotError, STAGED_LABEL, ShardReader, TreeReader, require_file};
use crate::git::GitReader;
use crate::git::history::{self, GitHistoryError, HistoryCoverage, SeenLockContent};

/// Every entry of `gat.lock` in one index, at any stage of a merge.
///
/// In a file/directory conflict Git moves the flat lock to `gat.lock~<ref>`.
/// Only conflict stages can be displaced locks. A staged backup is unrelated.
/// Git also omits intent-to-add placeholders from the staged tree.
pub(super) fn lock_entries(
    index: &gix::index::State,
) -> impl Iterator<Item = (&gix::index::Entry, &BStr)> {
    index
        .prefixed_entries(b"gat.lock".as_bstr())
        .unwrap_or_default()
        .iter()
        .map(|entry| (entry, entry.path(index)))
        .filter(|(entry, path)| {
            let displaced = entry.stage() != Stage::Unconflicted
                && path.starts_with(b"gat.lock~")
                && !path.contains(&b'/');
            (*path == "gat.lock" || path.starts_with(b"gat.lock/") || displaced)
                && !entry.flags.contains(Flags::INTENT_TO_ADD)
        })
}

/// Failure to read a lock file that the index of one worktree records.
#[derive(Debug, thiserror::Error)]
#[error("could not read the staged lock of the worktree `{}`", worktree.display())]
pub struct IndexLockError {
    /// The worktree, or the Git directory of a bare repository.
    pub worktree: PathBuf,
    pub source: LockSnapshotError,
}

/// Reads the lock files that a repository records in Git. Each distinct file
/// is lent once, however many commits and indexes record it and however often
/// they are visited.
pub struct RecordedLockFiles<'a> {
    reader: &'a GitReader,
    seen: SeenLockContent,
}

impl<'a> RecordedLockFiles<'a> {
    pub(in crate::git) fn new(reader: &'a GitReader) -> Self {
        Self {
            reader,
            seen: SeenLockContent::default(),
        }
    }

    /// Lend each unseen lock file or shard reachable from the selected commits.
    ///
    /// History also covers older shard layouts, so only individual documents
    /// are validated here. Use [`LockSnapshot::read_lock`] to check the
    /// placement and consistency of all files at one revision.
    ///
    /// # Errors
    ///
    /// Returns the visitor's error, a [`GitHistoryError`] when history cannot
    /// be traversed, or a lock error when a historical lock is invalid.
    ///
    /// [`LockSnapshot::read_lock`]: super::LockSnapshot::read_lock
    pub fn visit_history<E>(
        &mut self,
        selection: &HistorySelection,
        visit: impl FnMut(&ValidatedLockFile<'_>) -> Result<(), E>,
    ) -> Result<HistoryCoverage, E>
    where
        E: From<GitHistoryError> + From<gat_core::lock::LockDomainError>,
    {
        self.visit_history_while(selection, || Ok(()), visit)
    }

    /// Like [`Self::visit_history`], with a fallible checkpoint before
    /// resolution and during both the ancestor and lock walks.
    ///
    /// # Errors
    /// Propagates checkpoint errors even if no selected commit has a lock.
    pub fn visit_history_while<E>(
        &mut self,
        selection: &HistorySelection,
        check: impl Fn() -> Result<(), E>,
        visit: impl FnMut(&ValidatedLockFile<'_>) -> Result<(), E>,
    ) -> Result<HistoryCoverage, E>
    where
        E: From<GitHistoryError> + From<gat_core::lock::LockDomainError>,
    {
        history::visit_lock_files(&self.reader.repo, selection, &mut self.seen, check, visit)
    }

    /// Lend each unseen lock file in the index of every worktree, main and
    /// linked, including every side of an unresolved merge. The sides need not
    /// agree on one shard layout, so only individual documents are validated.
    ///
    /// A registered worktree keeps its index even if its directory is gone.
    ///
    /// # Errors
    ///
    /// Returns [`IndexLockError`] when the worktrees cannot be listed, or an
    /// index or a lock file in it cannot be read.
    pub fn visit_indexes(
        &mut self,
        mut visit: impl FnMut(&ValidatedLockFile<'_>),
    ) -> Result<(), IndexLockError> {
        let unlisted = |source| IndexLockError {
            worktree: self.reader.root.clone(),
            source: LockSnapshotError::Index(Box::new(source)),
        };
        let worktrees = self
            .reader
            .repo
            .worktrees_including_main()
            .map_err(unlisted)?;
        for worktree in worktrees {
            let worktree = worktree.map_err(unlisted)?;
            visit_index(self.reader, &worktree, &mut self.seen, &mut visit).map_err(|source| {
                IndexLockError {
                    worktree: worktree
                        .workdir()
                        .map_or_else(|| worktree.git_dir().to_path_buf(), Path::to_path_buf),
                    source,
                }
            })?;
        }
        Ok(())
    }
}

fn visit_index(
    reader: &GitReader,
    worktree: &gix::Repository,
    seen: &mut SeenLockContent,
    visit: &mut impl FnMut(&ValidatedLockFile<'_>),
) -> Result<(), LockSnapshotError> {
    if matches!(worktree.index_path().try_exists(), Ok(false)) {
        return Ok(());
    }
    // A shared snapshot is only refreshed when the file's timestamp changes,
    // which can hide an update made right after the previous visit.
    let index = worktree
        .open_index()
        .map_err(|source| LockSnapshotError::Index(Box::new(source)))?;
    let shards = ShardReader::new(STAGED_LABEL);
    let mut visit_blob = |id: gix::ObjectId| {
        if !seen.record_blob(id) {
            return Ok(());
        }
        let blob = reader.repo.find_blob(id).map_err(|source| {
            LockSnapshotError::object(format!("reading {STAGED_LABEL} blob"), source)
        })?;
        visit(&shards.decode(&blob.data)?);
        Ok(())
    };
    for (entry, path) in lock_entries(&index) {
        if entry.mode.is_sparse() {
            let mut files = Vec::new();
            TreeReader::new(reader).collect_shards(
                STAGED_LABEL,
                &path.to_str_lossy(),
                entry.id,
                &mut files,
            )?;
            files.iter().try_for_each(|file| visit_blob(file.blob))?;
        } else {
            require_file(STAGED_LABEL, &path.to_str_lossy(), entry.mode)?;
            visit_blob(entry.id)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use gat_core::oid::Oid;

    fn git(root: &Path, args: &[&str]) {
        test_support_git::run_git(root, args);
    }

    fn lock(byte: &str) -> String {
        format!(
            "{}\n{}\t{byte}.bin\n",
            gat_core::lock::VERSION,
            byte.repeat(64)
        )
    }

    fn reader(root: &Path) -> GitReader {
        GitReader::open_at_path(root).unwrap()
    }

    /// The object IDs lent by one visit.
    fn visited(files: &mut RecordedLockFiles<'_>) -> Vec<Oid> {
        let mut oids = Vec::new();
        files
            .visit_indexes(|file| oids.extend(file.oids()))
            .unwrap();
        oids.sort_unstable();
        oids
    }

    fn oids<const N: usize>(bytes: [&str; N]) -> [Oid; N] {
        bytes.map(|byte| Oid::from_hex(&byte.repeat(64)).unwrap())
    }

    #[test]
    fn repeated_visits_lend_only_newly_staged_files() {
        let tmp = test_support_git::empty_git_repo();
        let root = tmp.path();
        let reader = reader(root);
        let mut files = reader.recorded_lock_files();
        assert!(visited(&mut files).is_empty(), "there is no index yet");

        for byte in ["a", "b"] {
            std::fs::write(root.join("gat.lock"), lock(byte)).unwrap();
            git(root, &["add", "gat.lock"]);
            assert_eq!(visited(&mut files), oids([byte]));
            assert!(visited(&mut files).is_empty());
        }
    }

    #[test]
    fn a_file_in_an_index_and_in_history_is_lent_once() {
        let tmp = test_support_git::empty_git_repo();
        let root = tmp.path();
        let selection = HistorySelection::conservative_default();
        let reader = reader(root);
        let mut files = reader.recorded_lock_files();
        let commit = |byte: &str| {
            std::fs::write(root.join("gat.lock"), lock(byte)).unwrap();
            test_support_git::commit_all(root, byte);
        };
        let history = |files: &mut RecordedLockFiles<'_>| {
            let mut oids = Vec::new();
            files
                .visit_history::<Box<dyn std::error::Error>>(&selection, |file| {
                    oids.extend(file.oids());
                    Ok(())
                })
                .unwrap();
            oids
        };

        commit("a");
        assert_eq!(visited(&mut files), oids(["a"]));
        commit("b");
        assert_eq!(history(&mut files), oids(["b"]));
        assert!(visited(&mut files).is_empty());
    }

    #[test]
    fn only_lock_files_that_would_be_committed_are_read() {
        let tmp = test_support_git::empty_git_repo();
        let root = tmp.path();
        std::fs::write(root.join("gat.lock"), lock("a")).unwrap();
        for backup in ["gat.lock.bak", "gat.lock~", "gat.lock~HEAD"] {
            std::fs::write(root.join(backup), "not a lock").unwrap();
            git(root, &["add", backup]);
        }
        git(root, &["add", "--intent-to-add", "gat.lock"]);

        let reader = reader(root);
        assert!(visited(&mut reader.recorded_lock_files()).is_empty());
    }

    #[test]
    fn a_flat_lock_displaced_by_a_sharded_lock_is_still_in_the_merge() {
        let tmp = test_support_git::empty_git_repo();
        let root = tmp.path();
        git(root, &["commit", "-q", "--allow-empty", "-m", "base"]);
        git(root, &["checkout", "-q", "--detach"]);
        std::fs::write(root.join("gat.lock"), lock("a")).unwrap();
        test_support_git::commit_all(root, "flat");
        let incoming = test_support_git::run_git(root, &["rev-parse", "HEAD"]);
        let incoming = std::str::from_utf8(&incoming.stdout).unwrap().trim();

        git(root, &["checkout", "-q", "main"]);
        std::fs::create_dir(root.join("gat.lock")).unwrap();
        std::fs::write(root.join("gat.lock/b0.tsv"), lock("b")).unwrap();
        test_support_git::commit_all(root, "sharded");
        let merge = test_support_git::GitCommand::new(root, &["merge", incoming]).output();
        assert_eq!(merge.status.code(), Some(1));

        let reader = reader(root);
        assert_eq!(visited(&mut reader.recorded_lock_files()), oids(["a", "b"]));
        assert!(matches!(
            reader.staged_lock_snapshot(),
            Err(LockSnapshotError::UnmergedIndex { .. })
        ));
    }

    #[test]
    fn a_sparse_index_directory_is_expanded() {
        let tmp = test_support_git::empty_git_repo();
        let root = tmp.path();
        std::fs::create_dir(root.join("gat.lock")).unwrap();
        for byte in ["a", "b"] {
            std::fs::write(root.join(format!("gat.lock/{byte}0.tsv")), lock(byte)).unwrap();
        }
        test_support_git::commit_all(root, "sharded");
        git(
            root,
            &["sparse-checkout", "init", "--cone", "--sparse-index"],
        );
        let reader = reader(root);
        let index = reader.repo.open_index().unwrap();
        assert!(lock_entries(&index).all(|(entry, _)| entry.mode.is_sparse()));

        assert_eq!(visited(&mut reader.recorded_lock_files()), oids(["a", "b"]));
    }

    #[test]
    fn an_unusable_index_names_its_worktree() {
        let tmp = test_support_git::empty_git_repo();
        let root = tmp.path().join("main");
        let linked = tmp.path().join("linked");
        std::fs::create_dir(&root).unwrap();
        git(&root, &["init", "-q"]);
        std::fs::write(root.join("file"), "").unwrap();
        test_support_git::commit_all(&root, "initial");
        git(
            &root,
            &[
                "worktree",
                "add",
                "-q",
                "--detach",
                linked.to_str().unwrap(),
            ],
        );
        std::fs::write(linked.join("gat.lock"), "not a lock").unwrap();
        git(&linked, &["add", "gat.lock"]);
        let failure = || {
            let reader = reader(&root);
            let error = reader
                .recorded_lock_files()
                .visit_indexes(|_| {})
                .unwrap_err();
            assert_eq!(
                error.worktree.canonicalize().unwrap(),
                linked.canonicalize().unwrap()
            );
            error.source
        };
        assert!(matches!(failure(), LockSnapshotError::Invalid { .. }));

        std::fs::write(root.join(".git/worktrees/linked/index"), "not an index").unwrap();
        assert!(matches!(failure(), LockSnapshotError::Index(_)));
    }
}
