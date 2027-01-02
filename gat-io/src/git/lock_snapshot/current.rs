//! Compare a Git snapshot with the live desired state. The catalog and both
//! read plans borrow the same generation for the entire comparison.

use std::collections::HashSet;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use gat_core::lexical_path::GatPathRef;
use gat_core::lock::validated::ValidatedLockFile;
use gat_core::lock::{
    ChangedRow, EntryRef, LockDiff, LockShardId, RowChange, ShardContentIdentity, Unchanged,
};
use gat_core::selection::Selection;
use rayon::prelude::*;

use super::validation::{Validation, ValidationCache};
use super::{
    BatchSource, FILES_PER_WORKER, LockSnapshot, LockSnapshotError, ShardReader, SnapshotShard,
};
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

/// Uncompressed Git bytes per comparison window, plus at most one
/// in-flight shard per worker. Row offsets and decoded names cost extra.
const READ_AHEAD_BYTES: usize = 4 * 1024 * 1024;

impl LockSnapshot {
    /// Compare a persisted snapshot with the exact generation supplying
    /// both the reuse evidence and the desired rows.
    pub fn compare_with_current(
        &self,
        current: &ObservedDesired,
        selection: &Selection,
        unchanged: Unchanged,
    ) -> Result<Vec<ChangedRow>> {
        if unchanged == Unchanged::Keep
            && selection.is_unrestricted()
            && let [shard] = self.shards.as_slice()
            && shard.id.is_flat()
            && let Some(identity) = current.flat_scan_identity()
        {
            return self.compare_flat_scan(shard, current, identity);
        }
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

    /// Full status needs every row even when Git and the mirror agree.
    /// Decode the Git blob once and borrow it for both sides on a match.
    fn compare_flat_scan(
        &self,
        shard: &SnapshotShard,
        current: &ObservedDesired,
        identity: ShardContentIdentity,
    ) -> Result<Vec<ChangedRow>> {
        let reader = self.reader();
        let source = self.comparison_source(&self.shards);
        let mut blobs = source.objects(&self.repo);
        let blob = reader.read_blob(&mut blobs, shard, source.checkout().as_mut())?;
        let file = reader.decode(&blob.data)?;
        if ShardContentIdentity::hash(&blob.data) == identity {
            return Ok(file
                .entries()
                .map(|row| ChangedRow {
                    path: row.path.to_owned(),
                    change: RowChange::Unchanged { oid: row.oid },
                })
                .collect());
        }
        let mut diff = LockDiff::new(Unchanged::Keep);
        diff.try_merge(
            file.entries(),
            |visit| current.visit_shard(shard.id, visit),
            |_| false,
        )?;
        Ok(diff.into_rows())
    }

    /// Read a prefix in parallel without opening every Git object twice to
    /// measure it. Claim slots in order so the first error is deterministic.
    fn read_window<T: Send>(
        &self,
        shards: &[SnapshotShard],
        source: &BatchSource<'_>,
        budget: usize,
        decode: impl Fn(&ShardReader<'_>, LockShardId, gix::Blob<'_>) -> Result<T, LockSnapshotError>
        + Sync,
    ) -> Result<Vec<T>, LockSnapshotError> {
        let reader = self.reader();
        let mut results = Vec::new();
        results.resize_with(shards.len(), || None);
        let jobs = Mutex::new(shards.iter().zip(&mut results));
        let bytes = AtomicUsize::new(0);
        let read = |repo: &gix::Repository| {
            let mut blobs = source.objects(repo);
            let mut files = source.checkout();
            while bytes.load(Ordering::Relaxed) < budget {
                let Some((shard, slot)) = jobs.lock().expect("shard queue poisoned").next() else {
                    break;
                };
                *slot = Some(
                    reader
                        .read_blob(&mut blobs, shard, files.as_mut())
                        .and_then(|blob| {
                            bytes.fetch_add(blob.data.len(), Ordering::Relaxed);
                            decode(&reader, shard.id, blob)
                        }),
                );
            }
        };
        // Plan parallelism for the full comparison, even when only a few
        // large files fit in one window.
        let workers = source.workers(self.shards.len()).min(shards.len());
        if workers <= 1 {
            read(&self.repo);
        } else {
            let repo = self.repo.as_ref().clone().into_sync();
            (0..workers)
                .into_par_iter()
                .for_each(|_| read(&repo.to_thread_local()));
        }
        results.into_iter().flatten().collect()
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
        let max_files = FILES_PER_WORKER * rayon::current_num_threads();
        let mut remaining = snapshot.shards.as_slice();
        while !remaining.is_empty() {
            let window = &remaining[..remaining.len().min(max_files)];
            let results =
                snapshot.read_window(window, &source, READ_AHEAD_BYTES, |reader, id, blob| {
                    reader.changed_file(id, blob, catalog, known)
                })?;
            let (shards, tail) = remaining.split_at(results.len());
            remaining = tail;
            for (shard, (file, check)) in shards.iter().zip(results) {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn read_ahead_stops_at_the_byte_budget_and_returns_a_contiguous_prefix() {
        let tmp = test_support_git::empty_git_repo();
        for workers in [1, 4] {
            let pool = rayon::ThreadPoolBuilder::new()
                .num_threads(workers)
                .build()
                .unwrap();
            pool.install(|| {
                let reader = crate::GitReader::open_at_path(tmp.path()).unwrap();
                let text = format!("{}\n", gat_core::lock::VERSION);
                let blob = reader.repo.write_blob(&text).unwrap().detach();
                let shards = (0..=255)
                    .map(|n| SnapshotShard {
                        id: LockShardId::parse_canonical(&format!("gat.lock/{n:02x}.tsv")).unwrap(),
                        blob,
                    })
                    .collect();
                let snapshot = LockSnapshot::new(&reader, None, shards, "test".into()).unwrap();

                for budget in [1, 17 * text.len(), 65 * text.len() + 1] {
                    let ids = snapshot
                        .read_window(
                            &snapshot.shards,
                            &BatchSource::Git,
                            budget,
                            |reader, id, blob| {
                                reader.decode(&blob.data)?;
                                Ok(id)
                            },
                        )
                        .unwrap();
                    let minimum = budget.div_ceil(text.len());
                    assert!((minimum..minimum + workers).contains(&ids.len()));
                    assert!(
                        ids.iter().copied().eq(snapshot
                            .shards
                            .iter()
                            .take(ids.len())
                            .map(|shard| shard.id))
                    );
                }
            });
        }
    }
}
