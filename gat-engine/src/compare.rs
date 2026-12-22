//! Compare ordered rows for `gat status` and `gat diff`.
//!
//! Matching Git layouts can pair shards by ID. An unrestricted diff against
//! the working state can also skip identical shards using the pinned refresh
//! catalog. Both walks retain only the output across shards.
//!
//! Status against the working state, filtered queries on that state and
//! layout changes use global path order. A single Git blob or an indexed
//! path query lends its rows. Sharded Git inputs retain only the selected
//! rows for ordering.

use std::collections::BTreeMap;

use crate::repository::Repository;
use gat_core::git::GitRevisionSpec;
use gat_core::lexical_path::GatPath;
use gat_core::lock::{EntryRef, LockEntry};
use gat_core::oid::Oid;
use gat_core::selection::Selection;
use gat_io::{
    DesiredQuery, DesiredRefresh, GitReader, LockSnapshot, LockSnapshotError,
    LockSnapshotErrorKind, SnapshotShard, StateStore, StateStoreError,
};

/// Semantic stage at which a repository comparison failed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CompareErrorKind {
    Repository,
    GitIndex,
    UnmergedIndex,
    Revision(GitRevisionSpec),
    GitObject,
    InvalidSnapshot { label: String },
    State(crate::StateFailureKind),
    Lock(crate::LockFailureKind),
    DesiredState(crate::SyncErrorKind),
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
            CompareErrorKind::State(_) => "read Gat's local state",
            CompareErrorKind::Lock(_) => "read gat.lock",
            CompareErrorKind::DesiredState(_) => "refresh Gat's desired state",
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
        let kind = match source.kind() {
            LockSnapshotErrorKind::OpenRepository => CompareErrorKind::Repository,
            LockSnapshotErrorKind::IndexLookup => CompareErrorKind::GitIndex,
            LockSnapshotErrorKind::UnmergedIndex => CompareErrorKind::UnmergedIndex,
            LockSnapshotErrorKind::RevisionResolution => {
                CompareErrorKind::Revision(GitRevisionSpec::from(source.operation()))
            }
            LockSnapshotErrorKind::ObjectRead => CompareErrorKind::GitObject,
            LockSnapshotErrorKind::InvalidSnapshot => CompareErrorKind::InvalidSnapshot {
                label: source.label().to_string(),
            },
        };
        Self::new(kind, source)
    }
}

impl From<StateStoreError> for CompareError {
    fn from(source: StateStoreError) -> Self {
        Self::new(
            CompareErrorKind::State(crate::repository_access::classify_state(&source)),
            source,
        )
    }
}

impl From<gat_io::LockError> for CompareError {
    fn from(source: gat_io::LockError) -> Self {
        Self::new(
            CompareErrorKind::Lock(crate::repository_access::classify_lock_kind(&source)),
            source,
        )
    }
}

impl From<crate::workspace::sync::SyncError> for CompareError {
    fn from(source: crate::workspace::sync::SyncError) -> Self {
        use crate::workspace::sync::SyncErrorKind;

        let kind = match source.kind() {
            SyncErrorKind::Lock(kind) => CompareErrorKind::Lock(*kind),
            SyncErrorKind::State(kind) => CompareErrorKind::State(*kind),
            kind => CompareErrorKind::DesiredState(kind.clone()),
        };
        Self::new(kind, source)
    }
}

pub type Result<T> = std::result::Result<T, CompareError>;

/// What happened to one path between the `from` and `to` states.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RowChange {
    /// Only in `to`.
    Added { oid: Oid },
    /// Only in `from`.
    Removed,
    /// In both, with different OIDs (content identity is OID-only).
    Modified { oid: Oid },
    /// In both with the same OID; only retained when the caller asks for
    /// unchanged rows (`gat status`).
    Unchanged { oid: Oid },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChangedRow {
    pub path: GatPath,
    pub change: RowChange,
}

/// Whether a comparison retains unchanged paths (`gat status` prints every
/// tracked path) or only changed ones (`gat diff`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Unchanged {
    Keep,
    Drop,
}

impl Unchanged {
    const fn keeps(self) -> bool {
        matches!(self, Self::Keep)
    }
}

