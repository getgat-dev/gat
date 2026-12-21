use gat_core::lock::{Entry, EntryRef};
use gat_io::DesiredRow;

/// A tracked entry from a validated file or the desired index.
/// Consumers inspect either source by reference and take ownership
/// only when a path must outlive its source.
pub enum LockEntry<'a> {
    Borrowed(EntryRef<'a>),
    Owned(Entry),
}

impl LockEntry<'_> {
    #[must_use]
    pub fn as_borrowed(&self) -> EntryRef<'_> {
        match self {
            Self::Borrowed(entry) => *entry,
            Self::Owned(entry) => entry.as_borrowed(),
        }
    }

    pub(crate) fn into_owned(self) -> Entry {
        match self {
            Self::Borrowed(entry) => entry.into(),
            Self::Owned(entry) => entry,
        }
    }
}

impl From<Entry> for LockEntry<'_> {
    fn from(entry: Entry) -> Self {
        Self::Owned(entry)
    }
}

impl From<DesiredRow> for LockEntry<'_> {
    fn from(row: DesiredRow) -> Self {
        row.into_entry().into()
    }
}

impl<'a> From<EntryRef<'a>> for LockEntry<'a> {
    fn from(entry: EntryRef<'a>) -> Self {
        Self::Borrowed(entry)
    }
}
