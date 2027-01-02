//! Report changes only after certifying both complete inputs. The shape of a
//! partial read is private to this module.

use std::rc::Rc;

use gat_core::lock::{ChangedRow, EntryBuffer, LockDiff, LockShardId, Unchanged};
use gat_core::selection::Selection;

use super::checkout::{Checkout, CheckoutBatch};
use super::validation::{Validation, ValidationCache};
use super::{
    FILES_PER_WORKER, LockSnapshot, LockSnapshotError, ObjectBatch, ShardReader, SnapshotShard,
};
use crate::lock::{DecodedShard, merged_entries};

impl LockSnapshot {
    /// Return selected changes in path order. Even identical Git objects
    /// need a whole-lock validation before their first use.
    pub fn compare_to(
        &self,
        other: &Self,
        selection: &Selection,
        unchanged: Unchanged,
    ) -> Result<Vec<ChangedRow>, LockSnapshotError> {
        let mut diff = LockDiff::new(unchanged);
        if self.shard_levels != other.shard_levels
            || self.repo.git_dir() != other.repo.git_dir()
            || self.has_replacements()
            || other.has_replacements()
            || (self.shard_levels.is_flat() && self.shards != other.shards)
        {
            self.compare_ordered(other, selection, &mut diff)?;
        } else {
            self.compare_shards(other, selection, unchanged, &mut diff)?;
        }
        Ok(diff.into_rows())
    }

    fn compare_ordered(
        &self,
        other: &Self,
        selection: &Selection,
        diff: &mut LockDiff,
    ) -> Result<(), LockSnapshotError> {
        if selection.is_unrestricted() {
            let before = self.read_lock()?;
            let after = other.read_lock()?;
            diff.merge(before.ordered_entries(None), after.ordered_entries(None));
            return Ok(());
        }

        let project = |snapshot: &Self| snapshot.selected_files(selection, None);
        let (before, after) = match (self.shard_levels.is_flat(), other.shard_levels.is_flat()) {
            (true, true) => {
                // Borrow the second flat input directly instead of duplicating
                // every path matched by a broad glob.
                let before = self.selected_files(selection, Some(other))?;
                let after = other.read_lock()?;
                diff.merge(
                    merged_entries(before.iter().map(EntryBuffer::entries)),
                    after.ordered_entries(Some(selection)),
                );
                return Ok(());
            }
            (false, true) => {
                // Release the flat blob before starting the shard readers.
                // Keep diagnostics in left-to-right order if both locks fail.
                let after = project(other);
                (project(self)?, after?)
            }
            (_, false) => (project(self)?, project(other)?),
        };
        diff.merge(
            merged_entries(before.iter().map(EntryBuffer::entries)),
            merged_entries(after.iter().map(EntryBuffer::entries)),
        );
        Ok(())
    }

    /// Retain only the selected rows of each input. Placement and
    /// conflict checks must still see every path in every shard.
    fn selected_files(
        &self,
        selection: &Selection,
        next_flat: Option<&Self>,
    ) -> Result<Vec<EntryBuffer>, LockSnapshotError> {
        // Git can reuse a flat buffer when the next blob is read through
        // the same handle. Otherwise release it before the second input.
        let reuse =
            next_flat.is_some_and(|next| !next.is_empty() && Rc::ptr_eq(&self.repo, &next.repo));
        let batches: Vec<Vec<_>> = self.read_shard_batches(
            &self.shards,
            &self.comparison_source(&self.shards),
            |reader, id, blob| {
                let file = if id.is_flat() && !reuse {
                    reader.decode_owned(blob.detach().data)?
                } else {
                    reader.decode(&blob.data)?
                };
                let check = Validation::for_file(id, &file);
                let rows: EntryBuffer = file.selected_entries(Some(selection)).collect();
                Ok((rows, check))
            },
        )?;
        let mut files = Vec::new();
        let mut check = Validation::default();
        for (file, part) in batches.into_iter().flatten() {
            check.include(part);
            if !file.is_empty() {
                files.push(file);
            }
        }
        check.finish(self)?;
        Ok(files)
    }