/// Compare two ordered sources. A current row may borrow a statement
/// until the next step, so consume it while looking ahead on the Git side.
fn merge_ordered<'a>(
    left: impl IntoIterator<Item = EntryRef<'a>>,
    right: impl FnOnce(&mut dyn FnMut(LockEntry<'_>)) -> Result<()>,
    unchanged: Unchanged,
    out: &mut Vec<ChangedRow>,
) -> Result<()> {
    let mut left = left.into_iter().peekable();
    let removed = |from: EntryRef<'_>| ChangedRow {
        path: from.path.to_owned(),
        change: RowChange::Removed,
    };
    right(&mut |to| {
        let EntryRef { path, oid } = to.as_borrowed();
        while let Some(from) = left.next_if(|row| row.path < path) {
            out.push(removed(from));
        }
        let change = match left.next_if(|row| row.path == path) {
            None => RowChange::Added { oid },
            Some(row) if row.oid != oid => RowChange::Modified { oid },
            Some(_) if unchanged.keeps() => RowChange::Unchanged { oid },
            Some(_) => return,
        };
        out.push(ChangedRow {
            path: to.into_owned().path,
            change,
        });
    })?;
    out.extend(left.map(removed));
    Ok(())
}

fn entry_source<'a>(
    entries: impl IntoIterator<Item = impl Into<LockEntry<'a>>>,
) -> impl FnOnce(&mut dyn FnMut(LockEntry<'_>)) -> Result<()> {
    move |visit| {
        for entry in entries {
            visit(entry.into());
        }
        Ok(())
    }
}

enum ShardPair<'a> {
    Left(&'a SnapshotShard),
    Right(&'a SnapshotShard),
    Both(&'a SnapshotShard, &'a SnapshotShard),
}

/// Pair sorted Git shards by ID in a single pass.
fn merge_shards_by_id<'a>(
    left: &'a [SnapshotShard],
    right: &'a [SnapshotShard],
) -> impl Iterator<Item = ShardPair<'a>> {
    let mut left = left.iter().peekable();
    let mut right = right.iter().peekable();
    std::iter::from_fn(move || {
        let Some(next) = left.peek() else {
            return right.next().map(ShardPair::Right);
        };
        if let Some(earlier) = right.next_if(|r| r.id < next.id) {
            return Some(ShardPair::Right(earlier));
        }
        let shard = left.next()?;
        Some(match right.next_if(|r| r.id == shard.id) {
            Some(other) => ShardPair::Both(shard, other),
            None => ShardPair::Left(shard),
        })
    })
}

/// Merge a logical shard pair while streaming at least one side.
fn stream_shards(
    from: &LockSnapshot,
    to: &LockSnapshot,
    pair: ShardPair<'_>,
    selection: &Selection,
    unchanged: Unchanged,
    out: &mut Vec<ChangedRow>,
) -> Result<()> {
    match pair {
        ShardPair::Left(l) => from.with_shard_rows(l, selection, |left| {
            merge_ordered(left, |_| Ok(()), unchanged, out)
        }),
        ShardPair::Right(r) => to.with_shard_rows(r, selection, |right| {
            merge_ordered(std::iter::empty(), entry_source(right), unchanged, out)
        }),
        ShardPair::Both(l, r) if selection.scope_path().is_some() => {
            // A narrow selection can be much smaller than its backing
            // blob. Retain just the matches while opening the right side.
            let left = from.selected_shard(l, selection)?;
            to.with_shard_rows(r, selection, |right| {
                merge_ordered(left.entries(), entry_source(right), unchanged, out)
            })
        }
        ShardPair::Both(l, r) => from.with_shard_rows(l, selection, |left| {
            to.with_shard_rows(r, selection, |right| {
                merge_ordered(left, entry_source(right), unchanged, out)
            })
        }),
    }
}

/// Compare two persisted snapshots (`gat diff <rev1> <rev2>`, and
/// `gat status`'s staged side when compared against another snapshot).
fn compare_snapshots(
    from: &LockSnapshot,
    to: &LockSnapshot,
    selection: &Selection,
    unchanged: Unchanged,
) -> Result<Vec<ChangedRow>> {
    let mut out = Vec::new();
    if from.shard_levels() == to.shard_levels() {
        for pair in merge_shards_by_id(from.shards(), to.shards()) {
            if let ShardPair::Both(left, right) = &pair
                && left.has_same_blob(right)
            {
                if unchanged.keeps() {
                    from.with_shard_rows(left, selection, |rows| {
                        for entry in rows {
                            out.push(ChangedRow {
                                path: entry.path.to_owned(),
                                change: RowChange::Unchanged { oid: entry.oid },
                            });
                        }
                        Ok::<_, CompareError>(())
                    })?;
                }
                continue;
            }
            stream_shards(from, to, pair, selection, unchanged, &mut out)?;
        }
        // Rows are ordered within each shard; only sharded output needs sorting.
        if !from.shard_levels().is_flat() {
            out.sort_unstable_by(|a, b| a.path.cmp(&b.path));
        }
    } else {
        // Hash placement cannot pair shards across different fan-out depths.
        from.with_ordered_rows(selection, |left| {
            to.with_ordered_rows(selection, |right| {
                merge_ordered(left, entry_source(right), unchanged, &mut out)
            })
        })?;
    }
    Ok(out)
}

