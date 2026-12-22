//! Read access to a complete repository lock after cross-file validation.

use super::{Lock, merged_rows};
use gat_core::lexical_path::GatSubpathRef;
use gat_core::lock::validated::ValidatedLockFile;
use gat_core::lock::{Entry, EntryRef};
use gat_core::oid::Oid;
use gat_core::selection::Selection;
use rayon::prelude::*;

/// A fully validated logical lock. Callers borrow paths from the retained
/// file views. Iteration and lookup never read the filesystem again.
#[derive(Debug, Default)]
pub struct ValidatedLock {
    pub(super) files: Vec<ValidatedLockFile<'static>>,
}

impl From<ValidatedLockFile<'static>> for ValidatedLock {
    fn from(file: ValidatedLockFile<'static>) -> Self {
        Self { files: vec![file] }
    }
}

impl ValidatedLock {
    /// Number of tracked paths, computed from the certified row counts.
    #[must_use]
    pub fn len(&self) -> usize {
        self.files.iter().map(ValidatedLockFile::len).sum()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.files.iter().all(ValidatedLockFile::is_empty)
    }

    /// Borrow every entry in storage order, with no global ordering guarantee.
    pub fn entries(&self) -> impl DoubleEndedIterator<Item = EntryRef<'_>> {
        self.files.iter().flat_map(ValidatedLockFile::entries)
    }

    /// Borrow selected entries in path order, keeping at most one pending
    /// match per file. With no selection this visits the complete lock.
    pub fn ordered_entries<'a>(
        &'a self,
        selection: Option<&'a Selection>,
    ) -> impl Iterator<Item = EntryRef<'a>> {
        merged_entries(&self.files, selection)
    }

    /// Reparenting needs each selected name relative to its scope. Keep
    /// the original path as the merge key and filter before the merge.
    pub(crate) fn relative_entries<'a>(
        &'a self,
        selection: &'a Selection,
    ) -> impl Iterator<Item = (GatSubpathRef<'a>, Oid)> {
        let rows = self.files.iter().map(|file| {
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
            copies.extend(
                self.files
                    .iter()
                    .flat_map(|file| file.selected_entries(Some(scope))),
            );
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
            .flat_map(ValidatedLockFile::into_oids)
    }

    pub(crate) fn find(&self, path: &str) -> Option<EntryRef<'_>> {
        self.files.iter().find_map(|file| file.find(path))
    }

    /// Materialize mutable entries in storage order, releasing each source
    /// as it is consumed. Use [`Self::ordered_entries`] for global path order.
    #[must_use]
    pub fn into_lock(self) -> Lock {
        let mut entries = Vec::with_capacity(self.len());
        for file in self.files {
            entries.extend(file.entries().map(Entry::from));
        }
        Lock { entries }
    }
}

/// Merge certified files in decoded path order. Live locks can filter while
/// iterating. Git snapshots have already discarded the unselected rows.
pub(crate) fn merged_entries<'a>(
    files: &'a [ValidatedLockFile<'_>],
    selection: Option<&'a Selection>,
) -> impl Iterator<Item = EntryRef<'a>> {
    let rows = files.iter().map(move |file| {
        file.selected_entries(selection)
            .map(|entry| (entry.path, entry.oid))
    });
    merged_rows(rows).map(|(path, oid, _)| EntryRef { path, oid })
}
