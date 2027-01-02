//! Local status and tracked-file listing orchestration.

use super::ComparisonError;
use super::selection::{self, RequestedSelection, ResolvedSelection};
use gat_core::lexical_path::GatPath;
use gat_core::oid::Oid;
use gat_core::progress::{
    ProgressOperation, ProgressReporter, ProgressSpec, ProgressUnit, with_progress,
};
use gat_engine::{ChangedRow, Repository, RowChange, Unchanged};
use rayon::prelude::*;

/// Probe each distinct object once and report all paths sharing it together.
/// Removed rows complete first. Their result slots are ignored.
/// An error from `checked` stops the remaining probes.
fn probe_cache<P: FnMut(&Oid) -> bool, E: Send>(
    rows: &[ChangedRow],
    checker: impl Fn() -> P + Send + Sync,
    checked: impl Fn(u64) -> Result<(), E> + Sync,
) -> Result<Vec<CachePresence>, E> {
    // Sort references to disjoint result slots alongside the OIDs. This keeps
    // probes in cache directory order while writing directly in path order.
    let mut results = vec![CachePresence::Missing; rows.len()];
    let mut probes: Vec<_> = rows
        .iter()
        .zip(&mut results)
        .filter_map(|(row, slot)| match &row.change {
            RowChange::Added { oid }
            | RowChange::Modified { oid }
            | RowChange::Unchanged { oid } => Some((oid, slot)),
            RowChange::Removed => None,
        })
        .collect();
    let removed = rows.len() - probes.len();
    if removed != 0 {
        checked(removed as u64)?;
    }
    probes.par_sort_unstable_by_key(|(oid, _)| *oid);
    probes
        .par_chunk_by_mut(|left, right| left.0 == right.0)
        .try_for_each_init(checker, |contains, group| {
            let presence = if contains(group[0].0) {
                CachePresence::Present
            } else {
                CachePresence::Missing
            };
            for (_, slot) in &mut *group {
                **slot = presence;
            }
            checked(group.len() as u64)
        })?;
    Ok(results)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CachePresence {
    Present,
    Missing,
}

/// Cache presence exists exactly for rows that still have tracked content.
///
/// ```compile_fail
/// use gat_command::StatusChange;
/// use gat_core::oid::Oid;
/// let change = StatusChange::Added { oid: Oid::from_bytes([0; 32]) };
/// ```
///
/// ```compile_fail
/// use gat_command::{StatusChange, CachePresence};
/// let change = StatusChange::Removed { cache: CachePresence::Present };
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StatusChange {
    Added { oid: Oid, cache: CachePresence },
    Modified { oid: Oid, cache: CachePresence },
    Unchanged { oid: Oid, cache: CachePresence },
    Removed,
}

impl StatusChange {
    #[must_use]
    pub const fn cache_presence(self) -> Option<CachePresence> {
        match self {
            Self::Added { cache, .. }
            | Self::Modified { cache, .. }
            | Self::Unchanged { cache, .. } => Some(cache),
            Self::Removed => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StatusRow<'a> {
    pub path: &'a GatPath,
    pub change: StatusChange,
}

/// A comparison in path order, with one byte of cache evidence per row.
/// Lend paths and mount names from this snapshot instead of allocating a
/// second inventory for the report.
#[derive(Clone, Debug)]
pub struct StatusRows {
    changes: Vec<ChangedRow>,
    presence: Vec<CachePresence>,
    ownership: gat_engine::MountOwnership,
}

// Unrelated mount declarations are not part of a status report.
impl PartialEq for StatusRows {
    fn eq(&self, other: &Self) -> bool {
        self.entries().eq(other.entries())
            && self
                .changes
                .iter()
                .all(|row| self.mount_for_path(&row.path) == other.mount_for_path(&row.path))
    }
}

impl Eq for StatusRows {}

impl StatusRows {
    /// Resolve ownership from the observed configuration only for paths
    /// the caller will show. Counting changes needs no mount lookups.
    #[must_use]
    pub fn mount_for_path(&self, path: &GatPath) -> Option<&gat_core::name::MountName> {
        self.ownership.owner_for_path(path).map(|owner| owner.name)
    }

    pub fn entries(&self) -> impl ExactSizeIterator<Item = StatusRow<'_>> + Clone {
        self.changes
            .iter()
            .zip(&self.presence)
            .map(|(row, &cache)| {
                let change = match row.change {
                    RowChange::Added { oid } => StatusChange::Added { oid, cache },
                    RowChange::Modified { oid } => StatusChange::Modified { oid, cache },
                    RowChange::Unchanged { oid } => StatusChange::Unchanged { oid, cache },
                    RowChange::Removed => StatusChange::Removed,
                };
                StatusRow {
                    path: &row.path,
                    change,
                }
            })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StatusOutcome {
    NoTrackedFiles,
    NoMatchingFiles {
        scope: super::SelectionScope,
    },
    WorkingTree {
        scope: super::SelectionScope,
        rows: StatusRows,
    },
}

/// Compare the working lock with the Git index.
pub fn status(
    repo: &Repository,
    selection: &RequestedSelection,
    progress: &dyn ProgressReporter,
) -> Result<StatusOutcome, ComparisonError> {
    super::retry_changed(
        || status_once(repo, selection, progress),
        ComparisonError::is_changed,
    )
}

fn status_once(
    repo: &Repository,
    selection: &RequestedSelection,
    progress: &dyn ProgressReporter,
) -> Result<StatusOutcome, ComparisonError> {
    let current = repo.compare_current(progress)?;
    let config = current.config();
    let ResolvedSelection { selection, scope } = selection::resolve(selection, config)?;
    // Snapshot validation, comparison, and result preparation all scale with
    // tracked entries even when the desired-state mirror was already current.
    let changes = with_progress(
        progress,
        ProgressSpec::indeterminate(ProgressOperation::ComparingState),
        |_| -> Result<_, ComparisonError> {
            repo.check_cancelled()?;
            Ok(current.staged_with_current(&selection, Unchanged::Keep)?)
        },
    )?;
    repo.check_cancelled()?;

    if changes.is_empty() {
        return Ok(if scope == super::SelectionScope::Unrestricted {
            StatusOutcome::NoTrackedFiles
        } else {
            StatusOutcome::NoMatchingFiles { scope }
        });
    }

    let ownership = gat_engine::MountOwnership::new(&config.mounts)?;
    let cache = current.cache_presence();
    // The comparison owns its rows. Release the pinned ledger or decoded
    // lock before building the cache probe list.
    drop(current);
    let presence = with_progress(
        progress,
        ProgressSpec::items(
            ProgressOperation::InspectingCache,
            ProgressUnit::Entries,
            Some(changes.len() as u64),
        ),
        |inspect| {
            let inspect = inspect.handle();
            let checked = |count| {
                inspect.inc(count);
                repo.check_cancelled()
            };
            // A fresh clone has no object namespace. Skip sorting and
            // probing every distinct OID when one observation suffices.
            if changes.len() > 1 && cache.object_namespace_missing() {
                checked(changes.len() as u64)?;
                Ok(vec![CachePresence::Missing; changes.len()])
            } else {
                probe_cache(&changes, || cache.checker(), checked)
            }
        },
    )?;
    debug_assert_eq!(changes.len(), presence.len());
    let rows = StatusRows {
        changes,
        presence,
        ownership,
    };
    Ok(StatusOutcome::WorkingTree { scope, rows })
}

#[derive(Debug, thiserror::Error)]
pub enum LsFilesError {
    #[error(transparent)]
    Repository(#[from] gat_engine::RepositoryError),
    #[error(transparent)]
    Snapshot(#[from] gat_engine::RepoSnapshotError),
}

/// List the first `limit` selected entries, counting all matches. With no
/// limit every selected entry is retained.
pub fn ls_files(
    repo: &Repository,
    selection: &RequestedSelection,
    progress: &dyn ProgressReporter,
    limit: Option<usize>,
) -> Result<(super::SelectionScope, gat_engine::TrackedEntries), LsFilesError> {
    // An inline selection needs no configuration, not even a valid one.
    let config = match selection {
        RequestedSelection::Inline(_) => None,
        RequestedSelection::Named(_) | RequestedSelection::Configured => {
            Some(repo.observe_config()?)
        }
    };
    let defaults = gat_core::config::Config::default();
    let ResolvedSelection { selection, scope } = selection::resolve(
        selection,
        config
            .as_ref()
            .map_or(&defaults, gat_engine::PinnedConfig::config),
    )?;
    let entries = with_progress(
        progress,
        ProgressSpec::items(ProgressOperation::LoadingState, ProgressUnit::Entries, None),
        |task| repo.current_entries(&selection, config.as_ref(), limit, &task.handle()),
    )?;
    Ok((scope, entries))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::convert::Infallible;

    #[test]
    fn cache_presence_probes_shared_content_once_and_skips_removals() {
        let oid = Oid::from_hex(&"a".repeat(64)).unwrap();
        let rows = vec![
            ChangedRow {
                path: GatPath::parse_canonical("a").unwrap(),
                change: RowChange::Added { oid },
            },
            ChangedRow {
                path: GatPath::parse_canonical("b").unwrap(),
                change: RowChange::Unchanged { oid },
            },
            ChangedRow {
                path: GatPath::parse_canonical("c").unwrap(),
                change: RowChange::Removed,
            },
        ];
        let probes = std::sync::atomic::AtomicUsize::new(0);
        let checked = std::sync::atomic::AtomicU64::new(0);
        let result = probe_cache(
            &rows,
            || {
                |_| {
                    assert_eq!(
                        checked.load(std::sync::atomic::Ordering::Relaxed),
                        1,
                        "removed entries complete before cache IO"
                    );
                    probes.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    false
                }
            },
            |count| {
                checked.fetch_add(count, std::sync::atomic::Ordering::Relaxed);
                Ok::<_, Infallible>(())
            },
        )
        .unwrap();
        assert_eq!(probes.into_inner(), 1);
        assert_eq!(result[..2], [CachePresence::Missing; 2]);
        assert_eq!(checked.into_inner(), rows.len() as u64);
    }
    #[test]
    fn probe_results_follow_path_order_across_shared_hits_and_misses() {
        use std::sync::atomic::{AtomicU64, Ordering};
        let hit = Oid::from_bytes([2; 32]);
        let miss = Oid::from_bytes([1; 32]);
        let rows = [
            ("a", RowChange::Modified { oid: hit }),
            ("b", RowChange::Removed),
            ("c", RowChange::Added { oid: miss }),
            ("d", RowChange::Unchanged { oid: hit }),
            ("e", RowChange::Modified { oid: miss }),
        ]
        .map(|(path, change)| ChangedRow {
            path: GatPath::parse_canonical(path).unwrap(),
            change,
        });
        let calls = AtomicU64::new(0);
        let checked = AtomicU64::new(0);
        let result = probe_cache(
            &rows,
            || {
                |oid| {
                    calls.fetch_add(1, Ordering::Relaxed);
                    *oid == hit
                }
            },
            |count| {
                checked.fetch_add(count, Ordering::Relaxed);
                Ok::<_, Infallible>(())
            },
        )
        .unwrap();
        assert_eq!(calls.into_inner(), 2);
        assert_eq!(checked.into_inner(), 5);
        assert_eq!(result[0], CachePresence::Present);
        assert_eq!(
            result[2..],
            [
                CachePresence::Missing,
                CachePresence::Present,
                CachePresence::Missing
            ]
        );
    }

    #[test]
    fn completed_probe_reports_while_another_probe_is_blocked() {
        let first = Oid::from_bytes([1; 32]);
        let second = Oid::from_bytes([2; 32]);
        let rows = [
            ChangedRow {
                path: GatPath::parse_canonical("a").unwrap(),
                change: RowChange::Added { oid: first },
            },
            ChangedRow {
                path: GatPath::parse_canonical("b").unwrap(),
                change: RowChange::Added { oid: second },
            },
        ];
        let (finished, receiver) = std::sync::mpsc::channel();
        let receiver = std::sync::Mutex::new(receiver);
        let started = std::sync::atomic::AtomicUsize::new(0);
        rayon::ThreadPoolBuilder::new()
            .num_threads(2)
            .build()
            .unwrap()
            .install(|| {
                probe_cache(
                    &rows,
                    || {
                        |_| {
                            if started.fetch_add(1, std::sync::atomic::Ordering::Relaxed) == 1 {
                                receiver.lock().unwrap().recv().unwrap();
                            }
                            true
                        }
                    },
                    |count| {
                        assert_eq!(count, 1);
                        finished.send(()).unwrap();
                        Ok::<_, Infallible>(())
                    },
                )
                .unwrap();
            });
    }
}
