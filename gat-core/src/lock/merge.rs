//! Pure, three-way semantic merge of `gat.lock` content, keyed by canonical
//! tracked path, of a flat lock or one self-contained shard.
//!
//! For every path in the union of `ancestor`/`ours`/`theirs`, a value is
//! the optional `oid` (`None` meaning "not tracked at this path in this
//! version"):
//!
//! ```text
//! ours == theirs   => keep that value
//! ours == ancestor => take theirs
//! theirs == ancestor => take ours
//! otherwise        => conflict
//! ```
//!
//! This is exactly Git's own three-way merge rule, just applied per key of
//! a path -> value map instead of per line of text -- which is what lets
//! two independent insertions into the same sorted textual gap merge
//! cleanly instead of colliding as a false conflict.
//!
//! Same-path conflicts are reported before checking the resolved map for
//! file/directory-prefix conflicts. Success certifies single-file invariants;
//! shard placement and cross-shard validation remain the caller's responsibility.

use super::codec::validate_sorted_paths;
use super::reader::ValidatedLockFile;
use super::{Entry, Lock, LockDomainError};
use crate::lexical_path::{GatPath, GatPathRef};
use crate::oid::Oid;
use std::cmp::Ordering;
use std::iter::Peekable;

/// A same-path change that can't be resolved automatically: both sides
/// changed `path` relative to the ancestor, to different values (including
/// one side deleting it while the other modified it).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Conflict {
    pub path: GatPath,
    pub ancestor: Option<Oid>,
    pub ours: Option<Oid>,
    pub theirs: Option<Oid>,
}

/// A merge cannot produce a valid single-file lock.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum MergeConflict {
    /// All incompatible same-path changes, in decoded-path order.
    #[error("paths changed incompatibly ({})", .0.len())]
    Paths(Vec<Conflict>),
    /// The resolved map tracks both a file and one of its descendants.
    #[error("merged paths conflict: {ancestor:?} and {descendant:?}")]
    DirectoryPrefix {
        ancestor: String,
        descendant: String,
    },
}

/// Resolve per-path changes between validated single-file stages, then certify
/// the combined map. A missing stage represents the empty map.
///
/// Success returns unique, strictly path-ordered entries with no tracked
/// file/directory-prefix overlap. Same-path conflicts take precedence over
/// prefix conflicts; of those, the one with the first descendant in path order
/// is returned. This does not validate shard placement or conflicts with other
/// files.
pub fn merge_validated_files(
    ancestor: Option<ValidatedLockFile<'_>>,
    ours: Option<ValidatedLockFile<'_>>,
    theirs: Option<ValidatedLockFile<'_>>,
) -> Result<Lock, MergeConflict> {
    let rows =
        [&ancestor, &ours, &theirs].map(|stage| stage.iter().flat_map(ValidatedLockFile::rows));
    let [mut base, mut left, mut right] = rows.map(Iterator::peekable);
    let mut entries = Vec::new();
    let mut conflicts = Vec::new();

    // Paths present only in the ancestor were deleted by both sides.
    // Walk the union of the two tips, retaining one path per result.
    while let Some((path, ov, tv)) = next_path(&mut left, &mut right) {
        let av = ancestor_oid(&mut base, path);
        let resolved = if ov == tv {
            ov
        } else if ov == av {
            tv
        } else if tv == av {
            ov
        } else {
            // The merged lock can no longer be published. Release paths
            // already retained while still collecting every conflict.
            entries.clear();
            conflicts.push(Conflict {
                path: path.into(),
                ancestor: av,
                ours: ov,
                theirs: tv,
            });
            continue;
        };

        // Once a conflict is known only further conflicts can be returned.
        if conflicts.is_empty()
            && let Some(oid) = resolved
        {
            entries.push(Entry {
                path: path.into(),
                oid,
            });
        }
    }

    if !conflicts.is_empty() {
        return Err(MergeConflict::Paths(conflicts));
    }
    match validate_sorted_paths(entries.iter().map(|entry| entry.path.as_str())) {
        Ok(()) => Ok(Lock { entries }),
        Err(LockDomainError::DirectoryPrefixConflict {
            ancestor,
            descendant,
        }) => Err(MergeConflict::DirectoryPrefix {
            ancestor,
            descendant,
        }),
        Err(error) => unreachable!("the union of ordered stages is ordered: {error}"),
    }
}