/// Repository-bound semantic comparison service.
pub struct ComparisonService<'repo> {
    repo: &'repo Repository,
}

/// One pinned local generation for selection, ownership, cache location and rows.
pub struct CurrentComparison<'repo> {
    repo: &'repo Repository,
    config: gat_core::config::Config,
    store: StateStore,
    refreshed: DesiredRefresh,
}

impl CurrentComparison<'_> {
    #[must_use]
    pub const fn config(&self) -> &gat_core::config::Config {
        &self.config
    }

    #[must_use]
    pub fn cache_presence(&self) -> crate::CachePresenceSession {
        crate::CachePresenceSession::from_config(self.repo, &self.config)
    }

    /// Compares the staged desired snapshot with the pinned current state.
    pub fn staged_with_current(
        &self,
        selection: &Selection,
        unchanged: Unchanged,
    ) -> Result<Vec<ChangedRow>> {
        let reader = GitReader::open(self.repo.layout())
            .map_err(|source| CompareError::new(CompareErrorKind::Repository, source))?;
        compare_snapshot_with_current(
            &reader.staged_lock_snapshot()?,
            &self.store,
            &self.refreshed,
            selection,
            unchanged,
        )
    }

    /// Compares a persisted desired snapshot with the pinned current state.
    pub fn revision_with_current(
        &self,
        from: &GitRevisionSpec,
        selection: &Selection,
        unchanged: Unchanged,
    ) -> Result<Vec<ChangedRow>> {
        let reader = GitReader::open(self.repo.layout())
            .map_err(|source| CompareError::new(CompareErrorKind::Repository, source))?;
        compare_snapshot_with_current(
            &reader.lock_snapshot_at(from)?,
            &self.store,
            &self.refreshed,
            selection,
            unchanged,
        )
    }
}

impl<'repo> ComparisonService<'repo> {
    pub(crate) const fn new(repo: &'repo Repository) -> Self {
        Self { repo }
    }

    /// Recover and pin a local generation before resolving selection or ownership.
    pub fn current(
        &self,
        progress: &dyn gat_core::progress::ProgressReporter,
    ) -> std::result::Result<CurrentComparison<'repo>, crate::RepoSnapshotError> {
        let (config, store, refreshed) =
            crate::repo_snapshot::recover_and_pin_state(self.repo, progress)?;
        Ok(CurrentComparison {
            repo: self.repo,
            config,
            store,
            refreshed,
        })
    }

    /// Compares two persisted desired snapshots.
    pub fn revisions(
        &self,
        from: &GitRevisionSpec,
        to: &GitRevisionSpec,
        selection: &Selection,
        unchanged: Unchanged,
    ) -> Result<Vec<ChangedRow>> {
        let reader = GitReader::open(self.repo.layout())
            .map_err(|source| CompareError::new(CompareErrorKind::Repository, source))?;
        let from = reader.lock_snapshot_at(from)?;
        let to = reader.lock_snapshot_at(to)?;
        compare_snapshots(&from, &to, selection, unchanged)
    }
}

fn compare_snapshot_with_current(
    from: &LockSnapshot,
    store: &StateStore,
    current: &DesiredRefresh,
    selection: &Selection,
    unchanged: Unchanged,
) -> Result<Vec<ChangedRow>> {
    if unchanged == Unchanged::Drop
        && selection.is_unrestricted()
        && !from.is_empty()
        && from.shard_levels() == current.shard_levels()
    {
        return diff_current_shards(from, store, current);
    }

    // Reading in path order avoids random lookups for status and lets a
    // filter seek directly to the relevant ranges, even across layouts.
    let mut out = Vec::new();
    from.with_ordered_rows(selection, |left| {
        store.with_desired_rows(DesiredQuery::for_selection(selection), |rows| {
            merge_ordered(left, |visit| Ok(rows.for_each(visit)?), unchanged, &mut out)
        })
    })?;
    Ok(out)
}

