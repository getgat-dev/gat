//! Compare decoded Git and indexed rows for `gat status` and `gat diff`.
//!
//! The I/O layer validates the snapshots and chooses the read strategy.
//! Row classification and ordering live in the lock domain.

use crate::repository::Repository;
use gat_core::git::GitRevisionSpec;
pub use gat_core::lock::{ChangedRow, RowChange, Unchanged};
use gat_core::progress::{ProgressOperation, ProgressSpec, with_progress};
use gat_core::selection::Selection;
use gat_io::{
    GitReader, LockSnapshot, LockSnapshotError, ObservedDesired, SnapshotComparisonError,
};

/// Semantic stage at which a repository comparison failed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CompareErrorKind {
    Repository,
    GitIndex,
    UnmergedIndex,
    Revision(GitRevisionSpec),
    GitObject,
    InvalidSnapshot {
        label: String,
    },
    /// `gat.lock` changed under the comparison.
    Changed,
}

/// The row-comparison engine's application-facing error surface.
///
/// Physical Git, lock, and state-store errors remain available through the
/// technical source chain without exposing their paths or implementation
/// variants to command orchestration or root presentation.
#[derive(Debug)]
pub struct CompareError {
    kind: CompareErrorKind,
    source: Box<dyn std::error::Error + Send + Sync>,
}

impl CompareError {
    fn new(kind: CompareErrorKind, source: impl std::error::Error + Send + Sync + 'static) -> Self {
        Self {
            kind,
            source: Box::new(source),
        }
    }

    #[must_use]
    pub const fn kind(&self) -> &CompareErrorKind {
        &self.kind
    }
}

impl std::fmt::Display for CompareError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let stage = match self.kind {
            CompareErrorKind::Repository => "open the Git repository",
            CompareErrorKind::GitIndex => "read the Git index",
            CompareErrorKind::UnmergedIndex => "compare an unmerged gat.lock",
            CompareErrorKind::Revision(_) => "resolve a Git revision",
            CompareErrorKind::GitObject => "read a persisted gat.lock from Git",
            CompareErrorKind::InvalidSnapshot { .. } => "validate a persisted gat.lock",
            CompareErrorKind::Changed => "compare a changing gat.lock",
        };
        write!(formatter, "could not {stage}")
    }
}

impl std::error::Error for CompareError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&*self.source)
    }
}

impl From<LockSnapshotError> for CompareError {
    fn from(source: LockSnapshotError) -> Self {
        let kind = match &source {
            LockSnapshotError::Index(_) => CompareErrorKind::GitIndex,
            LockSnapshotError::UnmergedIndex { .. } => CompareErrorKind::UnmergedIndex,
            LockSnapshotError::Revision { revision, .. } => {
                CompareErrorKind::Revision(revision.clone())
            }
            LockSnapshotError::Object { .. } => CompareErrorKind::GitObject,
            LockSnapshotError::Invalid { label, .. } => CompareErrorKind::InvalidSnapshot {
                label: label.clone(),
            },
        };
        Self::new(kind, source)
    }
}

pub type Result<T> = std::result::Result<T, CompareError>;

/// One observed local generation for selection, ownership, cache location and
/// rows. Observing and comparing it takes no lock and writes nothing.
pub struct CurrentComparison<'repo> {
    repo: &'repo Repository,
    config: gat_core::config::Config,
    current: ObservedDesired,
}

impl CurrentComparison<'_> {
    #[must_use]
    pub const fn config(&self) -> &gat_core::config::Config {
        &self.config
    }

    /// Presence-only cache inspection, which neither opens the cache proof
    /// database nor verifies contents.
    #[must_use]
    pub fn cache_presence(&self) -> crate::CachePresenceChecker {
        self.repo.resolved_cache_root_from(&self.config).presence()
    }

    /// Compares the staged desired snapshot with the current state.
    pub fn staged_with_current(
        &self,
        selection: &Selection,
        unchanged: Unchanged,
    ) -> Result<Vec<ChangedRow>> {
        let reader = open_git(self.repo)?;
        self.compare(&reader.staged_lock_snapshot()?, selection, unchanged)
    }

    /// Compares a persisted desired snapshot with the current state.
    pub fn revision_with_current(
        &self,
        from: &GitRevisionSpec,
        selection: &Selection,
        unchanged: Unchanged,
    ) -> Result<Vec<ChangedRow>> {
        let reader = open_git(self.repo)?;
        self.compare(&reader.lock_snapshot_at(from)?, selection, unchanged)
    }

    /// The mirror only saves reading the lock. If it cannot be read, or was
    /// rewritten meanwhile, the same generation must come from the lock.
    fn compare(
        &self,
        snapshot: &LockSnapshot,
        selection: &Selection,
        unchanged: Unchanged,
    ) -> Result<Vec<ChangedRow>> {
        match snapshot.compare_with_current(&self.current, selection, unchanged) {
            Ok(rows) if self.current.is_intact() => return Ok(rows),
            Err(SnapshotComparisonError::Snapshot(source)) => return Err(source.into()),
            Ok(_) | Err(SnapshotComparisonError::Mirror(_)) => {}
        }
        let changed =
            || CompareError::new(CompareErrorKind::Changed, crate::StaleDesiredRevisionError);
        let live = ObservedDesired::read(self.repo.layout())
            .map_err(|source| CompareError::new(CompareErrorKind::Changed, source))?;
        if live.identity() != self.current.identity() {
            return Err(changed());
        }
        snapshot
            .compare_with_current(&live, selection, unchanged)
            .map_err(|error| match error {
                SnapshotComparisonError::Snapshot(source) => source.into(),
                SnapshotComparisonError::Mirror(_) => changed(),
            })
    }
}

impl Repository {
    /// Observe a local generation before resolving selection or ownership.
    pub fn compare_current(
        &self,
        progress: &dyn gat_core::progress::ProgressReporter,
    ) -> std::result::Result<CurrentComparison<'_>, crate::RepoSnapshotError> {
        let (config, current) = with_progress(
            progress,
            ProgressSpec::indeterminate(ProgressOperation::LoadingState),
            |_| {
                crate::observation::observe(self, |_| {
                    ObservedDesired::observe(self.layout())
                        .map_err(|error| crate::DesiredRevisionError::from(error).into())
                })
            },
        )?;
        Ok(CurrentComparison {
            repo: self,
            config,
            current,
        })
    }

    /// Compares two persisted desired snapshots.
    pub fn compare_revisions(
        &self,
        from: &GitRevisionSpec,
        to: &GitRevisionSpec,
        selection: &Selection,
        unchanged: Unchanged,
    ) -> Result<Vec<ChangedRow>> {
        let reader = open_git(self)?;
        if from == to {
            // Resolve a moving ref only once, even when it names both sides.
            let snapshot = reader.lock_snapshot_at(from)?;
            return Ok(snapshot.compare_to(&snapshot, selection, unchanged)?);
        }
        let (before, after) = reader.lock_snapshots_at(from, to)?;
        Ok(before.compare_to(&after, selection, unchanged)?)
    }
}

fn open_git(repo: &Repository) -> Result<GitReader> {
    GitReader::open(repo.layout())
        .map_err(|source| CompareError::new(CompareErrorKind::Repository, source))
}

