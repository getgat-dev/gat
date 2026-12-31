//! The lock files recorded in the Git indexes of a repository's worktrees.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use gat_core::lock::validated::ValidatedLockFile;
use gix::bstr::{BStr, ByteSlice};
use gix::index::entry::Flags;

use super::{LockSnapshotError, STAGED_LABEL, ShardReader, TreeReader, require_file};
use crate::git::GitReader;

/// Every entry of `gat.lock` in one index, at any stage of a merge.
///
/// Git omits intent-to-add placeholders from the staged tree, so they are
/// left out here as well.
pub(super) fn lock_entries(
    index: &gix::index::State,
) -> impl Iterator<Item = (&gix::index::Entry, &BStr)> {
    index
        .prefixed_entries(b"gat.lock".as_bstr())
        .unwrap_or_default()
        .iter()
        .map(|entry| (entry, entry.path(index)))
        .filter(|(entry, path)| {
            (*path == "gat.lock" || path.starts_with(b"gat.lock/"))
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

/// Reads the lock files in the indexes of every worktree, main and linked.
/// Each distinct file is lent once, however often the indexes are visited.
pub struct IndexLockFiles<'a> {
    reader: &'a GitReader,
    seen: HashSet<gix::ObjectId>,
}

impl<'a> IndexLockFiles<'a> {
    pub(in crate::git) fn new(reader: &'a GitReader) -> Self {
        Self {
            reader,
            seen: HashSet::new(),
        }
    }

    /// Lend the lock files recorded since the last visit, including every
    /// side of an unresolved merge. The sides need not agree on one shard
    /// layout, so only individual documents are validated.
    ///
    /// A registered worktree keeps its index even if its directory is gone.
    ///
    /// # Errors
    ///
    /// Returns [`IndexLockError`] when the worktrees cannot be listed, or an
    /// index or a lock file in it cannot be read.
    pub fn visit(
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
    seen: &mut HashSet<gix::ObjectId>,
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
        if !seen.insert(id) {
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
    fn visited(files: &mut IndexLockFiles<'_>) -> Vec<Oid> {
        let mut oids = Vec::new();
        files.visit(|file| oids.extend(file.oids())).unwrap();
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
        let mut files = reader.index_lock_files();
        assert!(visited(&mut files).is_empty(), "there is no index yet");

        for byte in ["a", "b"] {
            std::fs::write(root.join("gat.lock"), lock(byte)).unwrap();
            git(root, &["add", "gat.lock"]);
            assert_eq!(visited(&mut files), oids([byte]));
            assert!(visited(&mut files).is_empty());
        }
    }

    #[test]
    fn only_lock_files_that_would_be_committed_are_read() {
        let tmp = test_support_git::empty_git_repo();
        let root = tmp.path();
        std::fs::write(root.join("gat.lock"), lock("a")).unwrap();
        std::fs::write(root.join("gat.lock.bak"), "not a lock").unwrap();
        git(root, &["add", "gat.lock.bak"]);
        git(root, &["add", "--intent-to-add", "gat.lock"]);

        let reader = reader(root);
        assert!(visited(&mut reader.index_lock_files()).is_empty());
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

        assert_eq!(visited(&mut reader.index_lock_files()), oids(["a", "b"]));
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
            let error = reader.index_lock_files().visit(|_| {}).unwrap_err();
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
