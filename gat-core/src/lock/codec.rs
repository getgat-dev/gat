//! The [`Entry`] and [`Lock`] types, in-memory mutations, and path validation
//! shared by the lock-v1 reader and resident locks.
//!
//! Nothing here touches a filesystem, `SQLite`, or any other I/O boundary.
//! Flat/sharded persistence, crash-safe reshape, and stat-proven identity
//! observation are owned by `gat-io`.

use crate::lock::error::{LockDomainError, MalformedRowReason, Result};
use std::cmp::Ordering;

pub const VERSION: &str = "version https://getgat.dev/spec/lock-v1";

/// Canonical control-only escaping for an unquoted lock path.
pub(crate) struct EscapedPath<'a>(pub(crate) &'a crate::lexical_path::GatPath);

impl std::fmt::Display for EscapedPath<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let path = self.0.as_str();
        let mut start = 0;
        for (i, byte) in path.bytes().enumerate() {
            if byte < 32 {
                f.write_str(&path[start..i])?;
                write!(f, "\\x{byte:02x}")?;
                start = i + 1;
            }
        }
        f.write_str(&path[start..])
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub path: crate::lexical_path::GatPath, // root-relative, '/'-separated
    pub oid: crate::oid::Oid,
}

/// A lock entry borrowing its canonical path, with the decoded object ID inline.
/// Convert to [`Entry`] only when the path must outlive the input.
///
/// ```compile_fail
/// use gat_core::lock::EntryRef;
/// use gat_core::oid::Oid;
/// EntryRef { path: "../outside", oid: Oid::from_bytes([0; 32]) };
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EntryRef<'a> {
    pub path: crate::lexical_path::GatPathRef<'a>,
    pub oid: crate::oid::Oid,
}

/// Retain borrowed rows in insertion order without allocating a string
/// per path. This buffer makes no ordering or whole-lock guarantees.
#[derive(Debug, Default)]
pub struct EntryBuffer {
    paths: String,
    rows: Vec<(usize, crate::oid::Oid)>,
}

impl<'a> FromIterator<EntryRef<'a>> for EntryBuffer {
    fn from_iter<I: IntoIterator<Item = EntryRef<'a>>>(entries: I) -> Self {
        let mut rows = Self::new();
        for entry in entries {
            rows.push(entry);
        }
        rows
    }
}

impl EntryBuffer {
    #[must_use]
    pub const fn new() -> Self {
        Self {
            paths: String::new(),
            rows: Vec::new(),
        }
    }

    #[must_use]
    pub const fn len(&self) -> usize {
        self.rows.len()
    }

    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }

    pub fn push(&mut self, entry: EntryRef<'_>) {
        self.paths.push_str(entry.path.as_str());
        self.rows.push((self.paths.len(), entry.oid));
    }

    pub fn entries(&self) -> impl ExactSizeIterator<Item = EntryRef<'_>> {
        self.rows
            .iter()
            .enumerate()
            .map(move |(index, &(end, oid))| {
                let start = if index == 0 {
                    0
                } else {
                    self.rows[index - 1].0
                };
                // Only complete canonical paths can enter through push.
                let name = &self.paths[start..end];
                EntryRef {
                    path: crate::lexical_path::GatPathRef::from_validated(name),
                    oid,
                }
            })
    }
}

impl Entry {
    #[must_use]
    pub fn as_borrowed(&self) -> EntryRef<'_> {
        EntryRef {
            path: self.path.as_borrowed(),
            oid: self.oid,
        }
    }
}

impl From<EntryRef<'_>> for Entry {
    #[inline]
    fn from(entry: EntryRef<'_>) -> Self {
        #[cfg(any(test, feature = "test-support"))]
        super::test_probes::record_owned_entry();
        Self {
            path: entry.path.to_owned(),
            oid: entry.oid,
        }
    }
}