#[cfg(test)]
mod tests {
    use super::*;
    use gat_core::lexical_path::{GatPath, GatSubpath};
    use gat_core::lock::{Entry, Lock, LockShardId, LockShardLevels};
    use gat_core::oid::Oid;
    use gat_io::{LockSnapshot, StateStore};
    use std::error::Error as _;

    fn compare_snapshots(
        from: &LockSnapshot,
        to: &LockSnapshot,
        selection: &Selection,
        unchanged: Unchanged,
    ) -> Result<Vec<ChangedRow>> {
        Ok(from.compare_to(to, selection, unchanged)?)
    }

    fn compare_snapshot_with_current(
        from: &LockSnapshot,
        current: &ObservedDesired,
        selection: &Selection,
        unchanged: Unchanged,
    ) -> Result<Vec<ChangedRow>> {
        from.compare_with_current(current, selection, unchanged)
            .map_err(|error| match error {
                SnapshotComparisonError::Snapshot(source) => source.into(),
                SnapshotComparisonError::Mirror(source) => panic!("mirror failed: {source}"),
            })
    }

    /// Refresh the mirror, as a writing command does, and compare through it.
    fn mirrored(layout: &gat_io::RepositoryLayout) -> ObservedDesired {
        drop(gat_io::PinnedDesired::open(layout).unwrap());
        ObservedDesired::from_mirror(layout).expect("the mirror describes the live lock")
    }

    fn gp(path: &str) -> GatPath {
        GatPath::parse_canonical(path).unwrap()
    }

    fn layout(root: &std::path::Path) -> gat_io::RepositoryLayout {
        gat_io::RepositoryLayout::at(root.to_path_buf())
    }

    fn scoped_selection(path: &std::path::Path) -> Selection {
        Selection::from_scope_patterns(GatSubpath::normalize(path).unwrap(), Vec::new(), Vec::new())
    }

    fn oid(token: &str) -> Oid {
        Oid::from_bytes(*blake3::hash(token.as_bytes()).as_bytes())
    }

    fn entry(path: &str, token: &str) -> Entry {
        Entry {
            path: gp(path),
            oid: oid(token),
        }
    }

    fn comparison_lock() -> Lock {
        Lock {
            entries: (0..12)
                .map(|i| {
                    let path = format!("data/f{i:03}.bin");
                    entry(&path, &path)
                })
                .collect(),
        }
    }

    fn two_shard_lock(first: &str) -> Lock {
        Lock {
            entries: vec![
                // Both numbered paths belong to 00.tsv.
                entry("file-0000344.bin", first),
                entry("file-0000388.bin", "unchanged"),
                entry("outside\t.bin", "other shard"),
            ],
        }
    }

    fn stage_lock(root: &std::path::Path, lock: &Lock, levels: LockShardLevels) -> LockSnapshot {
        let layout = layout(root);
        gat_io::lock_test_support::write_lock_externally(&layout, lock, levels).unwrap();
        crate::test_harness::git(root, &["add", "-A"]);
        let staged = GitReader::open(&layout)
            .unwrap()
            .staged_lock_snapshot()
            .unwrap();
        assert_eq!(staged.shard_levels(), levels);
        staged
    }

    const fn is_change(row: &ChangedRow) -> bool {
        !matches!(row.change, RowChange::Unchanged { .. })
    }

    #[test]
    fn revision_failure_exposes_only_semantic_context_and_retains_technical_source() {
        let tmp = crate::test_harness::test_repo();
        let repo = crate::test_harness::repository(tmp.path());
        let revision = GitRevisionSpec::from("revision-that-does-not-exist");

        let err = repo
            .compare_revisions(
                &revision,
                &GitRevisionSpec::from("HEAD"),
                &Selection::root(),
                Unchanged::Drop,
            )
            .unwrap_err();

        assert_eq!(
            err.kind(),
            &CompareErrorKind::Revision(revision),
            "callers should receive the unresolved semantic revision, not Git paths or errors"
        );
        assert!(
            err.source().is_some(),
            "the low-level Git failure must remain in the technical source chain"
        );
    }

    #[test]
    fn flat_revision_comparison_opens_git_once_and_reads_each_blob_once() {
        use crate::test_harness::{commit_all, test_repo};

        let tmp = test_repo();
        let repo = crate::test_harness::repository(tmp.path());
        let commit = |lock: &Lock, message| {
            gat_io::lock_test_support::write_lock_externally(
                repo.layout(),
                lock,
                LockShardLevels::FLAT,
            )
            .unwrap();
            commit_all(tmp.path(), message);
        };
        let mut lock = comparison_lock();
        commit(&lock, "first lock");
        lock.entries[0].oid = oid("changed");
        commit(&lock, "second lock");

        let opens = gat_io::git_test_support::repository_opens();
        let reads = gat_io::git_lock_snapshot_test_support::shard_blob_reads();
        let rows = repo
            .compare_revisions(
                &GitRevisionSpec::from("HEAD~1"),
                &GitRevisionSpec::from("HEAD"),
                &Selection::root(),
                Unchanged::Drop,
            )
            .unwrap();

        assert_eq!(
            rows,
            [ChangedRow {
                path: gp("data/f000.bin"),
                change: RowChange::Modified {
                    oid: oid("changed")
                },
            }]
        );
        assert_eq!(gat_io::git_test_support::repository_opens() - opens, 1);
        assert_eq!(
            gat_io::git_lock_snapshot_test_support::shard_blob_reads() - reads,
            2
        );
    }

    #[test]
    fn unchanged_current_rows_borrow_their_paths_across_layouts() {
        use gat_core::lock::test_probes;

        let tmp = crate::test_harness::test_repo();
        let layout = layout(tmp.path());
        let lock = two_shard_lock("same");
        let depths = [LockShardLevels::FLAT, LockShardLevels::new(1).unwrap()];
        for from in depths {
            let snapshot = stage_lock(tmp.path(), &lock, from);
            for to in depths {
                gat_io::StateStore::publish_repository_for_test(&layout, &lock, to).unwrap();
                let current = mirrored(&layout);
                let before = test_probes::owned_entries();
                let diff = compare_snapshot_with_current(
                    &snapshot,
                    &current,
                    &Selection::root(),
                    Unchanged::Drop,
                )
                .unwrap();
                assert!(diff.is_empty());
                assert_eq!(test_probes::owned_entries() - before, 0);
            }
        }
    }

    #[test]
    fn diff_only_materializes_reported_paths_across_lock_shapes() {
        use gat_core::lock::test_probes;

        let tmp = crate::test_harness::test_repo();
        let stage = |depth, token| {
            stage_lock(
                tmp.path(),
                &two_shard_lock(token),
                LockShardLevels::new(depth).unwrap(),
            )
        };
        let flat = stage(0, "before");
        let left = stage(1, "before");
        let right = stage(1, "after");
        assert_eq!(left.shards().len(), 2);
        let diff = |from: &LockSnapshot, to: &LockSnapshot, selection: &Selection| {
            let before = test_probes::owned_entries();
            let rows = compare_snapshots(from, to, selection, Unchanged::Drop).unwrap();
            assert_eq!(test_probes::owned_entries() - before, rows.len());
            rows
        };
        let all = Selection::root();
        let unchanged = scoped_selection(std::path::Path::new("file-0000388.bin"));
        assert!(diff(&flat, &left, &all).is_empty());
        assert!(diff(&left, &right, &unchanged).is_empty());
        for (from, to, token) in [
            (&left, &right, "after"),
            (&flat, &right, "after"),
            (&right, &flat, "before"),
        ] {
            assert_eq!(
                diff(from, to, &all),
                [ChangedRow {
                    path: gp("file-0000344.bin"),
                    change: RowChange::Modified { oid: oid(token) }
                }]
            );
        }
    }

