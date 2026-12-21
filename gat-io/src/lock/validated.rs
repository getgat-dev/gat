//! Read access to a complete repository lock after cross-file validation.

use super::{Lock, entry_from_validated_parts, merged_rows};
use gat_core::lexical_path::GatPathRef;
use gat_core::lock::validated::ValidatedLockFile;
use gat_core::oid::Oid;
use gat_core::selection::Selection;

/// A fully validated logical lock. The input text stays alive while callers
/// borrow paths. No iteration or lookup reads the filesystem again.
#[derive(Debug, Default)]
pub struct ValidatedLock {
    pub(super) files: Vec<ValidatedLockFile<'static>>,
}

impl ValidatedLock {
    /// Number of tracked paths, computed from the certified row counts.
    #[must_use]
    pub fn len(&self) -> usize {
        self.files.iter().map(|file| file.rows().len()).sum()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.files.iter().all(|file| file.rows().len() == 0)
    }

    /// Borrow every row in storage order, with no global ordering guarantee.
    pub fn rows(&self) -> impl DoubleEndedIterator<Item = (GatPathRef<'_>, Oid)> + '_ {
        self.files.iter().flat_map(ValidatedLockFile::rows)
    }

    /// Borrow selected rows in path order, keeping at most one pending
    /// match per file. With no selection this visits the complete lock.
    pub fn ordered_rows<'a>(
        &'a self,
        selection: Option<&'a Selection>,
    ) -> impl Iterator<Item = (GatPathRef<'a>, Oid)> {
        let rows = self.files.iter().map(move |file| {
            file.rows().filter(move |(path, _)| {
                selection.is_none_or(|scope| scope.matches_str(path.as_str()))
            })
        });
        merged_rows(rows).map(|(path, oid, _)| (path, oid))
    }

    pub(super) fn oids(&self) -> impl Iterator<Item = Oid> + '_ {
        self.files.iter().flat_map(ValidatedLockFile::oids)
    }

    pub(crate) fn find(&self, path: &str) -> Option<(GatPathRef<'_>, Oid)> {
        self.files.iter().find_map(|file| file.find(path))
    }

    /// Materialize mutable entries, releasing each source as it is consumed.
    #[must_use]
    pub fn into_lock(self) -> Lock {
        let mut entries = Vec::with_capacity(self.len());
        for file in self.files {
            entries.extend(
                file.rows()
                    .map(|(path, oid)| entry_from_validated_parts(path, oid)),
            );
        }
        Lock { entries }
    }
}