/// A tracked entry from a validated file or the desired index.
/// Consumers inspect either source by reference and take ownership
/// only when a path must outlive its source.
#[derive(Debug)]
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

    #[must_use]
    pub fn into_owned(self) -> Entry {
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

impl<'a> From<EntryRef<'a>> for LockEntry<'a> {
    fn from(entry: EntryRef<'a>) -> Self {
        Self::Borrowed(entry)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Lock {
    pub entries: Vec<Entry>,
}

/// Validate canonical components without allocating on successful input.
pub(super) fn validate_path(path: &str, line: usize) -> Result<()> {
    if crate::lexical_path::validate_canonical_str(path).is_ok() {
        return Ok(());
    }
    crate::lexical_path::GatPath::normalize(path).map_err(|source| {
        LockDomainError::InvalidRowPath {
            line,
            path: path.to_owned(),
            source,
        }
    })?;
    Err(LockDomainError::NonCanonicalPath {
        line,
        path: path.to_owned(),
    }
    .into())
}

/// Whether `ancestor` is a directory prefix of `path`, i.e. `path` is
/// exactly `ancestor` followed by `/` and at least one more character --
/// the same relationship the ordered conflict validators check.
#[must_use]
pub fn is_directory_prefix(ancestor: &str, path: &str) -> bool {
    path.len() > ancestor.len()
        && path.as_bytes()[ancestor.len()] == b'/'
        && path.starts_with(ancestor)
}

// Compare through the end of the shorter name. A tie proves one name is
// a prefix of the other. The byte span may split a UTF-8 character in the
// longer name, so it cannot be sliced as a string.
fn compare_prefix(left: &str, right: &str) -> Ordering {
    let len = left.len().min(right.len());
    left.as_bytes()[..len].cmp(&right.as_bytes()[..len])
}

/// Whether `path >= format!("{ancestor}0")` -- i.e. `path` has reached or
/// passed `ancestor`'s exclusive directory-descendant upper bound (see
/// [`validate_sorted_paths`]) -- computed by comparing
/// bytes directly instead of allocating that bound as an owned `String`
/// just to compare against it once. The state store uses this to retire
/// candidates during ordered directory-conflict checks.
#[must_use]
pub fn exceeds_directory_upper_bound(path: &str, ancestor: &str) -> bool {
    match compare_prefix(path, ancestor) {
        Ordering::Less => false,
        Ordering::Greater => true,
        Ordering::Equal => path
            .as_bytes()
            .get(ancestor.len())
            .is_some_and(|&next| next >= b'0'),
    }
}

/// Fails on a duplicate or a `/`-delimited directory-prefix conflict among
/// `paths` (e.g. `"foo"` and `"foo/bar"` both present -- a real tree can't
/// have a tracked file *and* tracked descendants under it at once). `paths`
/// must already be in `str` order (as `GatPath` order is).
///
/// In the sequence `a`, `a-`, `a/b`, the validator remembers `a` across
/// the intervening `a-`. Each candidate is pushed and popped at most once.
///
/// # Errors
///
/// [`LockDomainError::DuplicatePath`] or
/// [`LockDomainError::DirectoryPrefixConflict`] for the first violation found.
///
/// # Panics
///
/// If `paths` is not in `str` order, which would let conflicts go undetected.
pub fn validate_sorted_paths<'a>(paths: impl Iterator<Item = &'a str>) -> Result<()> {
    let mut previous = None;
    let mut order = PathOrder::default();
    for path in paths {
        if let Some(previous) = previous {
            order.check_next(previous, path, None)?;
        }
        previous = Some(path);
    }
    Ok(())
}

/// Check the global order of decoded lock entries arriving in fallible
/// batches. Retain just the previous name and its possible parent lengths.
///
/// # Errors
///
/// Propagates batch failures and rejects duplicates, out-of-order names,
/// and file/directory conflicts, including across batch boundaries.
pub fn validate_entry_windows<E>(
    windows: impl Iterator<Item = std::result::Result<Vec<Entry>, E>>,
) -> std::result::Result<(), E>
where
    E: From<super::LockError>,
{
    let mut order = PathOrder::default();
    let mut previous = None::<crate::lexical_path::GatPath>;
    let mut row = 0;
    for window in windows {
        for entry in window? {
            row += 1;
            if let Some(previous) = &previous {
                order.check_next(previous.as_str(), entry.path.as_str(), Some(row))?;
            }
            previous = Some(entry.path);
        }
    }
    Ok(())
}

#[derive(Default)]
pub(super) struct PathOrder {
    // Every candidate is a prefix of the previous path. Its byte length
    // suffices even when the reader's escape arena moves between rows.
    prefixes: Vec<usize>,
}

impl PathOrder {
    /// Check consecutive paths. File input has a line number and can be
    /// unordered. Resident callers guarantee sorted input.
    #[allow(
        clippy::inline_always,
        reason = "keep the common case of unrelated names in the row loop"
    )]
    #[inline(always)]
    pub(super) fn check_next(
        &mut self,
        previous: &str,
        path: &str,
        line: Option<usize>,
    ) -> Result<()> {
        let prefix_order = compare_prefix(previous, path);
        match prefix_order.then_with(|| previous.len().cmp(&path.len())) {
            Ordering::Equal => {
                return Err(LockDomainError::DuplicatePath {
                    path: path.to_owned(),
                    line,
                }
                .into());
            }
            Ordering::Greater => {
                let line = line.expect("paths must be in `str` order");
                return Err(LockDomainError::MalformedRow {
                    line,
                    reason: MalformedRowReason::UnorderedPath {
                        path: path.to_owned(),
                    },
                }
                .into());
            }
            Ordering::Less => {}
        }
        // Only the longest matching prefix needs checking. Any shorter
        // candidate already matched the same next byte in the previous row.
        let bytes = path.as_bytes();
        let extends_previous = prefix_order.is_eq();
        let len = if extends_previous {
            previous.len()
        } else {
            while self
                .prefixes
                .last()
                .is_some_and(|&len| !bytes.starts_with(&previous.as_bytes()[..len]))
            {
                self.prefixes.pop();
            }
            let Some(&len) = self.prefixes.last() else {
                return Ok(());
            };
            len
        };

        // Strict ordering guarantees a byte after the prefix. A byte below
        // '/' leaves room for descendants. A byte above '/' rules them out.
        match bytes[len].cmp(&b'/') {
            Ordering::Equal => {
                return Err(LockDomainError::DirectoryPrefixConflict {
                    ancestor: previous[..len].to_owned(),
                    descendant: path.to_owned(),
                }
                .into());
            }
            Ordering::Less if extends_previous => self.prefixes.push(len),
            Ordering::Greater if !extends_previous => {
                self.prefixes.pop();
            }
            _ => {}
        }
        Ok(())
    }
}

