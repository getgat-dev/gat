//! Local status and tracked-file listing orchestration.

use super::selection::{self, ResolvedSelection};
use gat_core::lexical_path::GatPath;
use gat_core::oid::Oid;
use gat_core::progress::{
    ProgressOperation, ProgressReporter, ProgressSpec, ProgressUnit, with_progress,
};
use gat_core::selection::Selection;
use gat_engine::{ChangedRow, CompareError, Repository, RowChange, Unchanged};
use rayon::prelude::*;

/// Whether the cache holds each distinct object, ordered by object ID.
struct CacheProbes(Vec<(Oid, CachePresence)>);

impl CacheProbes {
    fn presence(&self, oid: Oid) -> CachePresence {
        let index = self
            .0
            .binary_search_by_key(&oid, |&(probed, _)| probed)
            .expect("every tracked object was probed");
        self.0[index].1
    }
}

/// Probes each distinct object among `rows` once, reporting every row as
/// `checked` when its object's probe completes; removed rows have no object
/// and complete first.
fn probe_cache(
    rows: &[ChangedRow],
    contains: impl Fn(&Oid) -> bool + Sync,
    checked: impl Fn(u64) + Sync,
) -> CacheProbes {
    let mut oids: Vec<Oid> = rows
        .iter()
        .filter_map(|row| match row.change {
            RowChange::Added { oid }
            | RowChange::Modified { oid }
            | RowChange::Unchanged { oid } => Some(oid),
            RowChange::Removed => None,
        })
        .collect();
    let removed = rows.len() - oids.len();
    if removed != 0 {
        checked(removed as u64);
    }
    // Sorting groups shared content, and keeps consecutive probes in the
    // same cache fan-out directory.
    oids.par_sort_unstable();
    let shared: Vec<&[Oid]> = oids.chunk_by(|left, right| left == right).collect();
    CacheProbes(
        shared
            .into_par_iter()
            .map(|sharing| {
                let oid = sharing[0];
                let presence = if contains(&oid) {
                    CachePresence::Present
                } else {
                    CachePresence::Missing
                };
                checked(sharing.len() as u64);
                (oid, presence)
            })
            .collect(),
    )
}

#[derive(Clone, Debug)]
pub struct StatusRequest {
    /// None uses configured defaults; Some replaces them completely.
    pub selection: Option<Selection>,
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

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StatusRow {
    pub path: GatPath,
    pub change: StatusChange,
    pub mount: Option<gat_core::name::MountName>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StatusOutcome {
    NoTrackedFiles,
    NoMatchingFiles {
        scope: super::SelectionScope,
    },
    WorkingTree {
        scope: super::SelectionScope,
        rows: Vec<StatusRow>,
    },
}

#[derive(Debug, thiserror::Error)]
pub enum StatusError {
    #[error(transparent)]
    Policy(#[from] gat_engine::PathPolicyError),
    #[error(transparent)]
    Snapshot(#[from] gat_engine::RepoSnapshotError),
    #[error(transparent)]
    Repository(#[from] gat_engine::RepositoryError),
    #[error(transparent)]
    Compare(#[from] CompareError),
}

pub fn status(
    repo: &Repository,
    request: StatusRequest,
    progress: &dyn ProgressReporter,
) -> Result<StatusOutcome, StatusError> {
    let current = repo.comparisons().current(progress)?;
    let config = current.config();
    let ResolvedSelection { selection, scope } =
        selection::resolve(request.selection.as_ref(), config)?;
    // Snapshot validation, comparison, and result preparation all scale with
    // tracked entries even when the desired-state mirror was already current.
    let changes = with_progress(
        progress,
        ProgressSpec::indeterminate(ProgressOperation::ComparingState),
        |_| -> Result<_, StatusError> {
            Ok(current.staged_with_current(&selection, Unchanged::Keep)?)
        },
    )?;

    if changes.is_empty() {
        return Ok(if scope == super::SelectionScope::Unrestricted {
            StatusOutcome::NoTrackedFiles
        } else {
            StatusOutcome::NoMatchingFiles { scope }
        });
    }

    let ownership = gat_engine::MountOwnership::new(&config.mounts)?;
    let cache = current.cache_presence();
    let rows = with_progress(
        progress,
        ProgressSpec::items(
            ProgressOperation::InspectingCache,
            ProgressUnit::Entries,
            Some(changes.len() as u64),
        ),
        |inspect| -> Result<Vec<StatusRow>, StatusError> {
            let inspect = inspect.handle();
            let probes = probe_cache(
                &changes,
                |oid| cache.contains(oid),
                |count| inspect.inc(count),
            );
            Ok(changes
                .into_par_iter()
                .map(|ChangedRow { path, change }| {
                    let change = match change {
                        RowChange::Added { oid } => StatusChange::Added {
                            oid,
                            cache: probes.presence(oid),
                        },
                        RowChange::Modified { oid } => StatusChange::Modified {
                            oid,
                            cache: probes.presence(oid),
                        },
                        RowChange::Unchanged { oid } => StatusChange::Unchanged {
                            oid,
                            cache: probes.presence(oid),
                        },
                        RowChange::Removed => StatusChange::Removed,
                    };
                    StatusRow {
                        mount: ownership
                            .owner_for_path(&path)
                            .map(|owner| owner.name.clone()),
                        path,
                        change,
                    }
                })
                .collect())
        },
    )?;

    Ok(StatusOutcome::WorkingTree { scope, rows })
}

#[derive(Clone, Debug)]
pub struct LsFilesRequest {
    /// None uses configured defaults; Some replaces them completely.
    pub selection: Option<Selection>,
}

#[derive(Debug, thiserror::Error)]
pub enum LsFilesError {
    #[error(transparent)]
    Repository(#[from] gat_engine::RepositoryError),
    #[error(transparent)]
    DesiredState(#[from] gat_engine::RepositoryStateError),
}

/// Visit selected tracked entries in repository order.
pub fn visit_ls_files(
    repo: &Repository,
    request: LsFilesRequest,
    progress: &dyn ProgressReporter,
    mut visit: impl FnMut(gat_core::lock::Entry),
) -> Result<super::SelectionScope, LsFilesError> {
    let ResolvedSelection { selection, scope } =
        selection::resolve_for_read(request.selection.as_ref(), repo)?;
    with_progress(
        progress,
        ProgressSpec::items(ProgressOperation::LoadingState, ProgressUnit::Entries, None),
        |task| -> Result<(), LsFilesError> {
            let handle = task.handle();
            repo.visit_current_desired_entries(&selection, |entry| {
                visit(entry);
                handle.inc(1);
            })?;
            Ok(())
        },
    )?;
    Ok(scope)
}

#[cfg(test)]
mod tests {
    use super::*;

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
            |_| {
                assert_eq!(
                    checked.load(std::sync::atomic::Ordering::Relaxed),
                    1,
                    "removed entries complete before cache IO"
                );
                probes.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                false
            },
            |count| {
                checked.fetch_add(count, std::sync::atomic::Ordering::Relaxed);
            },
        );
        assert_eq!(probes.into_inner(), 1);
        assert_eq!(result.0, [(oid, CachePresence::Missing)]);
        assert_eq!(checked.into_inner(), rows.len() as u64);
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
                    |_| {
                        if started.fetch_add(1, std::sync::atomic::Ordering::Relaxed) == 1 {
                            receiver.lock().unwrap().recv().unwrap();
                        }
                        true
                    },
                    |count| {
                        assert_eq!(count, 1);
                        finished.send(()).unwrap();
                    },
                );
            });
    }
}
