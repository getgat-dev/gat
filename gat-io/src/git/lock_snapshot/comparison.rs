//! Compare only after certifying both complete inputs. The shape of a
//! partial read is private to this module.

use std::collections::HashSet;

use gat_core::lexical_path::GatPathRef;
use gat_core::lock::validated::ValidatedLockFile;
use gat_core::lock::{
    ChangedRow, EntryBuffer, EntryRef, LockDiff, LockShardId, ShardContentIdentity, Unchanged,
};
use gat_core::selection::Selection;

use super::validation::{Validation, ValidationCache};
use super::{LockSnapshot, LockSnapshotError, SnapshotShard};
use crate::lock::{DecodedShard, merged_rows};
use crate::{DesiredQuery, PinnedDesired, StateStoreError};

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
            let cache = ValidationCache::open(self);
            let known = (cache.contains(self), cache.contains(other));
            self.compare_shards(other, selection, unchanged, known, &mut diff)?;
            if known != (true, true) {
                cache.remember(&[self, other]);
            }
        }
        Ok(diff.into_rows())
    }

    fn compare_ordered(
        &self,
        other: &Self,
        selection: &Selection,
        diff: &mut LockDiff,
    ) -> Result<(), LockSnapshotError> {
        let before = self.read_lock()?;
        if selection.is_unrestricted() {
            let after = other.read_lock()?;
            diff.merge(before.ordered_entries(None), after.ordered_entries(None));
        } else {
            // Validate every row before projecting. Release the large
            // source and its row index before opening the second input.
            let mut selected = EntryBuffer::new();
            for entry in before.ordered_entries(Some(selection)) {
                selected.push(entry);
            }
            drop(before);
            let after = other.read_lock()?;
            diff.merge(selected.entries(), after.ordered_entries(Some(selection)));
        }
        Ok(())
    }

    /// One pair at a time, retaining only reported rows. The catalogs have
    /// distinct IDs at one depth, so correct placement precludes duplicates.
    fn compare_shards(
        &self,
        other: &Self,
        selection: &Selection,
        unchanged: Unchanged,
        (left_known, right_known): (bool, bool),
        diff: &mut LockDiff,
    ) -> Result<(), LockSnapshotError> {
        let mut shared = Vec::new();
        let mut changed = Vec::new();
        for pair in pairs(&self.shards, &other.shards, |shard| shard.id) {
            match pair {
                (Some(a), Some(b)) if a == b => shared.push(a.clone()),
                _ => changed.push(pair),
            }
        }

        let from = self.reader();
        let to = other.reader();
        let batches = self.map_batches(&changed, |repo, _, batch| {
            let mut rows = LockDiff::new(unchanged);
            let mut left = Validation::default();
            let mut right = Validation::default();
            let mut subset = left_known != right_known;
            for &(before, after) in batch {
                let before = before
                    .map(|shard| from.read_shard(repo, shard))
                    .transpose()?;
                let after = after.map(|shard| to.read_shard(repo, shard)).transpose()?;
                if !left_known && let Some(file) = &before {
                    left.observe(file);
                }
                if !right_known && let Some(file) = &after {
                    right.observe(file);
                }
                // A subset of a certified lock cannot introduce a conflict.
                // Match every name in its original shard before filtering.
                let (before, after) = (before.as_ref(), after.as_ref());
                if subset {
                    subset = if left_known {
                        covers_paths(before, after)
                    } else {
                        covers_paths(after, before)
                    };
                }
                merge_shard(&mut rows, before, after, selection);
            }
            Ok((rows, left, right, subset))
        })?;

        let mut left = Validation::default();
        let mut right = Validation::default();
        let mut subset = true;
        for (rows, before, after, covered) in batches {
            left.include(before);
            right.include(after);
            subset &= covered;
            diff.append(rows);
        }

        let certified = (left_known && right_known) || subset;
        if unchanged == Unchanged::Keep {
            // Status must emit every selected row, even in shared files.
            for shard in &shared {
                let file = from.read_shard(&self.repo, shard)?;
                if !certified {
                    left.observe(&file);
                    right.observe(&file);
                }
                merge_shard(diff, Some(&file), Some(&file), selection);
            }
        } else if certified {
            // A partial checkout can still be missing immutable objects.
            for shard in &shared {
                if !self.repo.has_object(shard.blob) {
                    self.reader().read_blob(&self.repo, shard)?;
                }
            }
        } else {
            // For a large first read, try the same committed-byte check as
            // a local mount. Small diffs never need to open the checkout.
            let paths = if shared.len() >= super::FILES_PER_JOB {
                self.checkout_paths(&shared)
            } else {
                None
            };
            let checks = self.map_shards(&shared, paths.as_deref(), |reader, shard, data| {
                let mut check = Validation::default();
                check.observe(&(shard.id, reader.decode(data)?));
                Ok(check)
            })?;
            for check in checks {
                left.include(check);
                right.include(check);
            }
        }
        if !certified {
            if !left_known {
                left.finish(self)?;
            }
            if !right_known && self.shards != other.shards {
                right.finish(other)?;
            }
        }
        Ok(())
    }
}

impl super::ShardReader<'_> {
    fn read_shard(
        &self,
        repo: &gix::Repository,
        shard: &SnapshotShard,
    ) -> Result<DecodedShard, LockSnapshotError> {
        Ok((shard.id, self.decode(self.read_blob(repo, shard)?)?))
    }
}