/// A reusable path-ordered view. Only unordered input needs a reference
/// vector. Ordering alone does not certify uniqueness or prefix consistency.
pub struct OrderedEntries<'a> {
    direct: &'a [Entry],
    sorted: Vec<&'a Entry>,
}

impl<'a> OrderedEntries<'a> {
    #[must_use]
    pub fn new(entries: &'a [Entry]) -> Self {
        if entries.is_sorted_by(|left, right| left.path <= right.path) {
            Self {
                direct: entries,
                sorted: Vec::new(),
            }
        } else {
            let mut sorted: Vec<_> = entries.iter().collect();
            sorted.sort_unstable_by(|left, right| left.path.cmp(&right.path));
            Self {
                direct: &[],
                sorted,
            }
        }
    }

    /// Repeated scans, including cloned iterators, share the same ordering.
    pub fn rows(&self) -> impl Iterator<Item = &'a Entry> + Clone + '_ {
        self.direct.iter().chain(self.sorted.iter().copied())
    }
}

impl Lock {
    /// Borrow entries in path order without changing their stored order.
    #[must_use]
    pub fn ordered_entries(&self) -> OrderedEntries<'_> {
        OrderedEntries::new(&self.entries)
    }

    /// Validate once and retain the same ordering for publication.
    pub fn validated_entries(&self) -> Result<OrderedEntries<'_>> {
        let ordered = self.ordered_entries();
        validate_sorted_paths(ordered.rows().map(|entry| entry.path.as_str()))?;
        Ok(ordered)
    }

    /// Validate uniqueness and file/directory consistency of resident entries.
    pub fn validate(&self) -> Result<()> {
        self.validated_entries().map(drop)
    }

    /// Parse and validate a complete lock-v1 file before materializing entries.
    ///
    /// Rows contain 64 lowercase hex digest bytes, TAB, and an unquoted path
    /// with control-only `\xhh` escaping. LF and CRLF may be mixed; every line
    /// requires a terminator. Decoded paths must be canonical and strictly
    /// increasing, with no duplicates or file/directory-prefix conflicts.
    pub fn parse(text: &str) -> Result<Self> {
        let view = super::reader::ValidatedLockFile::parse(text)?;
        Ok(Self {
            entries: view.entries().map(Entry::from).collect(),
        })
    }

    /// Insert or update the row for `path`, given as already-typed
    /// [`crate::lexical_path::GatPath`]/[`crate::oid::Oid`]
    /// values. This is the panic-free typed mutation primitive production
    /// code should use; it never needs to parse or validate its inputs
    /// because a `GatPath`/`Oid` value is already known-canonical/valid.
    ///
    /// Paths are expected to be unique, as [`Lock::validate`] requires. If
    /// the lock nevertheless holds duplicates, the first row for `path` is
    /// updated, just as [`Lock::upsert_many`] does.
    pub fn upsert(&mut self, path: crate::lexical_path::GatPath, oid: crate::oid::Oid) {
        match self.entries.iter_mut().find(|e| e.path == path) {
            Some(e) => {
                e.oid = oid;
            }
            None => self.entries.push(Entry { path, oid }),
        }
    }

    /// Insert or update rows in input order, each exactly as
    /// [`Lock::upsert`] would (including which row a duplicate path
    /// updates). Temporary storage is proportional to the batch size,
    /// independent of the number of paths already tracked.
    pub fn upsert_many(&mut self, new_entries: impl IntoIterator<Item = Entry>) {
        use std::collections::{HashMap, hash_map::Entry as Slot};

        let mut batch: Vec<_> = new_entries.into_iter().collect();
        if batch.len() <= 1 {
            if let Some(entry) = batch.pop() {
                self.upsert(entry.path, entry.oid);
            }
            return;
        }

        // Borrow keys from the batch. The first occurrence determines insertion
        // order, but the last occurrence supplies the value.
        let mut append = vec![true; batch.len()];
        let mut pending = HashMap::with_capacity(batch.len());
        for (entry, keep) in batch.iter_mut().zip(&mut append) {
            match pending.entry(&entry.path) {
                Slot::Vacant(slot) => {
                    slot.insert((&mut entry.oid, keep));
                }
                Slot::Occupied(mut slot) => {
                    *slot.get_mut().0 = entry.oid;
                    *keep = false;
                }
            }
        }
        for existing in &mut self.entries {
            if let Some((oid, keep)) = pending.remove(&existing.path) {
                existing.oid = *oid;
                *keep = false;
                if pending.is_empty() {
                    return;
                }
            }
        }
        let additions = pending.len();
        drop(pending);
        self.entries.reserve(additions);
        self.entries.extend(
            batch
                .into_iter()
                .zip(append)
                .filter_map(|(entry, keep)| keep.then_some(entry)),
        );
    }

    /// Remove the row for `path` and any row nested under it (`path/...`),
    /// covering both single-file and whole-directory untrack in one call.
    /// Returns the paths of the rows
    /// that were removed, so callers can report the real number of tracked
    /// files affected (a directory may hold any number of tracked files)
    /// and know exactly which files to delete on disk.
    pub fn remove_prefix(
        &mut self,
        path: &crate::lexical_path::GatPath,
    ) -> Vec<crate::lexical_path::GatPath> {
        self.entries
            .extract_if(.., |entry| entry.path.is_or_under(path))
            .map(|entry| entry.path)
            .collect()
    }
}

