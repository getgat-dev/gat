//! What a sync run changed, and what kept it from finishing.

use super::progress::PathDisposition;
use super::{PublishKind, Unresolved};
use crate::gitignore;
use gat_core::lexical_path::GatPath;
use gat_core::oid::Oid;

pub use gat_io::WorktreeObstruction as Obstruction;

/// Summary of what a sync run did, or would do under `--dry-run`.
#[derive(Debug, Clone, Default)]
pub struct SyncOutcome {
    /// Distinct cache objects reconstructed from verified working files.
    pub recovered: usize,
    pub materialized: usize,
    pub replaced: usize,
    /// Managed paths removed by unlinking a file or committing the removal
    /// of its stale materialized-state row when the file was already gone.
    pub removed: usize,
    /// How many already-correct managed files were (or, under
    /// `--dry-run`, would be) recreated by `--rematerialize`. Distinct
    /// from `replaced`: the desired content/OID never changed here, only
    /// the on-disk representation (copy/reflink/hardlink/symlink).
    pub rematerialized: usize,
    pub conflicts: Vec<GatPath>,
    /// Desired paths left unpublished, in path order, because something gat
    /// does not manage is in the way. Unlike `conflicts`, `--force` cannot
    /// resolve these.
    pub obstructed: Vec<(GatPath, Obstruction)>,
    pub missing: Vec<(GatPath, Oid)>,
    /// Paths where the working file diverged *and* the cache object gat
    /// would have replaced it with is itself corrupted -- not fixable by
    /// `--force` (which would just write back the same bad bytes); needs
    /// `gat sync --repair`.
    pub corrupted: Vec<(GatPath, Oid)>,
    pub dry_run: bool,
    /// How reconciling the managed `.gitignore` block with `gat.lock` went
    /// (or, under `--dry-run`, would go); `None` where
    /// `git.manage_gitignore` is off. The block covers the entire lock under
    /// the current configuration, independent of selection or unresolved paths.
    pub gitignore: Option<gitignore::GitIgnoreStatus>,
}

#[cfg(test)]
impl SyncOutcome {
    #[must_use]
    pub fn did_nothing(&self) -> bool {
        self.recovered == 0
            && self.materialized == 0
            && self.replaced == 0
            && self.removed == 0
            && self.rematerialized == 0
            && self.is_clean()
    }
}

impl SyncOutcome {
    #[must_use]
    pub const fn is_clean(&self) -> bool {
        self.conflicts.is_empty()
            && self.obstructed.is_empty()
            && self.missing.is_empty()
            && self.corrupted.is_empty()
    }

    pub(super) fn record_unresolved(&mut self, unresolved: Unresolved) -> PathDisposition {
        match unresolved {
            Unresolved::MissingObject { path, oid } => {
                self.missing.push((path, oid));
                PathDisposition::Missing
            }
            Unresolved::Corrupted { path, oid } => {
                self.corrupted.push((path, oid));
                PathDisposition::Corrupted
            }
            Unresolved::Conflict(path) => {
                self.conflicts.push(path);
                PathDisposition::Complete
            }
        }
    }

    pub(super) const fn record_publication(&mut self, kind: PublishKind) {
        match kind {
            PublishKind::Materialize => self.materialized += 1,
            PublishKind::Replace => self.replaced += 1,
            PublishKind::Rematerialize => self.rematerialized += 1,
        }
    }

    /// Record a publication that stays blocked once nothing more can clear it.
    pub(super) fn record_obstruction(&mut self, path: &GatPath, obstruction: Obstruction) {
        self.obstructed.push((path.clone(), obstruction));
    }

    /// Deferred publications, local retries and preview replays can all
    /// report earlier paths after the ordered pass has advanced.
    pub(super) fn sort_unresolved(&mut self) {
        self.missing.sort_unstable();
        self.corrupted.sort_unstable();
        self.conflicts.sort_unstable();
        self.obstructed
            .sort_unstable_by(|(left, _), (right, _)| left.cmp(right));
    }
}