    #[test]
    fn identical_snapshots_are_validated_once_before_skipping_shared_blobs() {
        let tmp = crate::test_harness::test_repo();
        let lock = Lock {
            entries: vec![
                entry("data/a", "a"),
                entry("data/b", "b"),
                entry("other", "c"),
            ],
        };
        for levels in [LockShardLevels::FLAT, LockShardLevels::new(1).unwrap()] {
            let snapshot = stage_lock(tmp.path(), &lock, levels);
            let reads = gat_io::git_lock_snapshot_test_support::shard_blob_reads;
            let before = reads();
            let missing = scoped_selection(std::path::Path::new("absent"));
            assert!(
                compare_snapshots(&snapshot, &snapshot, &missing, Unchanged::Drop)
                    .unwrap()
                    .is_empty()
            );
            assert_eq!(reads() - before, snapshot.shards().len());
            for scope in ["data", "data/a", "absent"] {
                let selection = scoped_selection(std::path::Path::new(scope));
                let before = gat_io::git_lock_snapshot_test_support::shard_blob_reads();
                assert!(
                    compare_snapshots(&snapshot, &snapshot, &selection, Unchanged::Drop)
                        .unwrap()
                        .is_empty()
                );
                assert_eq!(
                    gat_io::git_lock_snapshot_test_support::shard_blob_reads(),
                    before
                );
                let expected: Vec<_> = lock
                    .entries
                    .iter()
                    .filter(|entry| selection.matches(&entry.path))
                    .map(|entry| ChangedRow {
                        path: entry.path.clone(),
                        change: RowChange::Unchanged { oid: entry.oid },
                    })
                    .collect();
                assert_eq!(
                    compare_snapshots(&snapshot, &snapshot, &selection, Unchanged::Keep).unwrap(),
                    expected
                );
                assert_eq!(
                    gat_io::git_lock_snapshot_test_support::shard_blob_reads() - before,
                    snapshot.shards().len(),
                    "keep mode reads each identical shard once"
                );
            }
        }
    }

    #[test]
    fn current_diff_reads_only_changed_shards_from_a_current_mirror() {
        use gat_io::state_test_support::{shard_identities_call_counts, snapshot};

        let tmp = crate::test_harness::test_repo();
        let repo = crate::test_harness::repository(tmp.path());
        let levels = LockShardLevels::new(1).unwrap();
        let staged = stage_lock(tmp.path(), &two_shard_lock("before"), levels);
        assert_eq!(staged.shards().len(), 2);
        StateStore::publish_repository_for_test(repo.layout(), &two_shard_lock("after"), levels)
            .unwrap();
        let current = repo
            .compare_current(&gat_core::progress::NoopProgress)
            .unwrap();

        let catalog_reads = shard_identities_call_counts();
        let before = snapshot();
        let diff = current
            .staged_with_current(&Selection::root(), Unchanged::Drop)
            .unwrap();
        let after = snapshot();
        assert_eq!(
            diff,
            [ChangedRow {
                path: gp("file-0000344.bin"),
                change: RowChange::Modified { oid: oid("after") },
            }]
        );
        assert_eq!(shard_identities_call_counts(), catalog_reads);
        assert_eq!(
            (
                after.row_queries - before.row_queries,
                after.shard_queries - before.shard_queries,
                after.candidate_rows - before.candidate_rows
            ),
            (0, 1, 2)
        );
    }

    #[test]
    fn a_large_file_can_supply_only_the_exact_observed_rows() {
        check_observed_rows(LockShardLevels::new(1).unwrap(), Unchanged::Drop);
        check_observed_rows(LockShardLevels::FLAT, Unchanged::Drop);
        check_observed_rows(LockShardLevels::FLAT, Unchanged::Keep);
    }

    fn check_observed_rows(levels: LockShardLevels, unchanged: Unchanged) {
        let tmp = crate::test_harness::test_repo();
        let root = tmp.path();
        let layout = layout(root);
        let id = LockShardId::for_path(&gp("file-0000344.bin"), levels);
        let mut lock = Lock {
            entries: (0..)
                .map(|n| gp(&format!("file-{n:07}.bin")))
                .filter(|path| LockShardId::for_path(path, levels) == id)
                .take(128)
                .map(|path| Entry {
                    path,
                    oid: oid("before"),
                })
                .collect(),
        };
        let staged = stage_lock(root, &lock, levels);
        let path = root.join(id.to_string());
        let old = std::fs::read(&path).unwrap();
        lock.entries[0].oid = oid("after");
        StateStore::publish_repository_for_test(&layout, &lock, levels).unwrap();
        let pinned = mirrored(&layout);
        let compare = || {
            let queries = || {
                let counters = gat_io::state_test_support::snapshot();
                counters.shard_queries + counters.row_queries
            };
            let before = queries();
            let rows =
                compare_snapshot_with_current(&staged, &pinned, &Selection::root(), unchanged)
                    .unwrap();
            let expected = match unchanged {
                Unchanged::Keep => lock.entries.len(),
                Unchanged::Drop => 1,
            };
            assert_eq!(rows.len(), expected);
            assert_eq!(
                rows[0],
                ChangedRow {
                    path: lock.entries[0].path.clone(),
                    change: RowChange::Modified { oid: oid("after") },
                }
            );
            assert!(rows[1..].iter().all(|row| !is_change(row)));
            queries() - before
        };
        assert_eq!(compare(), 0);

        if unchanged == Unchanged::Keep {
            let scope = scoped_selection(std::path::Path::new(lock.entries[0].path.as_str()));
            let before = gat_io::state_test_support::snapshot();
            let rows = compare_snapshot_with_current(&staged, &pinned, &scope, unchanged).unwrap();
            assert_eq!(rows.len(), 1);
            assert!(is_change(&rows[0]));
            assert_eq!(
                gat_io::state_test_support::snapshot().candidate_rows - before.candidate_rows,
                1
            );
        }

        // Even a same-size rewrite with the original timestamp must fall
        // back to the pinned rows. So must an unavailable checkout file.
        let metadata = std::fs::metadata(&path).unwrap();
        std::fs::write(&path, old).unwrap();
        std::fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(metadata.modified().unwrap())
            .unwrap();
        let replaced = std::fs::metadata(&path).unwrap();
        assert_eq!(replaced.len(), metadata.len());
        assert_eq!(replaced.modified().unwrap(), metadata.modified().unwrap());
        assert_eq!(compare(), 1);
        std::fs::remove_file(&path).unwrap();
        assert_eq!(compare(), 1);
    }