impl std::fmt::Display for Lock {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        writeln!(f, "{VERSION}")?;
        self.ordered_entries()
            .rows()
            .try_for_each(|entry| writeln!(f, "{}\t{}", entry.oid, EscapedPath(&entry.path)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn buffered_entries_preserve_names_and_order_across_reads() {
        let entries = [entry("z", 1), entry("tab\t/é", 2), entry("a", 3)];
        let rows: EntryBuffer = entries.iter().map(Entry::as_borrowed).collect();
        assert!(!rows.is_empty());
        assert_eq!(rows.len(), entries.len());
        assert_eq!(rows.entries().nth(1), Some(entries[1].as_borrowed()));
        assert!(rows.entries().eq(entries.iter().map(Entry::as_borrowed)));
    }

    #[test]
    fn path_order_retains_only_reachable_directory_prefixes() {
        let mut order = PathOrder::default();
        order.check_next("a", "a-", None).unwrap();
        order.check_next("a-", "a--", None).unwrap();
        assert_eq!(order.prefixes, [1, 2]);

        // "a-/" is behind the cursor, but "a/" is still ahead.
        order.check_next("a--", "a-0", None).unwrap();
        assert_eq!(order.prefixes, [1]);
        order.check_next("a-0", "a-01", None).unwrap();
        assert_eq!(order.prefixes, [1]);

        order.check_next("a-01", "a0", None).unwrap();
        order.check_next("a0", "a0é", None).unwrap();
        assert!(order.prefixes.is_empty());
    }

    fn entry(path: &str, byte: u8) -> Entry {
        Entry {
            path: crate::lexical_path::GatPath::parse_canonical(path).unwrap(),
            oid: crate::oid::Oid::from_bytes([byte; 32]),
        }
    }

    #[test]
    fn single_and_batched_upserts_update_the_same_duplicate_row() {
        let duplicated = Lock {
            entries: vec![entry("a.bin", 1), entry("b.bin", 2), entry("a.bin", 3)],
        };
        let mut single = duplicated.clone();
        single.upsert_many([entry("a.bin", 9)]);
        let mut batched = duplicated;
        batched.upsert_many([entry("a.bin", 9), entry("c.bin", 4)]);

        assert_eq!(single.entries[0], entry("a.bin", 9));
        assert_eq!(single.entries[2], entry("a.bin", 3));
        assert_eq!(batched.entries[..3], single.entries[..]);
        assert_eq!(batched.entries[3], entry("c.bin", 4));
    }
}
