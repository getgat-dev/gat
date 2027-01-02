//! Compare ordered lock rows, independently of how either side is stored.

use super::{EntryRef, LockEntry};
use crate::lexical_path::{GatPath, GatPathRef};
use crate::oid::Oid;

/// What happened to one path between the `from` and `to` states.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RowChange {
    /// Only in `to`.
    Added { oid: Oid },
    /// Only in `from`.
    Removed,
    /// In both, with different OIDs (content identity is OID-only).
    Modified { oid: Oid },
    /// In both with the same OID; only retained when the caller asks for
    /// unchanged rows (`gat status`).
    Unchanged { oid: Oid },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChangedRow {
    pub path: GatPath,
    pub change: RowChange,
}

/// Whether a comparison retains unchanged paths (`gat status` prints every
/// tracked path) or only changed ones (`gat diff`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Unchanged {
    Keep,
    Drop,
}

/// Accumulates independent, disjoint ordered ranges (for example one per
/// shard) and publishes the changes in global path order.
pub struct LockDiff {
    unchanged: Unchanged,
    rows: Vec<ChangedRow>,
    needs_sort: bool,
}

impl LockDiff {
    #[must_use]
    pub const fn new(unchanged: Unchanged) -> Self {
        Self {
            unchanged,
            rows: Vec::new(),
            needs_sort: false,
        }
    }

    /// Combine disjoint groups built with the same unchanged-row policy.
    pub fn append(&mut self, other: Self) {
        debug_assert_eq!(self.unchanged, other.unchanged);
        if self.rows.is_empty() {
            *self = other;
        } else if !other.rows.is_empty() {
            self.needs_sort = true;
            self.rows.extend(other.rows);
        }
    }

    /// Merge one pair of ordered inputs.
    pub fn merge<'a, 'b>(
        &mut self,
        left: impl IntoIterator<Item = EntryRef<'a>>,
        right: impl IntoIterator<Item = impl Into<LockEntry<'b>>>,
    ) {
        let Ok(()) = self.try_merge(
            left,
            |visit| {
                for entry in right {
                    visit(entry.into());
                }
                Ok::<_, std::convert::Infallible>(())
            },
            |_| false,
        );
    }

