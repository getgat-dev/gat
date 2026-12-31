//! Compare a Git snapshot with the live desired state. The catalog and both
//! read plans borrow the same generation for the entire comparison.

use std::collections::HashSet;

use gat_core::lexical_path::GatPathRef;
use gat_core::lock::validated::ValidatedLockFile;
use gat_core::lock::{
    ChangedRow, EntryRef, LockDiff, LockShardId, ShardContentIdentity, Unchanged,
};
use gat_core::selection::Selection;

use super::validation::{Validation, ValidationCache};
use super::{FILES_PER_WORKER, LockSnapshot, LockSnapshotError, ShardReader};
use crate::lock::{DecodedShard, merged_entries, retain_shard};
use crate::{DesiredRefresh, ObservedDesired, StateStoreError};

/// Which side of a comparison with the current state could not be read.
#[derive(Debug, thiserror::Error)]
pub enum SnapshotComparisonError {
    #[error(transparent)]
    Snapshot(#[from] LockSnapshotError),
    #[error(transparent)]
    Mirror(#[from] StateStoreError),
}

type Result<T, E = SnapshotComparisonError> = std::result::Result<T, E>;

impl LockSnapshot {
    /// Compare a persisted snapshot with the exact generation supplying
    /// both the reuse evidence and the desired rows.
    pub fn compare_with_current(
        &self,
        current: &ObservedDesired,
        selection: &Selection,
        unchanged: Unchanged,
    ) -> Result<Vec<ChangedRow>> {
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
            && self.shard_levels == current.catalog().shard_levels()
        {
            shards.compare_by_shard(self, known, &mut diff)?;
        } else {
            shards.compare_ordered(self, known, selection, unchanged, &mut diff)?;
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
    current: &'a ObservedDesired,
    unmatched: HashSet<LockShardId>,
    validation: Validation,
}

impl<'a> CurrentShards<'a> {
    fn new(current: &'a ObservedDesired) -> Self {
        let unmatched = current
            .catalog()
            .shard_identities()
            .map(|(id, _)| id)
            .collect();
        Self {
            current,
            unmatched,
            validation: Validation::default(),
        }
    }

    /// Compare one shard at a time with a pinned cursor. Workers read and
    /// decode a window of files ahead, so even when every Git shard changed
    /// only one window is in memory.
    fn compare_by_shard(
        &mut self,
        snapshot: &LockSnapshot,
        known: bool,
        diff: &mut LockDiff,
    ) -> Result<()> {
        let catalog = self.current.catalog();
        let source = snapshot.comparison_source(&snapshot.shards);
        let window = FILES_PER_WORKER * rayon::current_num_threads();
        for shards in snapshot.shards.chunks(window) {
            let batches: Vec<Vec<_>> =
                snapshot.read_shard_batches(shards, &source, |reader, id, blob| {
                    reader.changed_file(id, blob, catalog, known)
                })?;
            for (shard, (file, check)) in shards.iter().zip(batches.into_iter().flatten()) {
                self.validation.include(check);
                let indexed = self.unmatched.remove(&shard.id);
                if let Some((id, file)) = file {
                    diff.try_merge(
                        file.entries(),
                        |visit| {
                            if indexed {
                                self.current.visit_shard(id, visit)?;
                            }
                            Ok::<_, StateStoreError>(())
                        },
                        |_| false,
                    )?;
                }
            }
        }
        for &id in &self.unmatched {
            diff.try_merge([], |visit| self.current.visit_shard(id, visit), |_| false)?;
        }
        Ok(())
    }

    /// Filter before retaining any Git rows. Validation still covers
    /// every path, and the index supplies a single ordered cursor.
    fn compare_ordered(
        &mut self,
        snapshot: &LockSnapshot,
        known: bool,
        selection: &Selection,
        unchanged: Unchanged,
        diff: &mut LockDiff,
    ) -> Result<()> {
        let catalog = self.current.catalog();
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
            diff.try_merge(
                git,
                |visit| {
                    self.current.visit_entries(selection, |row| {
                        visit(row);
                        Ok::<_, StateStoreError>(())
                    })
                },
                |path| self.is_shared_path(path),
            )?;
        }
        Ok(())
    }

    fn is_shared_path(&self, path: GatPathRef<'_>) -> bool {
        if self.unmatched.is_empty() {
            return true;
        }
        let current = self.current.catalog();
        if self.unmatched.len() == current.shard_identities().len() {
            return false;
        }
        let id = gat_core::lock::LockShardId::for_path(path, current.shard_levels());
        !self.unmatched.contains(&id)
    }
}
