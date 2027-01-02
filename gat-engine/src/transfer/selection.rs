//! Streaming object selection for current desired state and Git history.

use super::RemoteCopy;
use crate::desired_view::DesiredView;
use crate::history::HistoryError;
use crate::path_policy::ResolvedRemote;
use crate::remote_catalog::RemoteId;
use crate::repository::Repository as Repo;
use gat_core::history::HistorySelection;
use gat_core::lexical_path::{GatPath, GatPathRef};
use gat_core::lock::{EntryRef, LockDomainError, LockEntry};
use gat_core::oid::Oid;
use gat_core::selection::Selection;
use std::cell::Cell;
use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};

/// One demand per destination and OID. Current selections arrive in
/// strictly increasing path order, so the pinned ledger can answer
/// questions about paths that have already left the window. Historical
/// snapshots have no such index and can revisit paths in any order.
pub struct ObjectDemand<'a, K> {
    earlier: Option<gat_io::EarlierCopies<'a>>,
    /// Whether repeated paths of the current selection earn file credits.
    current: bool,
    first: HashMap<Oid, K>,
    recent: HashSet<(Oid, K)>,
    overflow_objects: usize,
}

impl<'a, K: Copy + Eq + std::hash::Hash> ObjectDemand<'a, K> {
    // Keep the first destinations stable. Clearing them all at once makes
    // a second pass over the same IDs pay for an index seek per object.
    // Reserve room for nearby repeats even after that table fills.
    const WINDOW: usize = 96 * 1024;
    const FIRST_LIMIT: usize = Self::WINDOW - 4096;

    #[must_use]
    pub fn new(current: Option<DesiredView<'a>>, selection: &'a Selection) -> Self {
        Self {
            current: current.is_some(),
            earlier: current.map(|view| view.earlier_copies(selection)),
            first: HashMap::new(),
            recent: HashSet::new(),
            overflow_objects: 0,
        }
    }

    /// For current paths without an index of the ledger. Remembers every
    /// admitted object instead.
    #[must_use]
    pub fn unindexed() -> Self {
        Self {
            earlier: None,
            current: true,
            first: HashMap::new(),
            recent: HashSet::new(),
            overflow_objects: 0,
        }
    }

    /// The number of distinct admitted objects, independent of routing.
    #[must_use]
    pub fn objects(&self) -> usize {
        self.first.len() + self.overflow_objects
    }

    /// Offer an eligible path in selection order. Resolve a previous
    /// path only on an indexed hit, using the same scope and routing as
    /// for the current one. Excluded paths have no destination.
    fn admit<E: From<crate::RepositoryStateError>>(
        &mut self,
        object: EntryRef<'_>,
        destination: K,
        mut resolve: impl FnMut(GatPathRef<'_>) -> Result<Option<K>, E>,
    ) -> Result<bool, E> {
        let oid = object.oid;
        if self.first.len() + self.recent.len() >= Self::WINDOW
            && let Some(earlier) = &mut self.earlier
        {
            // Only a new object or destination needs room. Evicting on a hit would
            // turn the rest of a repeated window into ledger lookups.
            if self.first.get(&oid) == Some(&destination)
                || self.recent.contains(&(oid, destination))
            {
                return Ok(false);
            }
            for (oid, _) in self.recent.drain() {
                earlier.remember(&oid);
            }
        }
        let retain = self.earlier.is_none() || self.first.len() < Self::FIRST_LIMIT;
        let mut new_object = match self.first.entry(oid) {
            Entry::Vacant(slot) if retain => {
                slot.insert(destination);
                return Ok(true);
            }
            Entry::Occupied(first) if *first.get() == destination => return Ok(false),
            Entry::Occupied(_) => false,
            Entry::Vacant(_) => true,
        };
        if !self.recent.insert((oid, destination)) {
            return Ok(false);
        }
        if let Some(earlier) = &mut self.earlier {
            let mut admit = Ok(true);
            earlier
                .visit(oid, object.path, |path| {
                    admit = resolve(path).map(|key| {
                        new_object &= key.is_none();
                        key != Some(destination)
                    });
                    matches!(admit, Ok(true))
                })
                .map_err(crate::RepositoryStateError::read)?;
            if !admit? {
                return Ok(false);
            }
            // A different destination can request this object before the
            // next eviction. Only the index can find its first route.
            if new_object {
                earlier.remember(&oid);
                self.overflow_objects += 1;
            }
        }
        Ok(true)
    }
}

/// A remote copy has one owner. Only current paths waiting for that
/// copy contribute additional file credits. Historical walks count each
/// distinct destination and object once across all revisions.
#[derive(Debug)]
pub enum CopyRequest {
    First(RemoteCopy),
    SharedPath { oid: Oid, destination: RemoteId },
    RepeatedHistory,
}

impl ObjectDemand<'_, RemoteId> {
    /// Resolve a current or historical entry to its destination's demand.
    pub fn route<E: From<crate::RepositoryStateError>>(
        &mut self,
        object: LockEntry<'_>,
        remote: ResolvedRemote,
        resolve: impl FnMut(GatPathRef<'_>) -> Result<Option<RemoteId>, E>,
    ) -> Result<CopyRequest, E> {
        let entry = object.as_borrowed();
        let destination = remote.id();
        if self.admit(entry, destination, resolve)? {
            Ok(CopyRequest::First(RemoteCopy::new(
                entry.oid,
                object.into_owned().path,
                remote,
            )))
        } else if self.current {
            Ok(CopyRequest::SharedPath {
                oid: entry.oid,
                destination,
            })
        } else {
            Ok(CopyRequest::RepeatedHistory)
        }
    }
}

impl ObjectDemand<'_, ()> {
    /// All selected paths share one local cache, regardless of route.
    pub fn request(&mut self, object: EntryRef<'_>) -> Result<bool, crate::RepositoryStateError> {
        self.admit(object, (), |_| Ok(Some(())))
    }