/// Each file was decoded in strict path order. Match every candidate
/// against a distinct row in the same certified shard.
fn covers_paths(known: Option<&DecodedShard>, candidate: Option<&DecodedShard>) -> bool {
    let mut rows = known.into_iter().flat_map(|(_, file)| file.entries());
    candidate
        .into_iter()
        .flat_map(|(_, file)| file.entries())
        .all(|row| rows.by_ref().any(|prior| prior.path == row.path))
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

impl LockSnapshot {
    /// Compare a persisted snapshot with the exact generation supplying
    /// both the reuse evidence and the desired rows.
    pub fn compare_with_current<E>(
        &self,
        current: &PinnedDesired,
        selection: &Selection,
        unchanged: Unchanged,
    ) -> Result<Vec<ChangedRow>, E>
    where
        E: From<LockSnapshotError> + From<StateStoreError>,
    {
        let cache = (!self.shard_levels.is_flat() && !self.has_replacements())
            .then(|| ValidationCache::open(self));
        let known = cache.as_ref().is_some_and(|cache| cache.contains(self));
        let by_shard = unchanged == Unchanged::Drop
            && selection.is_unrestricted()
            && self.shard_levels == current.refresh().shard_levels();
        let mut diff = LockDiff::new(unchanged);
        let mut remaining = CurrentShards::new(current);
        let mut validation = Validation::default();
        let catalog = current.refresh();
        let decode = |reader: &super::ShardReader<'_>, shard: &SnapshotShard, data: Vec<u8>| {
            let shared = catalog
                .shard_identity(shard.id)
                .is_some_and(|id| ShardContentIdentity::hash(&data) == id);
            let mut check = Validation::default();
            if shared && (known || shard.id.is_flat()) {
                return Ok((None, check));
            }
            let file = (shard.id, reader.decode(data)?);
            if !known {
                check.observe(&file);
            }
            Ok::<_, LockSnapshotError>(((!shared).then_some(file), check))
        };

        if by_shard {
            // Compare against a single pinned shard cursor before opening
            // the next file, even when every Git shard changed.
            let reader = self.reader();
            for shard in &self.shards {
                let (file, check) = decode(&reader, shard, reader.read_blob(&self.repo, shard)?)?;
                validation.include(check);
                if let Some((id, file)) = file {
                    remaining.merge_shard(id, file.entries(), &mut diff)?;
                } else {
                    remaining.unmatched.remove(&shard.id);
                }
            }
            remaining.add_unmatched(&mut diff)?;
        } else {
            // Filter before retaining any Git rows. Validation still covers
            // every path, and the index supplies a single ordered cursor.
            let inputs = self.map_shards(&self.shards, None, |reader, shard, data| {
                let (file, check) = decode(reader, shard, data)?;
                let selected = file.map(|(id, file)| {
                    if selection.is_unrestricted() {
                        crate::lock::retain_shard(id, file)
                    } else {
                        (id, file.into_compact(Some(selection)))
                    }
                });
                Ok((selected, check))
            })?;
            let mut files = Vec::new();
            for (shard, (file, check)) in self.shards.iter().zip(inputs) {
                validation.include(check);
                if let Some((_, file)) = file {
                    files.push(file);
                } else {
                    remaining.unmatched.remove(&shard.id);
                }
            }
            let git = merged_rows(files.iter().map(ValidatedLockFile::rows))
                .map(|(path, oid, _)| EntryRef { path, oid });
            if unchanged == Unchanged::Drop && remaining.unmatched.is_empty() {
                // Every current path matches. Only removals can remain.
                diff.merge(git, std::iter::empty::<EntryRef<'_>>());
            } else {
                current.store().with_desired_rows(
                    DesiredQuery::for_selection(selection),
                    |rows| {
                        diff.try_merge(
                            git,
                            |visit| rows.for_each(visit),
                            |path| remaining.is_shared_path(path),
                        )
                    },
                )?;
            }
        }
        if !known {
            validation.finish(self)?;
            if let Some(cache) = cache {
                cache.remember(&[self]);
            }
        }
        Ok(diff.into_rows())
    }
}

/// Tracks exact shard matches against one pinned generation. Remaining
/// IDs are candidates for additions or edits on the current side.
struct CurrentShards<'a> {
    current: &'a PinnedDesired,
    unmatched: HashSet<LockShardId>,
}

impl<'a> CurrentShards<'a> {
    fn new(current: &'a PinnedDesired) -> Self {
        let unmatched = current
            .refresh()
            .shard_identities()
            .map(|(id, _)| id)
            .collect();
        Self { current, unmatched }
    }

    fn has_shared_shards(&self) -> bool {
        self.unmatched.len() < self.current.refresh().shard_identities().len()
    }

    fn is_shared_path(&self, path: GatPathRef<'_>) -> bool {
        if self.unmatched.is_empty() {
            return true;
        }
        if !self.has_shared_shards() {
            return false;
        }
        let levels = self.current.refresh().shard_levels();
        let id = gat_core::lock::validated::shard_id_for_path(path.as_str(), levels);
        !self.unmatched.contains(&id)
    }

    fn merge_shard<'b>(
        &mut self,
        id: LockShardId,
        entries: impl Iterator<Item = EntryRef<'b>>,
        diff: &mut LockDiff,
    ) -> Result<(), StateStoreError> {
        diff.try_merge(
            entries,
            |visit| {
                if self.unmatched.remove(&id) {
                    self.current.store().visit_desired_shard(id, visit)?;
                }
                Ok(())
            },
            |_| false,
        )
    }

    fn add_unmatched(self, diff: &mut LockDiff) -> Result<(), StateStoreError> {
        for id in self.unmatched {
            diff.try_merge(
                [],
                |visit| self.current.store().visit_desired_shard(id, visit),
                |_| false,
            )?;
        }
        Ok(())
    }
}
