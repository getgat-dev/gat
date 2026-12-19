//! Streaming object selection for current desired state and Git history.

use crate::desired_view::DesiredView;
use crate::history::HistoryError;
use crate::repository::Repository as Repo;
use gat_core::history::HistorySelection;
use gat_core::lexical_path::GatPath;
use gat_core::lock::LockError;
use gat_core::oid::Oid;
use gat_core::selection::Selection;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicUsize, Ordering};

/// One required object with a deterministic representative tracked path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SelectedObject {
    pub oid: Oid,
    pub representative_path: GatPath,
}

/// Streams selected desired-state rows through an engine-owned error surface.
pub fn visit_current_state_objects<E>(
    view: DesiredView<'_>,
    selection: &Selection,
    mut sink: impl FnMut(SelectedObject) -> Result<(), E>,
) -> Result<(), E>
where
    E: From<crate::RepositoryStateError>,
{
    view.visit_entries(selection, |entry| {
        sink(SelectedObject {
            oid: entry.oid,
            representative_path: entry.path,
        })
    })
}

/// Streams selected historical lock rows and reports shallow traversal.
#[doc(hidden)]
pub fn visit_history_objects<E>(
    repo: &Repo,
    history: &HistorySelection,
    selection: &Selection,
    mut sink: impl FnMut(SelectedObject) -> Result<(), E>,
) -> Result<bool, E>
where
    E: From<HistoryError> + From<LockError>,
{
    let stats = repo.visit_history_lock_entries::<E>(history, |path, oid| {
        if selection.matches_str(path.as_str()) {
            sink(SelectedObject {
                oid,
                representative_path: path.to_owned(),
            })?;
        }
        Ok(())
    })?;
    Ok(stats.shallow)
}

/// A sync fetch or repair can satisfy many paths with a single transfer.
/// With progress enabled, the grouping table doubles as a record of the
/// files already counted. Otherwise the first input can start immediately.
pub struct TransferFiles<'a> {
    files: &'a [(GatPath, Oid)],
    groups: Option<HashMap<&'a Oid, FileGroup>>,
}

struct FileGroup {
    first: usize,
    /// Cache hits can finish on a verification worker. A group can finish
    /// only after its first path was admitted, exactly once.
    pending: AtomicUsize,
}

impl<'a> TransferFiles<'a> {
    #[must_use]
    pub fn new(files: &'a [(GatPath, Oid)], progress: &gat_core::progress::ProgressHandle) -> Self {
        Self::with_credits(files, progress, |_| false)
    }

    pub(crate) fn with_credits(
        files: &'a [(GatPath, Oid)],
        progress: &gat_core::progress::ProgressHandle,
        credited: impl Fn(usize) -> bool,
    ) -> Self {
        let groups = progress.is_enabled().then(|| {
            let mut groups = HashMap::new();
            for (first, (_, oid)) in files.iter().enumerate() {
                let group = groups.entry(oid).or_insert_with(|| FileGroup {
                    first,
                    pending: AtomicUsize::new(0),
                });
                if !credited(first) {
                    *group.pending.get_mut() += 1;
                }
            }
            groups
        });
        Self { files, groups }
    }

    /// The first path for each object in input order, with the number of
    /// entries to credit when that object completes.
    pub fn distinct_objects(&self) -> impl Iterator<Item = (&'a GatPath, Oid, u64)> {
        let mut seen = HashSet::new();
        self.files
            .iter()
            .enumerate()
            .filter_map(move |(i, (path, oid))| {
                let count = match &self.groups {
                    Some(groups) => {
                        let group = &groups[oid];
                        (i == group.first).then(|| group.pending.load(Ordering::Relaxed) as u64)
                    }
                    None => seen.insert(oid).then_some(1),
                }?;
                Some((path, *oid, count))
            })
    }

    pub(super) fn credit(&self, oid: &Oid) {
        if let Some(groups) = &self.groups {
            groups[oid].pending.store(0, Ordering::Relaxed);
        }
    }

    /// Only a stopped transfer needs the original per-path breakdown.
    pub(crate) fn credits(&self) -> impl Iterator<Item = bool> {
        self.groups.iter().flat_map(|groups| {
            self.files
                .iter()
                .map(|(_, oid)| groups[oid].pending.load(Ordering::Relaxed) == 0)
        })
    }
}