    /// Merge a cursor whose rows may borrow a statement until its next
    /// step. The caller can omit identical files from the left by identifying
    /// their paths on the right. Discard the comparison on any cursor error.
    pub fn try_merge<'a, E>(
        &mut self,
        left: impl IntoIterator<Item = EntryRef<'a>>,
        right: impl FnOnce(&mut dyn FnMut(LockEntry<'_>)) -> Result<(), E>,
        identical: impl Fn(GatPathRef<'_>) -> bool,
    ) -> Result<(), E> {
        self.needs_sort |= !self.rows.is_empty();
        let mut left = left.into_iter().peekable();
        let removed = |from: EntryRef<'_>| ChangedRow {
            path: from.path.to_owned(),
            change: RowChange::Removed,
        };
        right(&mut |to| {
            let EntryRef { path, oid } = to.as_borrowed();
            while let Some(from) = left.next_if(|row| row.path < path) {
                self.rows.push(removed(from));
            }
            let change = match left.next_if(|row| row.path == path) {
                None if !identical(path) => RowChange::Added { oid },
                Some(row) if row.oid != oid => RowChange::Modified { oid },
                _ if self.unchanged == Unchanged::Keep => RowChange::Unchanged { oid },
                _ => return,
            };
            self.rows.push(ChangedRow {
                path: to.into_owned().path,
                change,
            });
        })?;
        self.rows.extend(left.map(removed));
        Ok(())
    }

    #[must_use]
    pub fn into_rows(mut self) -> Vec<ChangedRow> {
        if self.needs_sort {
            self.rows.sort_unstable_by(|a, b| a.path.cmp(&b.path));
        }
        self.rows
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lock::Entry;

    fn gp(path: &str) -> GatPath {
        GatPath::parse_canonical(path).unwrap()
    }

    fn oid(token: &str) -> Oid {
        Oid::from_bytes(*blake3::hash(token.as_bytes()).as_bytes())
    }

    fn entry(path: &str, token: &str) -> Entry {
        Entry {
            path: gp(path),
            oid: oid(token),
        }
    }

    const fn is_change(row: &ChangedRow) -> bool {
        !matches!(row.change, RowChange::Unchanged { .. })
    }

    fn merge(left: Vec<Entry>, right: Vec<Entry>, unchanged: Unchanged) -> Vec<ChangedRow> {
        let mut diff = LockDiff::new(unchanged);
        diff.merge(left.iter().map(Entry::as_borrowed), right);
        diff.into_rows()
    }

    #[test]
    fn merge_classifies_added_removed_modified_and_unchanged() {
        let left = vec![
            entry("gone.bin", "a"),
            entry("same.bin", "b"),
            entry("changed.bin", "c"),
        ];
        let mut left_sorted = left;
        left_sorted.sort_by(|a, b| a.path.cmp(&b.path));
        let right = vec![
            entry("changed.bin", "c2"),
            entry("new.bin", "d"),
            entry("same.bin", "b"),
        ];

        let changed = merge(left_sorted.clone(), right.clone(), Unchanged::Drop);
        assert_eq!(
            changed,
            vec![
                ChangedRow {
                    path: gp("changed.bin"),
                    change: RowChange::Modified { oid: oid("c2") }
                },
                ChangedRow {
                    path: gp("gone.bin"),
                    change: RowChange::Removed
                },
                ChangedRow {
                    path: gp("new.bin"),
                    change: RowChange::Added { oid: oid("d") }
                },
            ]
        );

        let all = merge(left_sorted, right, Unchanged::Keep);
        assert_eq!(all.len(), 4);
        assert!(all.iter().any(|row| row
            == &ChangedRow {
                path: gp("same.bin"),
                change: RowChange::Unchanged { oid: oid("b") }
            }));
        assert_eq!(all.iter().filter(|row| is_change(row)).count(), 3);
    }

    /// Changed-only and all-row traversals classify the same four cases and
    /// emit paths in lexical order.
    #[test]
    fn changed_and_all_traversals_classify_consistently() {
        let mut from = vec![
            entry("keep.bin", "a"),
            entry("removed.bin", "b"),
            entry("modified.bin", "c"),
        ];
        from.sort_by(|a, b| a.path.cmp(&b.path));
        let mut to = vec![
            entry("keep.bin", "a"),
            entry("modified.bin", "c-new"),
            entry("added.bin", "d"),
        ];
        to.sort_by(|a, b| a.path.cmp(&b.path));

        let changed = merge(from.clone(), to.clone(), Unchanged::Drop);
        assert_eq!(
            changed.iter().map(|r| r.path.as_str()).collect::<Vec<_>>(),
            vec!["added.bin", "modified.bin", "removed.bin"]
        );
        assert!(changed.iter().all(is_change));

        let all = merge(from, to, Unchanged::Keep);
        assert_eq!(
            all.iter().map(|r| r.path.as_str()).collect::<Vec<_>>(),
            vec!["added.bin", "keep.bin", "modified.bin", "removed.bin"]
        );
        let by_path: std::collections::HashMap<&str, &RowChange> =
            all.iter().map(|r| (r.path.as_str(), &r.change)).collect();
        assert!(matches!(by_path["added.bin"], RowChange::Added { .. }));
        assert!(matches!(by_path["keep.bin"], RowChange::Unchanged { .. }));
        assert!(matches!(
            by_path["modified.bin"],
            RowChange::Modified { .. }
        ));
        assert!(matches!(by_path["removed.bin"], RowChange::Removed));
    }

    #[test]
    fn merged_output_is_lexically_ordered() {
        let from = vec![entry("z.bin", "a")];
        let mut to = vec![
            entry("b.bin", "b"),
            entry("a.bin", "c"),
            entry("m.bin", "d"),
        ];
        to.sort_by(|a, b| a.path.cmp(&b.path));
        let changed = merge(from, to, Unchanged::Drop);
        let paths: Vec<&str> = changed.iter().map(|r| r.path.as_str()).collect();
        let mut sorted = paths.clone();
        sorted.sort_unstable();
        assert_eq!(paths, sorted);
        assert_eq!(paths, vec!["a.bin", "b.bin", "m.bin", "z.bin"]);
    }

    #[test]
    fn modified_rows_reuse_the_buffered_path() {
        let from = entry("data/é\t.bin", "original");
        let to = entry(from.path.as_str(), "changed");
        let allocation = to.path.as_str().as_ptr();
        let mut diff = LockDiff::new(Unchanged::Drop);
        diff.merge([from.as_borrowed()], [to]);
        let out = diff.into_rows();
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].path.as_str().as_ptr(), allocation);
        assert_eq!(
            out[0].change,
            RowChange::Modified {
                oid: oid("changed")
            }
        );
    }

    #[test]
    fn ordered_merge_preserves_failure_and_does_not_read_ahead() {
        let mut calls = 0;
        let mut diff = LockDiff::new(Unchanged::Keep);
        let entries = [entry("y", "y"), entry("z", "z")];
        let left = entries
            .iter()
            .map(Entry::as_borrowed)
            .inspect(|_| calls += 1);
        let error = diff
            .try_merge(
                left,
                |visit| {
                    visit(entry("a", "a").into());
                    Err("cursor failure")
                },
                |_| false,
            )
            .unwrap_err();
        assert_eq!(error, "cursor failure");
        let output = diff.into_rows();
        assert_eq!(calls, 1);
        assert_eq!(output.len(), 1);
        assert_eq!(output[0].path.as_str(), "a");
        assert_eq!(output[0].change, RowChange::Added { oid: oid("a") });
    }

    #[test]
    fn merge_handles_empty_sides() {
        assert!(merge(Vec::new(), Vec::new(), Unchanged::Keep).is_empty());
        assert_eq!(
            merge(vec![entry("a", "1")], Vec::new(), Unchanged::Drop),
            vec![ChangedRow {
                path: gp("a"),
                change: RowChange::Removed
            }]
        );
        assert_eq!(
            merge(Vec::new(), vec![entry("a", "1")], Unchanged::Drop),
            vec![ChangedRow {
                path: gp("a"),
                change: RowChange::Added { oid: oid("1") }
            }]
        );
    }

    #[test]
    fn disjoint_ranges_are_returned_in_global_path_order() {
        let mut first = LockDiff::new(Unchanged::Drop);
        first.merge([], [entry("middle", "one")]);
        let mut second = LockDiff::new(Unchanged::Drop);
        second.merge([], [entry("z", "two")]);
        second.merge([], [entry("a", "three")]);
        let mut all = LockDiff::new(Unchanged::Drop);
        all.append(first);
        all.append(second);
        all.append(LockDiff::new(Unchanged::Drop));
        assert!(
            all.into_rows()
                .iter()
                .map(|row| row.path.as_str())
                .eq(["a", "middle", "z"])
        );
    }
}
