//! Compare a Git snapshot with the pinned desired state. The catalog and
//! both query plans borrow the same generation for the entire comparison.

use std::collections::HashSet;

use gat_core::lexical_path::GatPathRef;
use gat_core::lock::validated::ValidatedLockFile;
use gat_core::lock::{
    ChangedRow, EntryRef, LockDiff, LockShardId, ShardContentIdentity, Unchanged,
};
use gat_core::selection::Selection;

use super::validation::{Validation, ValidationCache};
use super::{LockSnapshot, LockSnapshotError, ShardReader};
use crate::lock::{DecodedShard, merged_entries, retain_shard};
use crate::{DesiredQuery, DesiredRefresh, PinnedDesired, StateStoreError};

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
        let mut shards = CurrentShards::new(current);
        let mut diff = LockDiff::new(unchanged);
        if unchanged == Unchanged::Drop
            && selection.is_unrestricted()
            && self.shard_levels == current.refresh().shard_levels()
        {
            shards.compare_by_shard::<E>(self, known, &mut diff)?;
        } else {
            shards.compare_ordered::<E>(self, known, selection, unchanged, &mut diff)?;
        }
        if !known {
            let paths = shards.validation.finish(self)?;
            if let Some(cache) = cache {
                cache.remember(&[(self, paths)]);
            }
        }
        Ok(diff.into_rows())
    }
}

impl ShardReader<'_> {
    /// A byte-for-byte match needs no Git rows for comparison. On a first
    /// read we still need its path summary for conflicts with changed files.
    fn changed_file(
        &self,
        id: LockShardId,
        blob: gix::Blob<'_>,
        catalog: &DesiredRefresh,
        known: bool,
    ) -> Result<(Option<DecodedShard>, Validation), LockSnapshotError> {
        let shared = catalog
            .shard_identity(id)
            .is_some_and(|expected| ShardContentIdentity::hash(&blob.data) == expected);
        if shared {
            let check = if known || id.is_flat() {
                Validation::default()
            } else {
                Validation::for_file(id, &self.decode(&blob.data)?)
            };
            return Ok((None, check));
        }
        let file = self.decode_owned(blob.detach().data)?;
        let validation = if known {
            Validation::default()
        } else {
            Validation::for_file(id, &file)
        };
        Ok((Some((id, file)), validation))
    }
}

/// The unmatched IDs are candidates for additions or edits on the current side.
struct CurrentShards<'a> {
    current: &'a PinnedDesired,
    unmatched: HashSet<LockShardId>,
    validation: Validation,
}

impl<'a> CurrentShards<'a> {
    fn new(current: &'a PinnedDesired) -> Self {
        let unmatched = current
            .refresh()
            .shard_identities()
            .map(|(id, _)| id)
            .collect();
        Self {
            current,
            unmatched,
            validation: Validation::default(),
        }
    }

    /// Compare against a single pinned shard cursor before opening the
    /// next file, even when every Git shard changed.
    fn compare_by_shard<E>(
        &mut self,
        snapshot: &LockSnapshot,
        known: bool,
        diff: &mut LockDiff,
    ) -> Result<(), E>
    where
        E: From<LockSnapshotError> + From<StateStoreError>,
    {
        let reader = snapshot.reader();
        let source = snapshot.comparison_source(&snapshot.shards);
        let mut blobs = source.objects(&snapshot.repo);
        let mut batch = source.checkout();
        for shard in &snapshot.shards {
            let blob = reader.read_blob(&mut blobs, shard, batch.as_mut())?;
            let (file, check) =
                reader.changed_file(shard.id, blob, self.current.refresh(), known)?;
            self.validation.include(check);
            let indexed = self.unmatched.remove(&shard.id);
            if let Some((id, file)) = file {
                diff.try_merge(
                    file.entries(),
                    |visit| {
                        if indexed {
                            self.current.store().visit_desired_shard(id, visit)?;
                        }
                        Ok::<_, StateStoreError>(())
                    },
                    |_| false,
                )?;
            }
        }
        for &id in &self.unmatched {
            diff.try_merge(
                [],
                |visit| self.current.store().visit_desired_shard(id, visit),
                |_| false,
            )?;
        }
        Ok(())
    }

    /// Filter before retaining any Git rows. Validation still covers
    /// every path, and the index supplies a single ordered cursor.
    fn compare_ordered<E>(
        &mut self,
        snapshot: &LockSnapshot,
        known: bool,
        selection: &Selection,
        unchanged: Unchanged,
        diff: &mut LockDiff,
    ) -> Result<(), E>
    where
        E: From<LockSnapshotError> + From<StateStoreError>,
    {
        let catalog = self.current.refresh();
        let batches: Vec<Vec<_>> = snapshot.read_shard_batches(
            &snapshot.shards,
            &snapshot.comparison_source(&snapshot.shards),
            |reader, id, blob| {
                let (file, check) = reader.changed_file(id, blob, catalog, known)?;
                let selected = file.map(|(id, file)| {
                    if selection.is_unrestricted() {
                        retain_shard(id, file)
                    } else {
                        (id, file.into_compact(Some(selection)))
                    }
                });
                Ok((selected, check))
            },
        )?;
        let inputs = batches.into_iter().flatten();
        let mut files = Vec::new();
        for (shard, (file, check)) in snapshot.shards.iter().zip(inputs) {
            self.validation.include(check);
            let Some((_, file)) = file else {
                self.unmatched.remove(&shard.id);
                continue;
            };
            // A filtered-out edit still leaves the current side unmatched,
            // but needs no Git cursor in the ordered merge.
            if !file.is_empty() {
                files.push(file);
            }
        }
        let git = merged_entries(files.iter().map(ValidatedLockFile::entries));
        if unchanged == Unchanged::Drop && self.unmatched.is_empty() {
            // Every current path matches. Only removals can remain.
            diff.merge(git, std::iter::empty::<EntryRef<'_>>());
        } else {
            self.current.store().with_desired_rows(
                DesiredQuery::for_selection(selection),
                |rows| {
                    diff.try_merge(
                        git,
                        |visit| rows.for_each(visit),
                        |path| self.is_shared_path(path),
                    )
                },
            )?;
        }
        Ok(())
    }

    fn is_shared_path(&self, path: GatPathRef<'_>) -> bool {
        if self.unmatched.is_empty() {
            return true;
        }
        let current = self.current.refresh();
        if self.unmatched.len() == current.shard_identities().len() {
            return false;
        }
        let id =
            gat_core::lock::validated::shard_id_for_path(path.as_str(), current.shard_levels());
        !self.unmatched.contains(&id)
    }
}