fn ancestor_oid<'a>(
    base: &mut Peekable<impl Iterator<Item = (GatPathRef<'a>, Oid)>>,
    path: GatPathRef<'_>,
) -> Option<Oid> {
    loop {
        match base.peek()?.0.as_str().cmp(path.as_str()) {
            Ordering::Less => {
                base.next();
            }
            Ordering::Equal => return base.next().map(|(_, oid)| oid),
            Ordering::Greater => return None,
        }
    }
}

type UnionRow<'a> = (GatPathRef<'a>, Option<Oid>, Option<Oid>);

fn next_path<'a, I: Iterator<Item = (GatPathRef<'a>, Oid)>>(
    left: &mut Peekable<I>,
    right: &mut Peekable<I>,
) -> Option<UnionRow<'a>> {
    let order = match (left.peek(), right.peek()) {
        (Some((l, _)), Some((r, _))) => l.cmp(r),
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (None, None) => return None,
    };
    match order {
        Ordering::Less => left.next().map(|(path, oid)| (path, Some(oid), None)),
        Ordering::Greater => right.next().map(|(path, oid)| (path, None, Some(oid))),
        Ordering::Equal => {
            let (path, ours) = left.next()?;
            let (_, theirs) = right.next()?;
            Some((path, Some(ours), Some(theirs)))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lock(entries: &[(&str, &str)]) -> Lock {
        Lock {
            entries: entries
                .iter()
                .map(|(path, oid)| Entry {
                    path: GatPath::parse_canonical(path).unwrap(),
                    oid: Oid::from_hex(oid).unwrap(),
                })
                .collect(),
        }
    }

    fn merge(ancestor: &Lock, ours: &Lock, theirs: &Lock) -> Result<Lock, MergeConflict> {
        let [ancestor, ours, theirs] = [ancestor, ours, theirs].map(ToString::to_string);
        let stage = |text| Some(ValidatedLockFile::parse(text).unwrap());
        merge_validated_files(stage(&ancestor), stage(&ours), stage(&theirs))
    }

    fn oid(hex: &str) -> Oid {
        Oid::from_hex(hex).unwrap()
    }

    const OID_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const OID_B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    const OID_C: &str = "ccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccdd";

    #[test]
    fn ancestor_only_rows_do_not_shift_later_changes() {
        let base = lock(&[("z", OID_C), ("d", OID_A), ("a", OID_B), ("b", OID_A)]);
        let ours = lock(&[("d", OID_B), ("b", OID_A)]);
        let theirs = lock(&[("c", OID_C), ("d", OID_A)]);
        assert_eq!(
            merge(&base, &ours, &theirs).unwrap(),
            lock(&[("c", OID_C), ("d", OID_B)])
        );
    }

    #[test]
    fn merged_directory_prefix_conflicts_are_rejected_in_both_directions() {
        for (file, descendant) in [("foo", "foo/bar"), ("é\t", "é\t/child")] {
            let ancestor = lock(&[]);
            let file_side = lock(&[(file, OID_A)]);
            let descendant_side = lock(&[("foo.bar", OID_B), (descendant, OID_C)]);
            for (ours, theirs) in [
                (&file_side, &descendant_side),
                (&descendant_side, &file_side),
            ] {
                assert_eq!(
                    merge(&ancestor, ours, theirs).unwrap_err(),
                    MergeConflict::DirectoryPrefix {
                        ancestor: file.to_owned(),
                        descendant: descendant.to_owned(),
                    }
                );
            }
        }
    }

    #[test]
    fn replacing_a_file_with_descendants_and_punctuation_siblings_is_valid() {
        let ancestor = lock(&[("foo", OID_A)]);
        let ours = lock(&[("foo/bar", OID_B)]);
        let theirs = lock(&[("foo", OID_A), ("foo.bar", OID_C)]);
        let merged = merge(&ancestor, &ours, &theirs).unwrap();
        assert_eq!(
            Lock::parse(&merged.to_string()).unwrap().entries,
            merged.entries
        );
        assert_eq!(
            merged
                .entries
                .iter()
                .map(|entry| entry.path.as_str())
                .collect::<Vec<_>>(),
            ["foo.bar", "foo/bar"]
        );
    }

    #[test]
    fn missing_stages_are_empty_locks() {
        let text = lock(&[("a", OID_A)]).to_string();
        let stage = || Some(ValidatedLockFile::parse(&text).unwrap());
        assert_eq!(
            merge_validated_files(None, stage(), None).unwrap(),
            lock(&[("a", OID_A)])
        );
        assert_eq!(
            merge_validated_files(stage(), None, stage()).unwrap(),
            Lock::default()
        );
    }

    #[test]
    fn the_first_descendant_decides_which_prefix_conflict_is_reported() {
        let ours = lock(&[("a", OID_A), ("a-", OID_A)]);
        let theirs = lock(&[("a-/x", OID_B), ("a/b", OID_B)]);
        assert_eq!(
            merge(&lock(&[]), &ours, &theirs).unwrap_err(),
            MergeConflict::DirectoryPrefix {
                ancestor: "a-".to_owned(),
                descendant: "a-/x".to_owned(),
            }
        );
    }

    #[test]
    fn same_path_conflicts_take_precedence_over_prefix_conflicts() {
        let ancestor = lock(&[]);
        let ours = lock(&[("a", OID_A), ("foo", OID_A)]);
        let theirs = lock(&[("a", OID_B), ("foo/bar", OID_B)]);
        let MergeConflict::Paths(conflicts) = merge(&ancestor, &ours, &theirs).unwrap_err() else {
            panic!("expected same-path conflict first");
        };
        assert_eq!(conflicts.len(), 1);
        assert_eq!(conflicts[0].path, "a");
    }

    #[test]
    fn independent_additions_on_both_sides_merge_cleanly() {
        let ancestor = lock(&[("a.bin", OID_A), ("d.bin", OID_A)]);
        let ours = lock(&[("a.bin", OID_A), ("b.bin", OID_B), ("d.bin", OID_A)]);
        let theirs = lock(&[("a.bin", OID_A), ("c.bin", OID_C), ("d.bin", OID_A)]);

        let merged = merge(&ancestor, &ours, &theirs).unwrap();
        let paths: Vec<_> = merged.entries.iter().map(|e| e.path.as_str()).collect();
        assert_eq!(paths, vec!["a.bin", "b.bin", "c.bin", "d.bin"]);
    }

    #[test]
    fn independent_modifications_to_distinct_paths_merge_cleanly() {
        let ancestor = lock(&[("a.bin", OID_A), ("b.bin", OID_A)]);
        let ours = lock(&[("a.bin", OID_B), ("b.bin", OID_A)]);
        let theirs = lock(&[("a.bin", OID_A), ("b.bin", OID_C)]);

        let merged = merge(&ancestor, &ours, &theirs).unwrap();
        let mut entries = merged.entries;
        entries.sort_by(|a, b| a.path.cmp(&b.path));
        assert_eq!(entries[0].oid, oid(OID_B));
        assert_eq!(entries[1].oid, oid(OID_C));
    }

    #[test]
    fn identical_additions_on_both_sides_merge_to_one_entry() {
        let ancestor = lock(&[]);
        let ours = lock(&[("a.bin", OID_A)]);
        let theirs = lock(&[("a.bin", OID_A)]);

        let merged = merge(&ancestor, &ours, &theirs).unwrap();
        assert_eq!(merged.entries.len(), 1);
        assert_eq!(merged.entries[0].oid, oid(OID_A));
    }

    #[test]
    fn identical_modifications_on_both_sides_merge_cleanly() {
        let ancestor = lock(&[("a.bin", OID_A)]);
        let ours = lock(&[("a.bin", OID_B)]);
        let theirs = lock(&[("a.bin", OID_B)]);

        let merged = merge(&ancestor, &ours, &theirs).unwrap();
        assert_eq!(
            merged.entries,
            vec![Entry {
                path: GatPath::parse_canonical("a.bin").unwrap(),
                oid: oid(OID_B),
            }]
        );
    }

    #[test]
    fn one_side_change_takes_the_changed_value() {
        let ancestor = lock(&[("a.bin", OID_A)]);
        let ours = lock(&[("a.bin", OID_B)]);
        let theirs = lock(&[("a.bin", OID_A)]);

        let merged = merge(&ancestor, &ours, &theirs).unwrap();
        assert_eq!(merged.entries[0].oid, oid(OID_B));
    }

    #[test]
    fn one_side_delete_is_honored() {
        let ancestor = lock(&[("a.bin", OID_A)]);
        let ours = lock(&[]);
        let theirs = lock(&[("a.bin", OID_A)]);

        let merged = merge(&ancestor, &ours, &theirs).unwrap();
        assert!(merged.entries.is_empty());
    }

    #[test]
    fn both_side_delete_stays_deleted() {
        let ancestor = lock(&[("a.bin", OID_A)]);
        let ours = lock(&[]);
        let theirs = lock(&[]);

        let merged = merge(&ancestor, &ours, &theirs).unwrap();
        assert!(merged.entries.is_empty());
    }

    #[test]
    fn same_path_add_add_with_different_values_conflicts() {
        let ancestor = lock(&[]);
        let ours = lock(&[("a.bin", OID_B)]);
        let theirs = lock(&[("a.bin", OID_C)]);

        let MergeConflict::Paths(conflicts) = merge(&ancestor, &ours, &theirs).unwrap_err() else {
            panic!("expected same-path conflicts");
        };
        assert_eq!(conflicts.len(), 1);
        assert_eq!(conflicts[0].path, "a.bin");
        assert_eq!(conflicts[0].ancestor, None);
        assert_eq!(conflicts[0].ours, Some(oid(OID_B)));
        assert_eq!(conflicts[0].theirs, Some(oid(OID_C)));
    }

    #[test]
    fn same_path_modify_modify_with_different_values_conflicts() {
        let ancestor = lock(&[("a.bin", OID_A)]);
        let ours = lock(&[("a.bin", OID_B)]);
        let theirs = lock(&[("a.bin", OID_C)]);

        let MergeConflict::Paths(conflicts) = merge(&ancestor, &ours, &theirs).unwrap_err() else {
            panic!("expected same-path conflicts");
        };
        assert_eq!(conflicts.len(), 1);
        assert_eq!(conflicts[0].path, "a.bin");
    }

    #[test]
    fn modify_delete_conflicts() {
        let ancestor = lock(&[("a.bin", OID_A)]);
        let ours = lock(&[]);
        let theirs = lock(&[("a.bin", OID_B)]);

        let MergeConflict::Paths(conflicts) = merge(&ancestor, &ours, &theirs).unwrap_err() else {
            panic!("expected same-path conflicts");
        };
        assert_eq!(conflicts.len(), 1);
        assert_eq!(conflicts[0].ours, None);
        assert_eq!(conflicts[0].theirs, Some(oid(OID_B)));
    }

    #[test]
    fn delete_modify_conflicts_symmetrically() {
        let ancestor = lock(&[("a.bin", OID_A)]);
        let ours = lock(&[("a.bin", OID_B)]);
        let theirs = lock(&[]);

        let MergeConflict::Paths(conflicts) = merge(&ancestor, &ours, &theirs).unwrap_err() else {
            panic!("expected same-path conflicts");
        };
        assert_eq!(conflicts.len(), 1);
        assert_eq!(conflicts[0].ours, Some(oid(OID_B)));
        assert_eq!(conflicts[0].theirs, None);
    }

    #[test]
    fn result_is_deterministically_sorted_by_path() {
        let ancestor = lock(&[]);
        let ours = lock(&[("z.bin", OID_A), ("a.bin", OID_A)]);
        let theirs = lock(&[("m.bin", OID_A)]);

        let merged = merge(&ancestor, &ours, &theirs).unwrap();
        let paths: Vec<_> = merged.entries.iter().map(|e| e.path.as_str()).collect();
        assert_eq!(paths, vec!["a.bin", "m.bin", "z.bin"]);
    }

    #[test]
    fn multiple_independent_conflicts_are_all_reported() {
        let ancestor = lock(&[("a.bin", OID_A), ("b.bin", OID_A)]);
        let ours = lock(&[("a.bin", OID_B), ("b.bin", OID_B)]);
        let theirs = lock(&[("a.bin", OID_C), ("b.bin", OID_C)]);

        let MergeConflict::Paths(conflicts) = merge(&ancestor, &ours, &theirs).unwrap_err() else {
            panic!("expected same-path conflicts");
        };
        assert_eq!(conflicts.len(), 2);
        assert_eq!(conflicts[0].path, "a.bin");
        assert_eq!(conflicts[1].path, "b.bin");
    }
}
