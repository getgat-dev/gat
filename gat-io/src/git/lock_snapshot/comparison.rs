//! Report changes only after certifying both complete inputs. The shape of a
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
        let mut left = cache.lookup(self);
        let mut right = cache.lookup(other);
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
        let batches = self.map_batches(&changed, |repo, _, batch| {
            let mut rows = LockDiff::new(unchanged);
            let mut check = PairValidation::default();
            for &(a, b) in batch {
                let before = a.map(|shard| from.read_shard(repo, shard)).transpose()?;
                let after = b.map(|shard| to.read_shard(repo, shard)).transpose()?;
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

        // A certified input covers every shared name. A subset needs no
        // new cross-file check. For new names, conservative summaries can
        // sometimes exclude all conflicts without opening the shared files.
        match (left, right) {
            (Some(base), None) => right = check.after.with_base(base, !check.added_paths),
            (None, Some(base)) => left = check.before.with_base(base, !check.added_paths),
            _ => {}
        }
        let certified = left.is_some() && right.is_some();
        let shared_check = self.compare_shared(&shared, selection, unchanged, certified, diff)?;
        if known == (true, true) {
            return Ok(());
        }
        let before = if let Some(paths) = left {
            paths
        } else {
            check.before.include(shared_check);
            check.before.finish(self)?
        };
        let after = match right {
            Some(paths) => paths,
            None if self.shards == other.shards => before,
            None => {
                check.after.include(shared_check);
                check.after.finish(other)?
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
        let mut check = Validation::default();
        let reader = self.reader();
        if unchanged == Unchanged::Keep {
            for shard in shared {
                let file = reader.read_shard(&self.repo, shard)?;
                if !certified {
                    check.observe(&file);
                }
                merge_shard(diff, Some(&file), Some(&file), selection);
            }
        } else if certified {
            // A partial checkout can still be missing immutable objects.
            for shard in shared {
                if !self.repo.has_object(shard.blob) {
                    reader.read_blob(&self.repo, shard)?;
                }
            }
        } else {
            // For a large first read, try the same committed-byte check as
            // a local mount. Small diffs never need to open the checkout.
            let paths = if shared.len() >= super::FILES_PER_JOB {
                self.checkout_paths(shared)
            } else {
                None
            };
            let checks = self.map_shards(shared, paths.as_deref(), |reader, shard, data| {
                let mut file = Validation::default();
                file.observe(&(shard.id, reader.decode(data)?));
                Ok(file)
            })?;
            for file in checks {
                check.include(file);
            }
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
    added_paths: bool,
}

impl PairValidation {
    fn observe(
        &mut self,
        before: Option<&DecodedShard>,
        after: Option<&DecodedShard>,
        (before_known, after_known): (bool, bool),
    ) {
        if !before_known && let Some(file) = before {
            self.before.observe(file);
        }
        if !after_known && let Some(file) = after {
            self.after.observe(file);
        }
        if !self.added_paths {
            self.added_paths = match (before_known, after_known) {
                (true, false) => !covers_paths(before, after),
                (false, true) => !covers_paths(after, before),
                _ => false,
            };
        }
    }

    const fn include(&mut self, other: Self) {
        self.before.include(other.before);
        self.after.include(other.after);
        self.added_paths |= other.added_paths;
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
        let known = cache
            .as_ref()
            .and_then(|cache| cache.lookup(self))
            .is_some();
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
            let paths = validation.finish(self)?;
            if let Some(cache) = cache {
                cache.remember(&[(self, paths)]);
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