    /// The mirror is a shortcut: both sources give the same answer to every
    /// comparison.
    #[test]
    fn the_mirror_and_the_lock_compare_alike() {
        let tmp = crate::test_harness::test_repo();
        let layout = layout(tmp.path());
        let depths = [LockShardLevels::FLAT, LockShardLevels::new(1).unwrap()];
        let mut lock = comparison_lock();
        let staged = depths.map(|levels| stage_lock(tmp.path(), &lock, levels));
        lock.entries.remove(0);
        lock.entries[3].oid = oid("edited");
        lock.entries.push(entry("z.bin", "added"));
        for levels in depths {
            StateStore::publish_repository_for_test(&layout, &lock, levels).unwrap();
            let mirror = mirrored(&layout);
            let live = ObservedDesired::read(&layout).unwrap();
            assert_eq!(mirror.identity(), live.identity());
            for (from, selection, unchanged) in staged
                .iter()
                .flat_map(|from| ["", "data", "z.bin", "missing"].map(|scope| (from, scope)))
                .flat_map(|(from, scope)| {
                    [Unchanged::Keep, Unchanged::Drop].map(|mode| (from, scope, mode))
                })
            {
                let selection = scoped_selection(std::path::Path::new(selection));
                assert_eq!(
                    compare_snapshot_with_current(from, &mirror, &selection, unchanged).unwrap(),
                    compare_snapshot_with_current(from, &live, &selection, unchanged).unwrap(),
                );
            }
        }
    }

    /// Counts reads of the live lock files, on any thread.
    fn count_lock_reads(
        root: &std::path::Path,
        shards: &[gat_io::SnapshotShard],
    ) -> (
        std::sync::Arc<std::sync::atomic::AtomicUsize>,
        Vec<gat_io::lock_race_test_hooks::HookGuard>,
    ) {
        let reads = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let hooks = shards
            .iter()
            .map(|shard| {
                let reads = std::sync::Arc::clone(&reads);
                gat_io::lock_race_test_hooks::install(root.join(shard.id.to_string()), move |_| {
                    reads.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                })
            })
            .collect();
        (reads, hooks)
    }

    #[test]
    fn a_current_mirror_costs_no_lock_read_and_a_stale_one_a_single_pass() {
        let tmp = crate::test_harness::test_repo();
        let repo = crate::test_harness::repository(tmp.path());
        let levels = LockShardLevels::new(1).unwrap();
        let staged = stage_lock(tmp.path(), &two_shard_lock("before"), levels);
        drop(gat_io::PinnedDesired::open(repo.layout()).unwrap());
        let (reads, _hooks) = count_lock_reads(tmp.path(), staged.shards());
        let changes = || {
            repo.compare_current(&gat_core::progress::NoopProgress)
                .unwrap()
                .staged_with_current(&Selection::root(), Unchanged::Drop)
                .unwrap()
                .len()
        };
        assert_eq!(changes(), 0);
        assert_eq!(reads.load(std::sync::atomic::Ordering::Relaxed), 0);

        gat_io::lock_test_support::write_lock_externally(
            repo.layout(),
            &two_shard_lock("after"),
            levels,
        )
        .unwrap();
        reads.store(0, std::sync::atomic::Ordering::Relaxed);
        assert_eq!(changes(), 1);
        assert_eq!(reads.load(std::sync::atomic::Ordering::Relaxed), 2);
    }

    /// The rows of a mirror that another command rewrites never count. The
    /// lock replaces them, unless it no longer holds the same generation.
    #[test]
    fn a_mirror_rewritten_during_a_comparison_is_not_trusted() {
        let tmp = crate::test_harness::test_repo();
        let repo = crate::test_harness::repository(tmp.path());
        let levels = LockShardLevels::new(1).unwrap();
        let staged = stage_lock(tmp.path(), &two_shard_lock("before"), levels);
        let after = two_shard_lock("after");
        StateStore::publish_repository_for_test(repo.layout(), &after, levels).unwrap();
        let observe = || {
            repo.compare_current(&gat_core::progress::NoopProgress)
                .unwrap()
        };
        let compare = |current: &CurrentComparison<'_>| {
            current.compare(&staged, &Selection::root(), Unchanged::Drop)
        };
        let expected = compare(&observe()).unwrap();

        // Same lock, but every row of the mirror is gone. Windows does not
        // delete a database that is open.
        if cfg!(unix) {
            let current = observe();
            crate::test_support::reset_state_database(&repo);
            assert_eq!(compare(&current).unwrap(), expected);
        }