/// Compare one Git blob at a time. Only changed and newly added shards
/// need rows from the pinned index.
fn diff_current_shards(
    from: &LockSnapshot,
    store: &StateStore,
    current: &DesiredRefresh,
) -> Result<Vec<ChangedRow>> {
    let mut out = Vec::new();
    let mut remaining = current.shard_identities().collect::<BTreeMap<_, _>>();
    for shard in from.shards() {
        let identity = remaining.remove(&shard.id);
        from.visit_changed_shard(shard, identity, |left| {
            merge_ordered(
                left,
                |visit| {
                    if identity.is_some() {
                        store.visit_desired_shard(shard.id, visit)?;
                    }
                    Ok(())
                },
                Unchanged::Drop,
                &mut out,
            )
        })?;
    }
    for id in remaining.into_keys() {
        merge_ordered(
            std::iter::empty(),
            |visit| Ok(store.visit_desired_shard(id, visit)?),
            Unchanged::Drop,
            &mut out,
        )?;
    }
    if !current.shard_levels().is_flat() {
        out.sort_unstable_by(|a, b| a.path.cmp(&b.path));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use gat_core::lexical_path::GatSubpath;
    use gat_core::lock::{Entry, Lock, LockShardId, LockShardLevels};
    use std::error::Error as _;

    fn gp(path: &str) -> gat_core::lexical_path::GatPath {
        gat_core::lexical_path::GatPath::parse_canonical(path).unwrap()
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
        let staged = LockSnapshot::staged(&layout).unwrap();
        assert_eq!(staged.shard_levels(), levels);
        staged
    }

    fn refreshed_desired_store(
        repo: &crate::repository::Repository,
    ) -> std::result::Result<(StateStore, DesiredRefresh), crate::workspace::sync::SyncError> {
        let mut store = StateStore::open(repo.layout())?;
        let refresh = store.refresh_and_pin_desired_state(repo.layout())?;
        Ok((store, refresh))
    }

    const fn is_change(row: &ChangedRow) -> bool {
        !matches!(row.change, RowChange::Unchanged { .. })
    }

    fn merge(left: Vec<Entry>, right: Vec<Entry>, unchanged: Unchanged) -> Vec<ChangedRow> {
        let mut out = Vec::new();
        merge_ordered(
            left.iter().map(Entry::as_borrowed),
            entry_source(right),
            unchanged,
            &mut out,
        )
        .unwrap();
        out
    }

    fn shard(id: &str) -> gat_io::SnapshotShard {
        gat_io::SnapshotShard::for_test(LockShardId::parse_canonical(id).unwrap())
    }

    #[test]
    fn revision_failure_exposes_only_semantic_context_and_retains_technical_source() {
        let tmp = crate::test_harness::test_repo();
        let repo = crate::test_harness::repository(tmp.path());
        let revision = GitRevisionSpec::from("revision-that-does-not-exist");

        let err = repo
            .comparisons()
            .revisions(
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
            .comparisons()
            .revisions(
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

    /// Pairs every shard id present on either side, in id order.
    #[test]
    fn merge_shards_by_id_pairs_shared_ids_and_reports_one_sided_ids() {
        let left = vec![
            shard("gat.lock/aa.tsv"),
            shard("gat.lock/bb.tsv"),
            shard("gat.lock/dd.tsv"),
        ];
        let right = vec![
            shard("gat.lock/bb.tsv"),
            shard("gat.lock/cc.tsv"),
            shard("gat.lock/dd.tsv"),
        ];
        let ids: Vec<(Option<String>, Option<String>)> = merge_shards_by_id(&left, &right)
            .map(|pair| match pair {
                ShardPair::Left(l) => (Some(l.id.to_canonical_string()), None),
                ShardPair::Right(r) => (None, Some(r.id.to_canonical_string())),
                ShardPair::Both(l, r) => (
                    Some(l.id.to_canonical_string()),
                    Some(r.id.to_canonical_string()),
                ),
            })
            .collect();
        assert_eq!(
            ids,
            vec![
                (Some("gat.lock/aa.tsv".to_string()), None),
                (
                    Some("gat.lock/bb.tsv".to_string()),
                    Some("gat.lock/bb.tsv".to_string())
                ),
                (None, Some("gat.lock/cc.tsv".to_string())),
                (
                    Some("gat.lock/dd.tsv".to_string()),
                    Some("gat.lock/dd.tsv".to_string())
                ),
            ]
        );
    }

    #[test]
    fn merge_shards_by_id_handles_disjoint_and_empty_sides() {
        assert_eq!(merge_shards_by_id(&[], &[]).count(), 0);
        let left = vec![shard("gat.lock/aa.tsv"), shard("gat.lock/bb.tsv")];
        assert_eq!(merge_shards_by_id(&left, &[]).count(), 2);
        assert_eq!(merge_shards_by_id(&[], &left).count(), 2);
    }

    #[test]
    fn merge_classifies_added_removed_modified_and_unchanged() {
        let left = vec![
            entry("gone.bin", "a"),
            entry("same.bin", "b"),
            entry("changed.bin", "c"),
        ];
        let mut left_sorted = left;
        left_sorted.sort_by(|a, b| a.path.cmp(&b.path));
        let right = vec![
            entry("changed.bin", "c2"),
            entry("new.bin", "d"),
            entry("same.bin", "b"),
        ];

        let changed = merge(left_sorted.clone(), right.clone(), Unchanged::Drop);
        assert_eq!(
            changed,
            vec![
                ChangedRow {
                    path: gp("changed.bin"),
                    change: RowChange::Modified { oid: oid("c2") }
                },
                ChangedRow {
                    path: gp("gone.bin"),
                    change: RowChange::Removed
                },
                ChangedRow {
                    path: gp("new.bin"),
                    change: RowChange::Added { oid: oid("d") }
                },
            ]
        );

        let all = merge(left_sorted, right, Unchanged::Keep);
        assert_eq!(all.len(), 4);
        assert!(all.iter().any(|row| row
            == &ChangedRow {
                path: gp("same.bin"),
                change: RowChange::Unchanged { oid: oid("b") }
            }));
        assert_eq!(all.iter().filter(|row| is_change(row)).count(), 3);
    }

    /// Changed-only and all-row traversals classify the same four cases and
    /// emit paths in lexical order.
    #[test]
    fn changed_and_all_traversals_classify_consistently() {
        let mut from = vec![
            entry("keep.bin", "a"),
            entry("removed.bin", "b"),
            entry("modified.bin", "c"),
        ];
        from.sort_by(|a, b| a.path.cmp(&b.path));
        let mut to = vec![
            entry("keep.bin", "a"),
            entry("modified.bin", "c-new"),
            entry("added.bin", "d"),
        ];
        to.sort_by(|a, b| a.path.cmp(&b.path));

        let changed = merge(from.clone(), to.clone(), Unchanged::Drop);
        assert_eq!(
            changed.iter().map(|r| r.path.as_str()).collect::<Vec<_>>(),
            vec!["added.bin", "modified.bin", "removed.bin"]
        );
        assert!(changed.iter().all(is_change));

        let all = merge(from, to, Unchanged::Keep);
        assert_eq!(
            all.iter().map(|r| r.path.as_str()).collect::<Vec<_>>(),
            vec!["added.bin", "keep.bin", "modified.bin", "removed.bin"]
        );
        let by_path: std::collections::HashMap<&str, &RowChange> =
            all.iter().map(|r| (r.path.as_str(), &r.change)).collect();
        assert!(matches!(by_path["added.bin"], RowChange::Added { .. }));
        assert!(matches!(by_path["keep.bin"], RowChange::Unchanged { .. }));
        assert!(matches!(
            by_path["modified.bin"],
            RowChange::Modified { .. }
        ));
        assert!(matches!(by_path["removed.bin"], RowChange::Removed));
    }

    #[test]
    fn merged_output_is_lexically_ordered() {
        let from = vec![entry("z.bin", "a")];
        let mut to = vec![
            entry("b.bin", "b"),
            entry("a.bin", "c"),
            entry("m.bin", "d"),
        ];
        to.sort_by(|a, b| a.path.cmp(&b.path));
        let changed = merge(from, to, Unchanged::Drop);
        let paths: Vec<&str> = changed.iter().map(|r| r.path.as_str()).collect();
        let mut sorted = paths.clone();
        sorted.sort_unstable();
        assert_eq!(paths, sorted);
        assert_eq!(paths, vec!["a.bin", "b.bin", "m.bin", "z.bin"]);
    }

    #[test]
    fn modified_rows_reuse_the_buffered_path() {
        let from = entry("data/é\t.bin", "original");
        let to = entry(from.path.as_str(), "changed");
        let allocation = to.path.as_str().as_ptr();
        let mut out = Vec::new();
        merge_ordered(
            [from.as_borrowed()],
            entry_source([to]),
            Unchanged::Drop,
            &mut out,
        )
        .unwrap();
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].path.as_str().as_ptr(), allocation);
        assert_eq!(
            out[0].change,
            RowChange::Modified {
                oid: oid("changed")
            }
        );
    }

    #[test]
    fn ordered_merge_preserves_failure_and_does_not_read_ahead() {
        let mut calls = 0;
        let mut output = Vec::new();
        let entries = [entry("y", "y"), entry("z", "z")];
        let left = entries
            .iter()
            .map(Entry::as_borrowed)
            .inspect(|_| calls += 1);
        let error = merge_ordered(
            left,
            |visit| {
                visit(entry("a", "a").into());
                Err(CompareError::new(
                    CompareErrorKind::GitObject,
                    std::io::Error::other("cursor failure"),
                ))
            },
            Unchanged::Keep,
            &mut output,
        )
        .unwrap_err();
        assert_eq!(error.kind(), &CompareErrorKind::GitObject);
        assert_eq!(calls, 1);
        assert_eq!(output.len(), 1);
        assert_eq!(output[0].path.as_str(), "a");
        assert_eq!(output[0].change, RowChange::Added { oid: oid("a") });
    }

    #[test]
    fn merge_handles_empty_sides() {
        assert!(merge(Vec::new(), Vec::new(), Unchanged::Keep).is_empty());
        assert_eq!(
            merge(vec![entry("a", "1")], Vec::new(), Unchanged::Drop),
            vec![ChangedRow {
                path: gp("a"),
                change: RowChange::Removed
            }]
        );
        assert_eq!(
            merge(Vec::new(), vec![entry("a", "1")], Unchanged::Drop),
            vec![ChangedRow {
                path: gp("a"),
                change: RowChange::Added { oid: oid("1") }
            }]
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
                let mut store = StateStore::open(&layout).unwrap();
                let current = store.refresh_and_pin_desired_state(&layout).unwrap();
                let before = test_probes::owned_entries();
                let diff = compare_snapshot_with_current(
                    &snapshot,
                    &store,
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
    fn unchanged_scoped_snapshots_skip_blobs_and_keep_mode_streams_selected_rows() {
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
    fn current_diff_reads_only_changed_shards_from_the_pinned_generation() {
        use gat_io::state_test_support::{shard_identities_call_counts, snapshot};

        let tmp = crate::test_harness::test_repo();
        let repo = crate::test_harness::repository(tmp.path());
        let levels = LockShardLevels::new(1).unwrap();
        let before = two_shard_lock("before");
        let staged = stage_lock(tmp.path(), &before, levels);
        assert_eq!(staged.shards().len(), 2);

        // Start with an indexed lock. Refresh just the edited shard and
        // pin that generation before another writer restores the original.
        drop(refreshed_desired_store(&repo).unwrap());
        gat_io::lock_test_support::write_lock_externally(
            repo.layout(),
            &two_shard_lock("after"),
            levels,
        )
        .unwrap();
        let current = repo
            .comparisons()
            .current(&gat_core::progress::NoopProgress)
            .unwrap();
        StateStore::publish_repository_for_test(repo.layout(), &before, levels).unwrap();

        let catalog_reads = shard_identities_call_counts();
        let (_, paths, shards, rows, _) = snapshot();
        let diff = current
            .staged_with_current(&Selection::root(), Unchanged::Drop)
            .unwrap();
        let (_, new_paths, new_shards, new_rows, _) = snapshot();
        assert_eq!(
            diff,
            [ChangedRow {
                path: gp("file-0000344.bin"),
                change: RowChange::Modified { oid: oid("after") },
            }]
        );
        assert_eq!(shard_identities_call_counts(), catalog_reads);
        assert_eq!(
            (new_paths - paths, new_shards - shards, new_rows - rows),
            (0, 1, 2)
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
        let (store, current) = refreshed_desired_store(&repo).unwrap();
        let diff = compare_snapshot_with_current(
            &staged,
            &store,
            &current,
            &Selection::root(),
            Unchanged::Drop,
        )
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
    fn sharded_comparisons_use_the_index_that_matches_the_selection() {
        let tmp = crate::test_harness::test_repo();
        let repo = crate::test_harness::repository(tmp.path());
        let lock = comparison_lock();
        let staged = stage_lock(tmp.path(), &lock, LockShardLevels::new(2).unwrap());
        let (store, current) = refreshed_desired_store(&repo).unwrap();

        let include = |pattern| {
            Selection::from_scope_patterns(
                GatSubpath::Root,
                vec![gat_core::globs::GatGlobPattern::parse(pattern).unwrap()],
                Vec::new(),
            )
        };
        let compare = |selection: &Selection, unchanged| {
            let (_, queries, shard_queries, rows, _) = gat_io::state_test_support::snapshot();
            let matches =
                compare_snapshot_with_current(&staged, &store, &current, selection, unchanged)
                    .unwrap();
            let (_, paths, shards, reads, _) = gat_io::state_test_support::snapshot();
            (
                matches,
                (paths - queries, shards - shard_queries, reads - rows),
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
        let (store, current) = refreshed_desired_store(&repo).unwrap();

        let blobs = gat_io::git_lock_snapshot_test_support::shard_blob_reads();
        let (_, paths, shards, reads, _) = gat_io::state_test_support::snapshot();
        let rows = compare_snapshot_with_current(
            &staged,
            &store,
            &current,
            &Selection::root(),
            Unchanged::Keep,
        )
        .unwrap();

        assert_eq!(rows.len(), lock.entries.len());
        assert_eq!(
            gat_io::git_lock_snapshot_test_support::shard_blob_reads() - blobs,
            1
        );
        let (_, queries, shard_queries, candidates, _) = gat_io::state_test_support::snapshot();
        assert_eq!(queries - paths, 1);
        assert_eq!(shard_queries - shards, 0);
        assert_eq!(candidates - reads, rows.len());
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
        let committed = LockSnapshot::at_rev(
            &layout(&gix_repo),
            &gat_core::git::GitRevisionSpec::from("HEAD"),
        )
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
        let changed = LockSnapshot::at_rev(
            &layout(&gix_repo),
            &gat_core::git::GitRevisionSpec::from("HEAD"),
        )
        .unwrap();

        assert!(
            compare_snapshots(&committed, &changed, &Selection::root(), Unchanged::Drop).is_err()
        );
        assert!(refreshed_desired_store(&repo).is_err());

        // A valid current shard cannot certify a different Git blob.
        gat_io::lock_test_support::write_lock_externally(
            repo.layout(),
            &comparison_lock(),
            LockShardLevels::FLAT,
        )
        .unwrap();
        let (store, current) = refreshed_desired_store(&repo).unwrap();
        let invalid = compare_snapshot_with_current(
            &committed,
            &store,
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
    use gat_core::lock::Entry;
    use gat_core::progress::NoopProgress;

    #[test]
    fn current_context_keeps_configuration_and_rows_and_does_not_reload_for_cache() {
        let directory = crate::test_harness::git_repo();
        let repo = crate::test_harness::repository(directory.path());
        let mut original = Config::default();
        original.sync.auto_fetch = Some(true);
        repo.save_config(&original).unwrap();
        let entry = Entry {
            path: GatPath::parse_canonical("original.bin").unwrap(),
            oid: Oid::from_hex(&"a".repeat(64)).unwrap(),
        };
        repo.publish_lock_fixture(&gat_core::lock::Lock {
            entries: vec![entry.clone()],
        })
        .unwrap();
        let before = crate::test_support::config_loads();
        let current = repo.comparisons().current(&NoopProgress).unwrap();
        assert_eq!(crate::test_support::config_loads() - before, 1);
        repo.save_config(&Config::default()).unwrap();
        repo.publish_lock_fixture(&gat_core::lock::Lock::default())
            .unwrap();
        let mut writer = StateStore::open(repo.layout()).unwrap();
        crate::workspace::sync::refresh_desired_index(&repo, &mut writer).unwrap();
        assert_eq!(current.config(), &original);
        let rows = current
            .staged_with_current(&Selection::root(), Unchanged::Keep)
            .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].path, entry.path);
        let before = crate::test_support::config_loads();
        assert!(!current.cache_presence().contains(&entry.oid));
        assert_eq!(crate::test_support::config_loads(), before);
    }
}