    /// Distinct IDs at a uniform depth preclude cross-shard duplicates
    /// once every path has passed placement validation.
    fn compare_shards(
        &self,
        other: &Self,
        selection: &Selection,
        unchanged: Unchanged,
        diff: &mut LockDiff,
    ) -> Result<(), LockSnapshotError> {
        let cache = ValidationCache::open(self);
        let left = cache.lookup(self);
        if self.shards == other.shards {
            let check =
                self.compare_shared(&self.shards, selection, unchanged, left.is_some(), diff)?;
            if left.is_none() {
                cache.remember(&[(self, check.finish(self)?)]);
            }
            return Ok(());
        }
        let right = cache.lookup(other);
        let known = (left.is_some(), right.is_some());
        let mut shared = Vec::new();
        let mut changed = Vec::new();
        for pair in pairs(&self.shards, &other.shards, |shard| shard.id) {
            match pair {
                (Some(a), Some(b)) if a == b => shared.push(a.clone()),
                _ => changed.push(pair),
            }
        }

        // Each worker retains at most one pair of files and its output.
        let from = self.reader();
        let to = other.reader();
        let sample = changed.first().and_then(|&(left, right)| left.or(right));
        let (left_checkout, right_checkout) = if changed.len() >= FILES_PER_WORKER {
            (
                self.comparison_checkout(&self.shards),
                other.comparison_checkout(&other.shards),
            )
        } else {
            (None, None)
        };
        let source = self.batch_source(changed.len(), sample, None);
        let batches = self.map_batches(&changed, &source, |blobs, batch| {
            let mut left_files = left_checkout.as_ref().map(Checkout::batch);
            let mut right_files = right_checkout.as_ref().map(Checkout::batch);
            let mut rows = LockDiff::new(unchanged);
            let mut check = PairValidation::default();
            for &(a, b) in batch {
                let before = a
                    .map(|shard| from.read_shard(blobs, shard, left_files.as_mut()))
                    .transpose()?;
                let after = b
                    .map(|shard| to.read_shard(blobs, shard, right_files.as_mut()))
                    .transpose()?;
                check.observe(before.as_ref(), after.as_ref(), known);
                merge_shard(&mut rows, before.as_ref(), after.as_ref(), selection);
            }
            Ok((rows, check))
        })?;
        let mut check = PairValidation::default();
        for (rows, part) in batches {
            check.include(part);
            diff.append(rows);
        }

        // Either certified input covers all the shared names. Only
        // additions to that input can introduce new conflicts.
        let certified = left.is_some() || right.is_some();
        let shared_check = self.compare_shared(&shared, selection, unchanged, certified, diff)?;
        let (before, after) = match (left, right) {
            (Some(_), Some(_)) => return Ok(()),
            (Some(base), None) => (base, check.after.with_base(base, other)?),
            (None, Some(base)) => (check.before.with_base(base, self)?, base),
            (None, None) => {
                check.before.include(shared_check);
                check.after.include(shared_check);
                (check.before.finish(self)?, check.after.finish(other)?)
            }
        };
        cache.remember(&[(self, before), (other, after)]);
        Ok(())
    }

    fn compare_shared(
        &self,
        shared: &[SnapshotShard],
        selection: &Selection,
        unchanged: Unchanged,
        certified: bool,
        diff: &mut LockDiff,
    ) -> Result<Validation, LockSnapshotError> {
        if unchanged == Unchanged::Drop && certified {
            self.check_shared_objects(shared)?;
            return Ok(Validation::default());
        }
        let source = self.comparison_source(shared);
        if unchanged == Unchanged::Drop {
            let batches: Vec<Validation> =
                self.read_shard_batches(shared, &source, |reader, id, blob| {
                    Ok(Validation::for_file(id, &reader.decode(&blob.data)?))
                })?;
            return Ok(batches.into_iter().collect());
        }

        let mut check = Validation::default();
        let reader = self.reader();
        let mut blobs = source.objects(&self.repo);
        let mut checkout = source.checkout();
        for shard in shared {
            let file = reader.read_shard(&mut blobs, shard, checkout.as_mut())?;
            if !certified {
                check.include(Validation::for_file(shard.id, &file.1));
            }
            merge_shard(diff, Some(&file), Some(&file), selection);
        }
        Ok(check)
    }
}

/// Evidence for the files that differ. A new path is relative to the
/// already certified side, in either direction of comparison.
#[derive(Default)]
struct PairValidation {
    before: Validation,
    after: Validation,
}

impl PairValidation {
    fn observe(
        &mut self,
        before: Option<&DecodedShard>,
        after: Option<&DecodedShard>,
        (before_known, after_known): (bool, bool),
    ) {
        // Content-only edits preserve every placement and directory
        // prefix. Both files already passed syntax and order checks.
        if !before_known
            && !after_known
            && let (Some(left), Some(right)) = (before, after)
            && same_paths(left, right)
        {
            let paths = Validation::for_file(left.0, &left.1);
            self.before.include(paths);
            self.after.include(paths);
            return;
        }
        if !before_known && let Some(file) = before {
            self.before
                .observe_changes(file, after.filter(|_| after_known));
        }
        if !after_known && let Some(file) = after {
            self.after
                .observe_changes(file, before.filter(|_| before_known));
        }
    }

    const fn include(&mut self, other: Self) {
        self.before.include(other.before);
        self.after.include(other.after);
    }
}

fn same_paths((a, left): &DecodedShard, (b, right): &DecodedShard) -> bool {
    a == b
        && left.len() == right.len()
        && left
            .entries()
            .map(|entry| entry.path)
            .eq(right.entries().map(|entry| entry.path))
}

impl ShardReader<'_> {
    fn read_shard(
        &self,
        blobs: &mut ObjectBatch<'_>,
        shard: &SnapshotShard,
        checkout: Option<&mut CheckoutBatch<'_>>,
    ) -> Result<DecodedShard, LockSnapshotError> {
        Ok((
            shard.id,
            self.decode_owned(self.read_blob(blobs, shard, checkout)?.detach().data)?,
        ))
    }
}

/// Pair two sorted file catalogs, including one-sided additions and removals.
fn pairs<'a, T>(
    left: &'a [T],
    right: &'a [T],
    id: impl Fn(&T) -> LockShardId,
) -> impl Iterator<Item = (Option<&'a T>, Option<&'a T>)> {
    let mut left = left.iter().peekable();
    let mut right = right.iter().peekable();
    std::iter::from_fn(move || {
        let key = left
            .peek()
            .into_iter()
            .chain(right.peek())
            .map(|file| id(file))
            .min()?;
        Some((
            left.next_if(|file| id(file) == key),
            right.next_if(|file| id(file) == key),
        ))
    })
}

fn merge_shard<'a>(
    diff: &mut LockDiff,
    left: Option<&'a DecodedShard>,
    right: Option<&'a DecodedShard>,
    selection: &Selection,
) {
    let entries = |(_, file): &'a DecodedShard| file.selected_entries(Some(selection));
    diff.merge(
        left.into_iter().flat_map(entries),
        right.into_iter().flat_map(entries),
    );
}