        drop(gat_io::PinnedDesired::open(repo.layout()).unwrap());
        let current = observe();
        StateStore::publish_repository_for_test(repo.layout(), &two_shard_lock("later"), levels)
            .unwrap();
        assert_eq!(
            compare(&current).unwrap_err().kind(),
            &CompareErrorKind::Changed
        );
    }

    #[test]
    fn current_diff_includes_one_sided_shards_in_path_order() {
        let tmp = crate::test_harness::test_repo();
        let repo = crate::test_harness::repository(tmp.path());
        let levels = LockShardLevels::new(1).unwrap();
        let before = Lock {
            entries: vec![entry("z", "removed")],
        };
        let after = Lock {
            entries: vec![entry("a", "added")],
        };
        let staged = stage_lock(tmp.path(), &before, levels);
        assert_ne!(
            staged.shards()[0].id,
            LockShardId::for_path(&gp("a"), levels)
        );
        gat_io::lock_test_support::write_lock_externally(repo.layout(), &after, levels).unwrap();
        let current = mirrored(repo.layout());
        let diff =
            compare_snapshot_with_current(&staged, &current, &Selection::root(), Unchanged::Drop)
                .unwrap();
        assert_eq!(
            diff,
            [
                ChangedRow {
                    path: gp("a"),
                    change: RowChange::Added { oid: oid("added") }
                },
                ChangedRow {
                    path: gp("z"),
                    change: RowChange::Removed
                },
            ]
        );
    }

    #[test]
    fn dense_current_diffs_match_across_batches_and_scopes() {
        let tmp = crate::test_harness::test_repo();
        let levels = LockShardLevels::new(2).unwrap();
        let make = |range: std::ops::Range<usize>, token| Lock {
            entries: range
                .map(|i| entry(&format!("dir/{i:03}"), token))
                .collect(),
        };
        let from = stage_lock(tmp.path(), &make(0..64, "before"), levels);
        assert!(from.shards().len() > 32);
        let layout = layout(tmp.path());
        gat_io::lock_test_support::write_lock_externally(&layout, &make(1..65, "after"), levels)
            .unwrap();
        let current = mirrored(&layout);
        let compare = |selection: &Selection| {
            compare_snapshot_with_current(&from, &current, selection, Unchanged::Drop).unwrap()
        };
        let expected = compare(&Selection::root());
        assert_eq!(expected.len(), 65);
        assert_eq!(expected[0].change, RowChange::Removed);
        assert_eq!(expected[64].change, RowChange::Added { oid: oid("after") });
        assert!(
            expected[1..64]
                .iter()
                .all(|row| row.change == RowChange::Modified { oid: oid("after") })
        );
        assert_eq!(compare(&Selection::root()), expected);
        assert_eq!(
            compare(&scoped_selection(std::path::Path::new("dir"))),
            expected
        );
        assert_eq!(
            compare(&scoped_selection(std::path::Path::new("dir/012"))),
            expected[12..13]
        );
        assert!(compare(&scoped_selection(std::path::Path::new("missing"))).is_empty());
    }

    #[test]
    fn scoped_diff_keeps_additions_when_the_git_shard_has_no_selected_rows() {
        let tmp = crate::test_harness::test_repo();
        let levels = LockShardLevels::new(1).unwrap();
        let old = entry("file-0000344.bin", "content");
        let new = entry("file-0000388.bin", "content");
        assert_eq!(
            LockShardId::for_path(&old.path, levels),
            LockShardId::for_path(&new.path, levels)
        );
        let from = stage_lock(tmp.path(), &Lock { entries: vec![old] }, levels);
        let layout = layout(tmp.path());
        let selection = scoped_selection(std::path::Path::new(new.path.as_str()));
        let after = Lock { entries: vec![new] };
        gat_io::lock_test_support::write_lock_externally(&layout, &after, levels).unwrap();
        let current = mirrored(&layout);
        let rows =
            compare_snapshot_with_current(&from, &current, &selection, Unchanged::Drop).unwrap();
        assert_eq!(
            rows,
            [ChangedRow {
                path: gp("file-0000388.bin"),
                change: RowChange::Added {
                    oid: oid("content")
                },
            }]
        );
    }

    #[test]
    fn scoped_diff_reports_removals_when_every_current_shard_matches() {
        let tmp = crate::test_harness::test_repo();
        let levels = LockShardLevels::new(1).unwrap();
        let mut before = two_shard_lock("same");
        let from = stage_lock(tmp.path(), &before, levels);
        assert_eq!(from.shards().len(), 2);
        let gone = before.entries.pop().unwrap();
        let layout = layout(tmp.path());
        gat_io::lock_test_support::write_lock_externally(&layout, &before, levels).unwrap();
        let current = mirrored(&layout);
        let compare = |path| {
            compare_snapshot_with_current(
                &from,
                &current,
                &scoped_selection(std::path::Path::new(path)),
                Unchanged::Drop,
            )
            .unwrap()
        };
        assert!(compare("file-0000344.bin").is_empty());
        assert_eq!(
            compare(gone.path.as_str()),
            [ChangedRow {
                path: gone.path,
                change: RowChange::Removed
            }]
        );
    }

    #[test]
    fn sharded_comparisons_use_the_index_that_matches_the_selection() {
        let tmp = crate::test_harness::test_repo();
        let repo = crate::test_harness::repository(tmp.path());
        let lock = comparison_lock();
        let staged = stage_lock(tmp.path(), &lock, LockShardLevels::new(2).unwrap());
        let current = mirrored(repo.layout());

        let include = |pattern| {
            Selection::from_scope_patterns(
                GatSubpath::Root,
                vec![gat_core::globs::GatGlobPattern::parse(pattern).unwrap()],
                Vec::new(),
            )
        };
        let compare = |selection: &Selection, unchanged| {
            let before = gat_io::state_test_support::snapshot();
            let matches =
                compare_snapshot_with_current(&staged, &current, selection, unchanged).unwrap();
            let after = gat_io::state_test_support::snapshot();
            (
                matches,
                (
                    after.row_queries - before.row_queries,
                    after.shard_queries - before.shard_queries,
                    after.candidate_rows - before.candidate_rows,
                ),
            )
        };

        // Count path queries, shard queries and candidate rows in that order.
        let (diff, work) = compare(&Selection::root(), Unchanged::Drop);
        assert!(diff.is_empty());
        assert_eq!(work, (0, 0, 0));

        let (all, work) = compare(&Selection::root(), Unchanged::Keep);
        assert_eq!(all.len(), lock.entries.len());
        assert_eq!(work, (1, 0, lock.entries.len()));

        // A scope and equivalent root-relative includes all seek a single
        // candidate. A leading wildcard requires filtering every row.
        let by_path = (1, 0, 1);
        for (selection, expected) in [
            (
                scoped_selection(std::path::Path::new("data/f000.bin")),
                by_path,
            ),
            (include("data/f000.*"), by_path),
            (include("data/f000.bin"), by_path),
            (include("**/f000.bin"), (1, 0, lock.entries.len())),
        ] {
            let (diff, work) = compare(&selection, Unchanged::Drop);
            assert!(diff.is_empty());
            assert_eq!(work, (0, 0, 0));
            let (matches, work) = compare(&selection, Unchanged::Keep);
            assert_eq!(matches.len(), 1);
            assert_eq!(matches[0].path.as_str(), "data/f000.bin");
            assert_eq!(work, expected);
        }
    }

    #[test]
    fn flat_comparison_reads_one_blob_and_one_current_path_cursor() {
        let tmp = crate::test_harness::test_repo();
        let repo = crate::test_harness::repository(tmp.path());
        let lock = comparison_lock();
        let staged = stage_lock(tmp.path(), &lock, LockShardLevels::FLAT);
        let current = mirrored(repo.layout());

        let blobs = gat_io::git_lock_snapshot_test_support::shard_blob_reads();
        let before = gat_io::state_test_support::snapshot();
        let rows =
            compare_snapshot_with_current(&staged, &current, &Selection::root(), Unchanged::Keep)
                .unwrap();

        assert_eq!(rows.len(), lock.entries.len());
        assert_eq!(
            gat_io::git_lock_snapshot_test_support::shard_blob_reads() - blobs,
            1
        );
        let after = gat_io::state_test_support::snapshot();
        assert_eq!(after.row_queries - before.row_queries, 1);
        assert_eq!(after.shard_queries - before.shard_queries, 0);
        assert_eq!(after.candidate_rows - before.candidate_rows, rows.len());
    }

    #[test]
    fn cross_shape_scoped_comparison_parses_the_flat_side_only_once() {
        let tmp = crate::test_harness::test_repo();
        let mut lock = Lock {
            entries: vec![entry("foo", "before"), entry("foo-sibling.bin", "other")],
        };
        let flat = stage_lock(tmp.path(), &lock, LockShardLevels::FLAT);
        lock.entries = vec![entry("foo", "after")];
        let sharded = stage_lock(tmp.path(), &lock, LockShardLevels::new(1).unwrap());
        assert_eq!(sharded.shards().len(), 1);

        let selection = scoped_selection(std::path::Path::new("foo"));
        let reads = gat_io::git_lock_snapshot_test_support::shard_blob_reads();
        let rows = compare_snapshots(&flat, &sharded, &selection, Unchanged::Drop).unwrap();
        assert_eq!(
            rows,
            [ChangedRow {
                path: gp("foo"),
                change: RowChange::Modified { oid: oid("after") },
            }]
        );
        assert_eq!(
            gat_io::git_lock_snapshot_test_support::shard_blob_reads() - reads,
            2
        );
    }

    #[test]
    fn scoped_flat_diffs_validate_beyond_the_selected_range_on_both_sides() {
        let tmp = crate::test_harness::test_repo();
        let lock = Lock {
            entries: vec![entry("a", "kept")],
        };
        let valid = stage_lock(tmp.path(), &lock, LockShardLevels::FLAT);
        let scope = scoped_selection(std::path::Path::new("a"));
        let malformed = format!("{}{}\tz//bad\n", lock, oid("bad"));
        std::fs::write(tmp.path().join("gat.lock"), malformed).unwrap();
        crate::test_harness::git(tmp.path(), &["add", "-A"]);
        let staged = GitReader::open(&layout(tmp.path()))
            .unwrap()
            .staged_lock_snapshot()
            .unwrap();
        for policy in [Unchanged::Drop, Unchanged::Keep] {
            for (from, to) in [(&valid, &staged), (&staged, &valid), (&staged, &staged)] {
                let error = compare_snapshots(from, to, &scope, policy).unwrap_err();
                assert!(matches!(
                    error.kind(),
                    CompareErrorKind::InvalidSnapshot { .. }
                ));
            }
        }
    }

    #[test]
    fn comparison_cannot_filter_out_a_misplaced_row() {
        let tmp = crate::test_harness::test_repo();
        let levels = LockShardLevels::new(1).unwrap();
        let mut lock = Lock {
            entries: vec![entry("a.bin", "a")],
        };
        let previous = stage_lock(tmp.path(), &lock, levels);
        let id = previous.shards()[0].id;
        let layout = layout(tmp.path());
        let pinned = mirrored(&layout);

        let other = entry("z.bin", "z");
        assert_ne!(id, LockShardId::for_path(&other.path, levels));
        lock.entries.push(other);
        std::fs::write(tmp.path().join(id.to_string()), lock.to_string()).unwrap();
        crate::test_harness::git(tmp.path(), &["add", "-A"]);
        let staged = GitReader::open(&layout)
            .unwrap()
            .staged_lock_snapshot()
            .unwrap();
        let scope = scoped_selection(std::path::Path::new("a.bin"));
        for result in [
            compare_snapshots(&previous, &staged, &scope, Unchanged::Drop),
            compare_snapshots(&staged, &previous, &scope, Unchanged::Drop),
            compare_snapshot_with_current(&staged, &pinned, &scope, Unchanged::Keep),
            compare_snapshot_with_current(&staged, &pinned, &scope, Unchanged::Drop),
        ] {
            assert!(matches!(
                result.unwrap_err().kind(),
                CompareErrorKind::InvalidSnapshot { .. }
            ));
        }
    }

    // Write each file separately so the normal writer cannot reject the
    // invalid logical lock before the reader sees it.
    fn write_single_entry_shard(root: &std::path::Path, levels: LockShardLevels, row: Entry) {
        let id = LockShardId::for_path(&row.path, levels);
        let lock = Lock { entries: vec![row] };
        std::fs::write(root.join(id.to_string()), lock.to_string()).unwrap();
    }

    fn conflicting_revision(
        root: &std::path::Path,
        levels: LockShardLevels,
    ) -> (LockSnapshot, [Entry; 3]) {
        std::fs::create_dir(root.join("gat.lock")).unwrap();
        let rows = [
            entry("file-0000344.bin", "parent"),
            entry("file-0000344.bin/part", "child"),
            entry("other", "same"),
        ];
        for row in &rows {
            write_single_entry_shard(root, levels, row.clone());
        }
        crate::test_harness::commit_all(root, "a file is also a directory");
        let snapshot = GitReader::open(&layout(root))
            .unwrap()
            .lock_snapshot_at(&"HEAD".into())
            .unwrap();
        assert_eq!(snapshot.shards().len(), rows.len());
        (snapshot, rows)
    }

    fn assert_invalid_head(result: Result<Vec<ChangedRow>>) {
        assert!(matches!(result.unwrap_err().kind(),
            CompareErrorKind::InvalidSnapshot { label } if label.contains("HEAD")
        ));
    }

    #[test]
    fn comparisons_reject_cross_shard_conflicts_before_selection() {
        let tmp = crate::test_harness::test_repo();
        let repo = crate::test_harness::repository(tmp.path());
        let levels = LockShardLevels::new(1).unwrap();
        let (invalid, [parent, child, other]) = conflicting_revision(tmp.path(), levels);
        let selection = scoped_selection(std::path::Path::new("other"));

        // Retain the parent, retain the child, then replace both.
        for retained in [Some(parent), Some(child), None] {
            let valid = Lock {
                entries: std::iter::once(other.clone()).chain(retained).collect(),
            };
            let staged = stage_lock(tmp.path(), &valid, levels);
            // Even with a known-good neighbor, the new paths need validation.
            compare_snapshots(&staged, &staged, &selection, Unchanged::Drop).unwrap();
            let current = mirrored(repo.layout());
            for mode in [Unchanged::Keep, Unchanged::Drop] {
                assert_invalid_head(compare_snapshots(&staged, &invalid, &selection, mode));
                assert_invalid_head(compare_snapshots(&invalid, &staged, &selection, mode));
                assert_invalid_head(compare_snapshot_with_current(
                    &invalid, &current, &selection, mode,
                ));
                assert_invalid_head(compare_snapshot_with_current(
                    &invalid,
                    &current,
                    &Selection::root(),
                    mode,
                ));
            }
        }
    }

    #[test]
    fn identical_and_content_only_diffs_reject_untouched_conflicts() {
        let tmp = crate::test_harness::test_repo();
        let levels = LockShardLevels::new(1).unwrap();
        let (invalid, [parent, child, other]) = conflicting_revision(tmp.path(), levels);
        let selection = scoped_selection(std::path::Path::new("other"));
        write_single_entry_shard(tmp.path(), levels, entry(child.path.as_str(), "edited"));
        crate::test_harness::git(tmp.path(), &["add", "-A"]);
        let edited = GitReader::open(&layout(tmp.path()))
            .unwrap()
            .staged_lock_snapshot()
            .unwrap();
        for policy in [Unchanged::Drop, Unchanged::Keep] {
            for scope in [&selection, &Selection::root()] {
                assert_invalid_head(compare_snapshots(&invalid, &invalid, scope, policy));
                assert_invalid_head(compare_snapshots(&invalid, &edited, scope, policy));
            }
        }

        // Renaming within one shard leaves both the ID and row count
        // unchanged. Only comparing decoded names reveals the path change.
        let alternate = entry("file-0000388.bin", "parent");
        assert_eq!(
            LockShardId::for_path(&alternate.path, levels),
            LockShardId::for_path(&parent.path, levels)
        );
        let renamed = Lock {
            entries: vec![child, alternate, other],
        };
        let staged = stage_lock(tmp.path(), &renamed, levels);
        assert_invalid_head(compare_snapshots(
            &invalid,
            &staged,
            &selection,
            Unchanged::Drop,
        ));
        assert_invalid_head(compare_snapshots(
            &staged,
            &invalid,
            &selection,
            Unchanged::Drop,
        ));
    }

    #[test]
    fn a_later_rename_preserves_an_earlier_content_edit() {
        let tmp = crate::test_harness::test_repo();
        let levels = LockShardLevels::new(1).unwrap();
        let edited = "file-0000344.bin";
        let old = "file-0000043.bin";
        let new = "file-0000633.bin";
        // The content edit in 00.tsv precedes the rename in fe.tsv.
        // In path order, the edit falls between the two rename rows.
        let shard = |path: &str| LockShardId::for_path(&gp(path), levels);
        assert!(shard(edited) < shard(old));
        assert_eq!(shard(old), shard(new));
        let stage = |path: &str, version: &str| {
            let lock = Lock {
                entries: vec![entry(edited, version), entry(path, "same")],
            };
            stage_lock(tmp.path(), &lock, levels)
        };
        let before = stage(old, "before");
        let after = stage(new, "after");
        let diff = |selection: &Selection| {
            compare_snapshots(&before, &after, selection, Unchanged::Drop).unwrap()
        };
        let reads = gat_io::git_lock_snapshot_test_support::shard_blob_reads;
        let start = reads();
        let rows = diff(&Selection::root());
        assert_eq!(reads() - start, 4, "read each differing blob once");
        assert_eq!(
            rows,
            [
                ChangedRow {
                    path: gp(old),
                    change: RowChange::Removed,
                },
                ChangedRow {
                    path: gp(edited),
                    change: RowChange::Modified { oid: oid("after") },
                },
                ChangedRow {
                    path: gp(new),
                    change: RowChange::Added { oid: oid("same") },
                },
            ]
        );
        let scope = scoped_selection(std::path::Path::new(edited));
        assert_eq!(diff(&scope), rows[1..2]);
    }

    #[test]
    fn an_edited_parent_conflicts_with_an_edited_or_new_child_before_selection() {
        let tmp = crate::test_harness::test_repo();
        let root = tmp.path();
        let levels = LockShardLevels::new(1).unwrap();
        let (invalid, [parent, child, other]) = conflicting_revision(root, levels);
        let scope = scoped_selection(std::path::Path::new(other.path.as_str()));
        let edited = entry(parent.path.as_str(), "edited");

        // Both conflicting shards changed content. Neither can be skipped.
        write_single_entry_shard(root, levels, edited.clone());
        write_single_entry_shard(root, levels, entry(child.path.as_str(), "edited"));
        crate::test_harness::git(root, &["add", "-A"]);
        let both = GitReader::open(&layout(root))
            .unwrap()
            .staged_lock_snapshot()
            .unwrap();
        assert_invalid_head(compare_snapshots(&invalid, &both, &scope, Unchanged::Drop));

        // The parent still has identical names when a later shard adds
        // or removes the child. Only the HEAD snapshot is invalid now.
        let lock = Lock {
            entries: vec![edited, other],
        };
        let valid = stage_lock(root, &lock, levels);
        assert_invalid_head(compare_snapshots(&valid, &invalid, &scope, Unchanged::Drop));
        assert_invalid_head(compare_snapshots(&invalid, &valid, &scope, Unchanged::Drop));
    }

    #[test]
    fn file_and_directory_replacements_validate_each_revision_separately() {
        let tmp = crate::test_harness::test_repo();
        let repo = crate::test_harness::repository(tmp.path());
        let levels = LockShardLevels::new(1).unwrap();
        let lock = |name| Lock {
            entries: vec![entry("other", "same"), entry(name, "same")],
        };
        for (old, new, expected_reads) in [
            ("weights", "weights/part", 3),
            ("weights/part", "weights", 2),
        ] {
            let from = stage_lock(tmp.path(), &lock(old), levels);
            let to = stage_lock(tmp.path(), &lock(new), levels);
            let reads = gat_io::git_lock_snapshot_test_support::shard_blob_reads;
            let before = reads();
            let diff = compare_snapshots(&from, &to, &Selection::root(), Unchanged::Drop).unwrap();
            assert_eq!(
                reads() - before,
                expected_reads,
                "only the first comparison must read the shared shard"
            );
            assert!(
                diff.iter()
                    .map(|r| r.path.as_str())
                    .eq(["weights", "weights/part"])
            );
            let all = compare_snapshots(&from, &to, &Selection::root(), Unchanged::Keep).unwrap();
            assert!(all.iter().filter(|row| is_change(row)).eq(&diff));
            let current = mirrored(repo.layout());
            let comparison =
                compare_snapshot_with_current(&from, &current, &Selection::root(), Unchanged::Keep)
                    .unwrap();
            assert_eq!(comparison, all);
            assert_eq!(comparison.len(), 3);
        }
    }

    #[test]
    fn a_validated_revision_can_prove_a_subset_of_its_paths() {
        let tmp = crate::test_harness::test_repo();
        let levels = LockShardLevels::new(1).unwrap();
        let known = stage_lock(tmp.path(), &two_shard_lock("before"), levels);
        let selection = scoped_selection(std::path::Path::new("missing"));
        compare_snapshots(&known, &known, &selection, Unchanged::Drop).unwrap();

        let mut subset = two_shard_lock("after");
        subset.entries.remove(1);
        let shorter = stage_lock(tmp.path(), &subset, levels);
        let reads = gat_io::git_lock_snapshot_test_support::shard_blob_reads;
        let before = reads();
        assert!(
            compare_snapshots(&known, &shorter, &selection, Unchanged::Drop)
                .unwrap()
                .is_empty()
        );
        assert_eq!(reads() - before, 2, "only the two versions of 00.tsv");

        let changes =
            compare_snapshots(&shorter, &known, &Selection::root(), Unchanged::Drop).unwrap();
        assert!(
            changes
                .iter()
                .map(|row| row.path.as_str())
                .eq(["file-0000344.bin", "file-0000388.bin"])
        );
        assert!(matches!(changes[0].change, RowChange::Modified { .. }));
        assert!(matches!(changes[1].change, RowChange::Added { .. }));
    }

    #[test]
    fn a_validated_neighbor_can_rule_out_conflicts_for_new_paths() {
        let tmp = crate::test_harness::test_repo();
        let levels = LockShardLevels::new(1).unwrap();
        let mut original = two_shard_lock("same");
        original.entries.remove(1);
        let before = stage_lock(tmp.path(), &original, levels);
        let after = stage_lock(tmp.path(), &two_shard_lock("same"), levels);
        let root = Selection::root();
        compare_snapshots(&before, &before, &root, Unchanged::Drop).unwrap();

        let reads = gat_io::git_lock_snapshot_test_support::shard_blob_reads;
        let start = reads();
        let changes = compare_snapshots(&before, &after, &root, Unchanged::Drop).unwrap();
        assert_eq!(reads() - start, 2, "the shared shard has no directories");
        assert_eq!(
            changes,
            [ChangedRow {
                path: gp("file-0000388.bin"),
                change: RowChange::Added {
                    oid: oid("unchanged")
                },
            }]
        );
    }

    #[test]
    fn a_summary_collision_does_not_hide_later_paths_or_force_a_rescan() {
        let tmp = crate::test_harness::test_repo();
        let root = tmp.path();
        let levels = LockShardLevels::new(1).unwrap();
        // In ae.tsv the directory a0 and the file b0 collide in both
        // masks. The file z0539 follows that collision. z0 is in fd.tsv.
        let mut lock = Lock {
            entries: ["a0/f169", "b0", "z0", "z0539"]
                .map(|name| entry(name, "same"))
                .into(),
        };
        let known = stage_lock(root, &lock, levels);
        let scope = scoped_selection(std::path::Path::new("missing"));
        compare_snapshots(&known, &known, &scope, Unchanged::Drop).unwrap();

        lock.entries.insert(1, entry("a0/f510", "added"));
        let sibling = stage_lock(root, &lock, levels);
        let reads = gat_io::git_lock_snapshot_test_support::shard_blob_reads;
        let start = reads();
        compare_snapshots(&known, &sibling, &scope, Unchanged::Drop).unwrap();
        assert_eq!(reads() - start, 2, "only the two versions of ae.tsv");

        write_single_entry_shard(root, levels, entry("z0539/part", "conflict"));
        crate::test_harness::commit_all(root, "a conflict after the collision");
        let invalid = GitReader::open(&layout(root))
            .unwrap()
            .lock_snapshot_at(&"HEAD".into())
            .unwrap();
        assert_invalid_head(compare_snapshots(
            &invalid,
            &sibling,
            &scope,
            Unchanged::Drop,
        ));
    }

    #[test]
    fn content_only_diff_skips_shared_files_and_status_reuses_verified_paths() {
        let tmp = crate::test_harness::test_repo();
        let repo = crate::test_harness::repository(tmp.path());
        let levels = LockShardLevels::new(1).unwrap();
        let previous = stage_lock(tmp.path(), &two_shard_lock("before"), levels);
        let staged = stage_lock(tmp.path(), &two_shard_lock("after"), levels);
        let reads = gat_io::git_lock_snapshot_test_support::shard_blob_reads;
        let before = reads();
        let changes =
            compare_snapshots(&previous, &staged, &Selection::root(), Unchanged::Drop).unwrap();
        assert_eq!(changes.len(), 1);
        assert_eq!(reads() - before, 3, "validate the shared file once");
        let before = reads();
        assert_eq!(
            compare_snapshots(&previous, &staged, &Selection::root(), Unchanged::Drop).unwrap(),
            changes
        );
        assert_eq!(reads() - before, 2, "only one changed file on each side");

        let current = mirrored(repo.layout());
        let parses = gat_io::lock_test_support::file_validation_parses;
        let count = parses();
        let clean =
            compare_snapshot_with_current(&staged, &current, &Selection::root(), Unchanged::Keep)
                .unwrap();
        assert_eq!(parses() - count, 0);
        assert_eq!(clean.len(), 3);
        assert!(clean.iter().all(|r| !is_change(r)));
        let dirty =
            compare_snapshot_with_current(&previous, &current, &Selection::root(), Unchanged::Keep)
                .unwrap();
        assert_eq!(parses() - count, 1);
        assert_eq!(dirty.len(), 3);
        assert!(dirty.iter().filter(|r| is_change(r)).eq(&changes));
    }

    /// Both persisted comparisons and current-state refresh enforce path order.
    #[test]
    fn unsorted_flat_lock_is_rejected_by_comparison_and_refresh() {
        use crate::test_harness::{commit_all, test_repo};
        use gat_core::lock::VERSION;

        let tmp = test_repo();
        let root = tmp.path().to_path_buf();
        let repo = crate::test_harness::repository(&root);

        // Deliberately out of order: "z.bin" before "a.bin".
        std::fs::write(
            root.join("gat.lock"),
            format!(
                "{VERSION}\n{0}\tz.bin\n{1}\ta.bin\n",
                "1".repeat(64),
                "2".repeat(64)
            ),
        )
        .unwrap();
        commit_all(&root, "unsorted flat lock");

        let gix_repo = root.clone();
        let committed = GitReader::open(&layout(&gix_repo))
            .unwrap()
            .lock_snapshot_at(&gat_core::git::GitRevisionSpec::from("HEAD"))
            .unwrap();
        assert!(committed.shard_levels().is_flat());
        let invalid = compare_snapshots(
            &committed,
            &committed,
            &scoped_selection(std::path::Path::new("absent")),
            Unchanged::Keep,
        )
        .unwrap_err();
        assert!(matches!(
            invalid.kind(),
            CompareErrorKind::InvalidSnapshot { .. }
        ));
        assert!(invalid.source().is_some());

        // Persisted-vs-persisted: another (also unsorted) revision that
        // changes "z.bin"'s oid and leaves "a.bin" alone.
        std::fs::write(
            root.join("gat.lock"),
            format!(
                "{VERSION}\n{0}\tz.bin\n{1}\ta.bin\n",
                "3".repeat(64),
                "2".repeat(64)
            ),
        )
        .unwrap();
        commit_all(&root, "unsorted flat lock, z.bin changed");
        let changed = GitReader::open(&layout(&gix_repo))
            .unwrap()
            .lock_snapshot_at(&gat_core::git::GitRevisionSpec::from("HEAD"))
            .unwrap();

        assert!(
            compare_snapshots(&committed, &changed, &Selection::root(), Unchanged::Drop).is_err()
        );
        assert!(gat_io::PinnedDesired::open(repo.layout()).is_err());
        assert!(ObservedDesired::observe(repo.layout()).is_err());

        // A valid current shard cannot certify a different Git blob.
        gat_io::lock_test_support::write_lock_externally(
            repo.layout(),
            &comparison_lock(),
            LockShardLevels::FLAT,
        )
        .unwrap();
        let current = mirrored(repo.layout());
        let invalid = compare_snapshot_with_current(
            &committed,
            &current,
            &Selection::root(),
            Unchanged::Drop,
        )
        .unwrap_err();
        assert!(matches!(
            invalid.kind(),
            CompareErrorKind::InvalidSnapshot { .. }
        ));
    }
}

