//! Read access to a complete repository lock after cross-file validation.

use super::{Lock, LockShardId, merged_rows};
use gat_core::lexical_path::{GatPathRef, GatSubpathRef};
use gat_core::lock::validated::ValidatedLockFile;
use gat_core::lock::{Entry, EntryRef};
use gat_core::oid::Oid;
use gat_core::selection::Selection;
use rayon::prelude::*;
use std::collections::HashSet;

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

impl ValidatedLock {
    /// Take both groups only when the decoded paths match file by file.
    /// The second group then shares the first group's placement and
    /// directory checks. A mismatch leaves both inputs for full validation.
    pub(crate) fn take_content_edit(
        before: &mut Vec<DecodedShard>,
        after: &mut Vec<DecodedShard>,
    ) -> super::Result<Option<(Self, Self)>> {
        let same_paths = before.len() == after.len()
            && before
                .iter()
                .zip(after.iter())
                .all(|((left_id, left), (right_id, right))| {
                    left_id == right_id
                        && left.len() == right.len()
                        && left
                            .entries()
                            .map(|row| row.path)
                            .eq(right.entries().map(|row| row.path))
                });
        if !same_paths {
            return Ok(None);
        }
        let left = Self::from_files(std::mem::take(before))?;
        let right = Self {
            files: std::mem::take(after),
        };
        Ok(Some((left, right)))
    }

    /// Keep a single copy of each common file while checking both lock
    /// generations. The remaining files retain their original ID order.
    pub(crate) fn move_shared_files(
        &mut self,
        shared: &HashSet<LockShardId>,
        into: &mut Vec<DecodedShard>,
    ) {
        into.extend(self.files.extract_if(.., |(id, _)| shared.contains(id)));
        into.sort_unstable_by_key(|(id, _)| *id);
    }

    /// Number of tracked paths, computed from the certified row counts.
    #[must_use]
    pub fn len(&self) -> usize {
        self.files.iter().map(|(_, file)| file.len()).sum()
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
        let rows = self
            .selected_shards(selection)
            .map(|(_, entries)| entries.map(|entry| (entry.path, entry.oid)));
        merged_rows(rows).map(|(path, oid, _)| EntryRef { path, oid })
    }

    pub(crate) fn ordered_paths(&self) -> impl Iterator<Item = GatPathRef<'_>> {
        super::merged_paths(self.files.iter().map(|(_, file)| file.rows()))
    }

    /// Borrow each shard in ID order, with its selected entries in path order.
    /// Comparisons of equal layouts can pair these without a global merge.
    pub fn selected_shards(
        &self,
        selection: Option<&Selection>,
    ) -> impl Iterator<Item = (LockShardId, impl Iterator<Item = EntryRef<'_>>)> {
        self.files
            .iter()
            .map(move |(id, file)| (*id, file.selected_entries(selection)))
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

    pub(crate) fn find(&self, path: &str) -> Option<EntryRef<'_>> {
        let (first, _) = self.files.first()?;
        let levels = first.levels();
        let id = gat_core::lock::validated::shard_id_for_path(path, levels);
        let index = self.files.binary_search_by_key(&id, |(id, _)| *id).ok()?;
        let (_, file) = &self.files[index];
        file.find(path)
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