    /// Walk history only after all current paths. An object evicted during
    /// the current walk can still be found in the pinned selection. Retain
    /// only additional historical objects, whose names have no such index.
    pub fn request_historical(&mut self, oid: Oid) -> Result<bool, crate::RepositoryStateError> {
        let Entry::Vacant(slot) = self.first.entry(oid) else {
            return Ok(false);
        };
        if self.recent.contains(&(oid, ())) {
            return Ok(false);
        }
        if let Some(earlier) = &self.earlier
            && earlier
                .contains(oid)
                .map_err(crate::RepositoryStateError::read)?
        {
            return Ok(false);
        }
        slot.insert(());
        Ok(true)
    }
}

/// Visit entries from committed history or the current desired view.
/// Returns whether the selected history is shallow. Historical paths can
/// stay borrowed until a destination needs a representative.
pub fn visit_transfer_entries<E>(
    repo: &Repo,
    current: DesiredView<'_>,
    history: Option<&HistorySelection>,
    selection: &Selection,
    mut visit: impl FnMut(LockEntry<'_>) -> Result<(), E>,
) -> Result<bool, E>
where
    E: From<HistoryError>
        + From<LockDomainError>
        + From<crate::RepositoryStateError>
        + From<crate::RepositoryError>,
{
    if let Some(history) = history {
        visit_history_entries(repo, history, selection, |entry| visit(entry.into()))
    } else {
        current.visit_entries(selection, visit)?;
        Ok(false)
    }
}

/// Lend historical matches so callers can discard repeated objects before owning paths.
#[doc(hidden)]
pub fn visit_history_entries<E>(
    repo: &Repo,
    history: &HistorySelection,
    selection: &Selection,
    mut sink: impl FnMut(EntryRef<'_>) -> Result<(), E>,
) -> Result<bool, E>
where
    E: From<HistoryError> + From<LockDomainError> + From<crate::RepositoryError>,
{
    let coverage = repo.visit_history_lock_files::<E>(history, |file| {
        for entry in file.selected_entries(Some(selection)) {
            sink(entry)?;
        }
        Ok(())
    })?;
    Ok(coverage.is_shallow())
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
    /// A group can finish only after its first path was admitted, exactly
    /// once.
    pending: Cell<usize>,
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
                    pending: Cell::new(0),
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
                        (i == group.first).then(|| group.pending.get() as u64)
                    }
                    None => seen.insert(oid).then_some(1),
                }?;
                Some((path, *oid, count))
            })
    }

    pub(super) fn credit(&self, oid: &Oid) {
        if let Some(groups) = &self.groups {
            groups[oid].pending.set(0);
        }
    }

    /// Only a stopped transfer needs the original per-path breakdown.
    pub(crate) fn credits(&self) -> impl Iterator<Item = bool> {
        self.groups.iter().flat_map(|groups| {
            self.files
                .iter()
                .map(|(_, oid)| groups[oid].pending.get() == 0)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_harness::{TestRepo, git_repo, repository};
    use gat_core::lock::{Entry, LockShardLevels};
    use gat_io::StateStore;

    fn oid(n: usize) -> Oid {
        let mut bytes = [0; 32];
        bytes[..4].copy_from_slice(&u32::try_from(n).unwrap().to_le_bytes());
        Oid::from_bytes(bytes)
    }

    fn ledger<const N: usize>(tmp: &TestRepo, rows: [(&str, Oid); N]) -> StateStore {
        let repo = repository(tmp.path());
        let mut store = StateStore::open(repo.layout()).unwrap();
        let entries = rows.map(|(name, oid)| Entry {
            path: GatPath::parse_canonical(name).unwrap(),
            oid,
        });
        store
            .upsert_desired_for_test(&entries, LockShardLevels::FLAT)
            .unwrap();
        store
    }

    // Leave room for one real request before eviction. The filler IDs
    // never recur, so only the paths under test need ledger rows.
    fn prime_window<K: Copy + Eq + std::hash::Hash>(demand: &mut ObjectDemand<'_, K>, key: K) {
        let window = ObjectDemand::<K>::WINDOW;
        let first = ObjectDemand::<K>::FIRST_LIMIT;
        demand.first.extend((1..=first).map(|id| (oid(id), key)));
        demand
            .recent
            .extend((first + 1..window).map(|id| (oid(id), key)));
        demand.overflow_objects = demand.recent.len();
    }

    #[test]
    fn history_owns_one_representative_per_destination() {
        use crate::transfer::fixtures;
        use gat_core::lock::test_probes;
        use gat_core::progress::NoopProgress;

        let storage = tempfile::tempdir().unwrap();
        let remotes = ["one", "two"].map(|name| {
            (
                name,
                test_support_git::file_remote_url(&storage.path().join(name)),
            )
        });
        let (_tmp, repo) = fixtures::repository(&remotes);
        let operation =
            crate::acquire_operation_without_desired_state(&repo, &NoopProgress).unwrap();
        let selection = Selection::root();
        let mut demand = ObjectDemand::new(None, &selection);
        let before = test_probes::owned_entries();
        for (name, destination, first) in [
            ("a", "one", true),
            ("b", "one", false),
            ("c", "two", true),
            ("d", "two", false),
        ] {
            let entry = EntryRef {
                path: GatPathRef::parse_canonical(name).unwrap(),
                oid: oid(0),
            };
            let request = demand
                .route::<crate::RepositoryStateError>(
                    entry.into(),
                    fixtures::resolved(&operation, destination),
                    |_| unreachable!("historical selection has no desired index"),
                )
                .unwrap();
            match request {
                CopyRequest::First(copy) if first => assert_eq!(copy.representative_path, name),
                CopyRequest::RepeatedHistory if !first => {}
                _ => panic!("unexpected admission for {name} via {destination}"),
            }
        }
        assert_eq!(demand.objects(), 1);
        assert_eq!(test_probes::owned_entries() - before, 2);
    }

    #[test]
    fn current_demand_is_bounded_and_rechecks_eligibility_and_routes_after_eviction() {
        let tmp = git_repo();
        let window = ObjectDemand::<u8>::WINDOW;
        let store = ledger(
            &tmp,
            [
                ("a/mounted", oid(0)),
                ("b/first", oid(0)),
                ("c/other", oid(window)),
                ("d/second", oid(0)),
                ("e/first", oid(0)),
                ("f/second", oid(0)),
            ],
        );

        let view = DesiredView::new(&store);
        let scope = Selection::root();
        let mut demand = ObjectDemand::new(Some(view), &scope);
        prime_window(&mut demand, 1_u8);
        let route = |path: GatPathRef<'_>| match path.as_str() {
            "a/mounted" => None,
            "d/second" | "f/second" => Some(2_u8),
            _ => Some(1_u8),
        };
        let mut admitted = Vec::new();
        view.visit_entries::<crate::RepositoryStateError>(&scope, |object| {
            let Some(destination) = route(object.as_borrowed().path) else {
                return Ok(());
            };
            let first = demand.admit::<crate::RepositoryStateError>(
                object.as_borrowed(),
                destination,
                |p| Ok(route(p)),
            )?;
            if object.as_borrowed().oid == oid(0) && first {
                admitted.push(object.into_owned().path);
            }
            assert!(demand.first.len() + demand.recent.len() <= window);
            Ok(())
        })
        .unwrap();
        assert_eq!(demand.objects(), window + 1);
        assert_eq!(admitted, ["b/first", "d/second"]);
    }

    #[test]
    fn first_routes_survive_eviction_and_overflow_routes_share_one_object() {
        let tmp = git_repo();
        let window = ObjectDemand::<u8>::WINDOW;
        let store = ledger(
            &tmp,
            [
                ("a", oid(0)), // Last retained first route.
                ("b", oid(0)), // Second route fills the remaining space.
                ("b-first", oid(0)),
                ("b-second", oid(0)),
                ("c", oid(window)), // First overflow route after eviction.
                ("d", oid(0)),      // Still retained.
                ("e", oid(0)),      // Second route needs the index.
                ("f", oid(window)), // Same overflow object on another route.
                ("g", oid(window)),
            ],
        );
        let view = DesiredView::new(&store);
        let scope = Selection::root();
        let mut demand = ObjectDemand::new(Some(view), &scope);
        prime_window(&mut demand, 1_u8);
        demand.first.remove(&oid(1));

        let route = |p: GatPathRef<'_>| match p.as_str() {
            "b" | "b-second" | "e" | "f" | "g" => 2,
            _ => 1,
        };
        let mut admitted = Vec::new();
        view.visit_entries::<crate::RepositoryStateError>(&scope, |object| {
            let path = object.as_borrowed().path;
            if demand.admit::<crate::RepositoryStateError>(
                object.as_borrowed(),
                route(path),
                |previous| {
                    assert!(
                        !matches!(path.as_str(), "b-first" | "b-second" | "d"),
                        "route for {path:?} should still be in the window"
                    );
                    Ok(Some(route(previous)))
                },
            )? {
                admitted.push(object.into_owned().path);
            }
            assert!(demand.first.len() + demand.recent.len() <= window);
            Ok(())
        })
        .unwrap();
        assert_eq!(admitted, ["a", "b", "c", "f"]);
        assert_eq!(demand.objects(), window);
    }

    #[test]
    fn historical_fetch_recognizes_evicted_current_objects_and_unselected_copies() {
        let tmp = git_repo();
        let scope = Selection::from_scope_patterns(
            gat_core::lexical_path::GatSubpath::Path(GatPath::parse_canonical("data").unwrap()),
            Vec::new(),
            Vec::new(),
        );
        let window = ObjectDemand::<()>::WINDOW;
        let historical = Oid::from_bytes({
            let mut bytes = [0; 32];
            bytes[31] = 1; // Shares the prefix and all filter positions with data/a.
            bytes
        });
        let store = ledger(
            &tmp,
            [
                ("data/a", oid(0)),
                ("data/b", oid(window)),
                ("outside", historical),
            ],
        );
        let view = DesiredView::new(&store);
        let mut demand = ObjectDemand::new(Some(view), &scope);
        prime_window(&mut demand, ());
        view.visit_entries::<crate::RepositoryStateError>(&scope, |object| {
            assert!(demand.request(object.as_borrowed())?);
            Ok(())
        })
        .unwrap();
        assert_eq!(demand.recent.len(), 1);
        assert!(!demand.request_historical(oid(0)).unwrap());
        assert!(!demand.request_historical(oid(window)).unwrap());
        assert!(demand.request_historical(historical).unwrap());
        assert!(!demand.request_historical(historical).unwrap());
        assert_eq!(demand.objects(), window + 2);
        assert_eq!(demand.first.len(), ObjectDemand::<()>::FIRST_LIMIT + 1);
    }
}