#[cfg(test)]
mod coherent_context_tests {
    use super::*;
    use gat_core::config::Config;
    use gat_core::lexical_path::GatPath;
    use gat_core::lock::Entry;
    use gat_core::oid::Oid;
    use gat_core::progress::NoopProgress;

    #[test]
    fn current_context_keeps_configuration_and_rows_and_does_not_reload_for_cache() {
        let directory = crate::test_harness::git_repo();
        let repo = crate::test_harness::repository(directory.path());
        let mut original = Config::default();
        original.sync.auto_fetch = Some(true);
        repo.write_config_fixture(&original).unwrap();
        let entry = Entry {
            path: GatPath::parse_canonical("original.bin").unwrap(),
            oid: Oid::from_hex(&"a".repeat(64)).unwrap(),
        };
        repo.publish_lock_fixture(&gat_core::lock::Lock {
            entries: vec![entry.clone()],
        })
        .unwrap();
        let before = crate::test_support::config_loads();
        let current = repo.compare_current(&NoopProgress).unwrap();
        assert_eq!(crate::test_support::config_loads() - before, 1);
        repo.write_config_fixture(&Config::default()).unwrap();
        assert_eq!(current.config(), &original);
        let rows = current
            .staged_with_current(&Selection::root(), Unchanged::Keep)
            .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].path, entry.path);
        let before = crate::test_support::config_loads();
        let opens = gat_io::cache_proof_test_support::snapshot().cache_db_opens;
        assert!(!current.cache_presence().checker()(&entry.oid));
        assert_eq!(crate::test_support::config_loads(), before);
        assert_eq!(
            gat_io::cache_proof_test_support::snapshot().cache_db_opens,
            opens
        );
    }
}
