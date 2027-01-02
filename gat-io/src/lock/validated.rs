//! Read access to a complete repository lock after cross-file validation.

use super::{Lock, LockShardId, LockShardLevels, merged_rows};
use gat_core::lexical_path::{GatPathRef, GatSubpathRef};
use gat_core::lock::validated::ValidatedLockFile;
use gat_core::lock::{Entry, EntryRef};
use gat_core::oid::Oid;
use gat_core::selection::Selection;
use rayon::prelude::*;

/// Row syntax and order are known. Placement and file/directory
/// conflicts still need to be checked across the complete file set.
pub(crate) type DecodedShard = (LockShardId, ValidatedLockFile<'static>);

/// A fully validated logical lock. Callers borrow paths from the retained
/// file views. Iteration and lookup never read the filesystem again.
#[derive(Debug, Default)]
pub struct ValidatedLock {
    pub(super) files: Vec<DecodedShard>,
}

impl From<ValidatedLockFile<'static>> for ValidatedLock {
    fn from(file: ValidatedLockFile<'static>) -> Self {
        Self {
            files: vec![(LockShardId::flat(), file)],
        }
    }
}

/// Check every row before checkout, including those outside the selection.
/// An inspection of Git history or a listing need not materialize any path.
pub(super) fn check_worktree_paths(file: &ValidatedLockFile<'_>) -> super::Result<()> {
    // Adjacent paths often share a whole parent. Only the name check is
    // reusable, and only for exactly the same decoded directory text.
    let mut checked_parent = "";
    for (path, _) in file.rows() {
        let path = path.as_str();
        let (parent, name) = path.rsplit_once('/').unwrap_or(("", path));
        if (parent != checked_parent && crate::worktree::enters_git_directory(parent))
            || crate::worktree::is_git_directory_name(name)
        {
            return Err(super::LockError::GitDirectoryPath {
                path: path.to_owned(),
            });
        }
        checked_parent = parent;
    }
    Ok(())
}

/// Merge independently sorted streams with one pending entry per file.
pub(crate) fn merged_entries<'a>(
    files: impl ExactSizeIterator<Item = impl Iterator<Item = EntryRef<'a>>>,
) -> impl Iterator<Item = EntryRef<'a>> {
    let rows = files.map(|entries| entries.map(|entry| (entry.path, entry.oid)));
    merged_rows(rows).map(|(path, oid, _)| EntryRef { path, oid })
}

impl ValidatedLock {
    /// Number of tracked paths, computed from the certified row counts.
    #[must_use]
    pub fn len(&self) -> usize {
        self.files.iter().map(|(_, file)| file.len()).sum()
    }

    /// A plain scope is one exact range per certified file. Globs still
    /// require matching each candidate.
    pub(crate) fn selected_len(&self, selection: &Selection) -> Option<usize> {
        (!selection.has_globs()).then(|| {
            self.files
                .iter()
                .map(|(_, file)| file.scoped_entries(selection.scope_path()).len())
                .sum()
        })
    }

    /// The shard depth of the files that supplied the rows, or `None` if
    /// there were no files.
    #[must_use]
    pub fn shard_levels(&self) -> Option<LockShardLevels> {
        self.files.first().map(|(id, _)| id.levels())
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.files.iter().all(|(_, file)| file.is_empty())
    }

    /// Borrow every entry in storage order, with no global ordering guarantee.
    pub fn entries(&self) -> impl DoubleEndedIterator<Item = EntryRef<'_>> {
        self.files.iter().flat_map(|(_, file)| file.entries())
    }

    /// Borrow selected entries in path order, keeping at most one pending
    /// match per file. With no selection this visits the complete lock.
    pub fn ordered_entries(
        &self,
        selection: Option<&Selection>,
    ) -> impl Iterator<Item = EntryRef<'_>> {
        merged_entries(self.selected_shards(selection).map(|(_, entries)| entries))
    }

    /// The greatest path is the maximum of the shard tails.
    #[must_use]
    pub fn last_path(&self) -> Option<GatPathRef<'_>> {
        self.files
            .iter()
            .filter_map(|(_, file)| file.entries().next_back().map(|row| row.path))
            .max()
    }

    /// Borrow just the paths in lexical order.
    pub fn ordered_paths(&self) -> impl Iterator<Item = GatPathRef<'_>> {
        super::merged_paths(self.files.iter().map(|(_, file)| file.rows()))
    }

    /// Borrow each shard in ID order, with its selected entries in path order.
    /// Comparisons of equal layouts can pair these without a global merge.
    pub fn selected_shards(
        &self,
        selection: Option<&Selection>,
    ) -> impl ExactSizeIterator<Item = (LockShardId, impl Iterator<Item = EntryRef<'_>>)> {
        self.files
            .iter()
            .map(move |(id, file)| (*id, file.selected_entries(selection)))
    }

    /// Borrow the entries of one shard, or none if it does not exist.
    pub(crate) fn shard_entries(&self, id: LockShardId) -> impl Iterator<Item = EntryRef<'_>> {
        self.files
            .binary_search_by_key(&id, |(id, _)| *id)
            .into_iter()
            .flat_map(|index| self.files[index].1.entries())
    }

    /// Reparenting needs each selected name relative to its scope. Keep
    /// the original path as the merge key and filter before the merge.
    pub(crate) fn relative_entries<'a>(
        &'a self,
        selection: &'a Selection,
    ) -> impl Iterator<Item = (GatSubpathRef<'a>, Oid)> {
        let rows = self.files.iter().map(|(_, file)| {
            file.scoped_entries(selection.scope_path())
                .filter_map(|entry| {
                    let relative = selection.selected_relative(entry.path)?;
                    Some((entry.path, (relative, entry.oid)))
                })
        });
        merged_rows(rows).map(|(_, item, _)| item)
    }

    /// Group copies of the same object together, in path order within each
    /// group. Recovery and repair build this index only when needed.
    #[must_use]
    pub fn copies_by_oid(&self, selection: Option<&Selection>) -> Vec<EntryRef<'_>> {
        let mut copies = Vec::new();
        if let Some(scope) = selection.filter(|scope| !scope.is_unrestricted()) {
            copies.extend(self.selected_shards(Some(scope)).flat_map(|(_, rows)| rows));
        } else {
            copies.reserve(self.len());
            copies.extend(self.entries());
        }
        copies.par_sort_unstable_by(|a, b| a.oid.cmp(&b.oid).then_with(|| a.path.cmp(&b.path)));
        copies
    }

    pub(super) fn into_oids(self) -> impl Iterator<Item = Oid> {
        self.files
            .into_iter()
            .flat_map(|(_, file)| file.into_oids())
    }

    pub(crate) fn find(
        &self,
        path: gat_core::lexical_path::GatPathRef<'_>,
    ) -> Option<EntryRef<'_>> {
        let (first, _) = self.files.first()?;
        let levels = first.levels();
        let id = gat_core::lock::LockShardId::for_path(path, levels);
        let index = self.files.binary_search_by_key(&id, |(id, _)| *id).ok()?;
        let (_, file) = &self.files[index];
        file.find(path.as_str())
    }

    /// Materialize mutable entries in storage order, releasing each source
    /// as it is consumed. Use [`Self::ordered_entries`] for global path order.
    #[must_use]
    pub fn into_lock(self) -> Lock {
        let mut entries = Vec::with_capacity(self.len());
        for (_, file) in self.files {
            entries.extend(file.entries().map(Entry::from));
        }
        Lock { entries }
    }
}
