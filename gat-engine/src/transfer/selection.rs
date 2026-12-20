//! Streaming object selection for current desired state and Git history.

use super::RemoteCopy;
use crate::desired_view::DesiredView;
use crate::history::HistoryError;
use crate::path_policy::ResolvedRemote;
use crate::remote_catalog::RemoteId;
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

/// One demand per destination and OID. Current selections arrive in
/// strictly increasing path order, so the pinned ledger can answer
/// questions about paths that have already left the window. Historical
/// snapshots have no such index and can revisit paths in any order.
pub struct ObjectDemand<'a, K> {
    earlier: Option<gat_io::EarlierCopies<'a>>,
    first: HashMap<Oid, K>,
    other: HashSet<(Oid, K)>,
    objects: usize,
}

impl<'a, K: Copy + Eq + std::hash::Hash> ObjectDemand<'a, K> {
    // Keep repeated selections local up to 3 MiB of OID payload. Beyond
    // that, the same storage is reused and SQLite resolves older copies.
    const WINDOW: usize = 96 * 1024;

    #[must_use]
    pub fn new(current: Option<DesiredView<'a>>, selection: &'a Selection) -> Self {
        Self {
            earlier: current.map(|view| view.earlier_copies(selection)),
            first: HashMap::new(),
            other: HashSet::new(),
            objects: 0,
        }
    }

    /// The number of distinct admitted objects, independent of routing.
    #[must_use]
    pub const fn objects(&self) -> usize {
        self.objects
    }

    /// Offer an eligible path in selection order. Resolve a previous
    /// path only on an indexed hit, using the same scope and routing as
    /// for the current one. Excluded paths have no destination.
    fn admit<E: From<crate::RepositoryStateError>>(
        &mut self,
        object: &SelectedObject,
        destination: K,
        mut resolve: impl FnMut(&GatPath) -> Result<Option<K>, E>,
    ) -> Result<bool, E> {
        if self.first.len() + self.other.len() >= Self::WINDOW
            && let Some(earlier) = &mut self.earlier
        {
            earlier.remember(self.first.keys());
            self.first.clear();
            self.other.clear();
        }
        let oid = object.oid;
        let mut new_object = match self.first.entry(oid) {
            std::collections::hash_map::Entry::Vacant(slot) => {
                slot.insert(destination);
                true
            }
            std::collections::hash_map::Entry::Occupied(first) => {
                if *first.get() == destination || !self.other.insert((oid, destination)) {
                    return Ok(false);
                }
                false
            }
        };
        if let Some(earlier) = &self.earlier {
            let mut admit = Ok(true);
            earlier
                .visit(oid, &object.representative_path, |path| {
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
        }
        self.objects += usize::from(new_object);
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
        object: SelectedObject,
        remote: ResolvedRemote,
        resolve: impl FnMut(&GatPath) -> Result<Option<RemoteId>, E>,
    ) -> Result<CopyRequest, E> {
        let oid = object.oid;
        let destination = remote.id();
        if self.admit(&object, destination, resolve)? {
            Ok(CopyRequest::First(RemoteCopy::new(
                oid,
                object.representative_path,
                remote,
            )))
        } else if self.earlier.is_some() {
            Ok(CopyRequest::SharedPath { oid, destination })
        } else {
            Ok(CopyRequest::RepeatedHistory)
        }
    }
}

impl ObjectDemand<'_, ()> {
    /// All selected paths share one local cache, regardless of route.
    pub fn request(
        &mut self,
        object: &SelectedObject,
    ) -> Result<bool, crate::RepositoryStateError> {
        self.admit(object, (), |_| Ok(Some(())))
    }

    /// Walk history only after all current paths. An object evicted during
    /// the current walk can still be found in the pinned selection. Retain
    /// only additional historical objects, whose names have no such index.
    pub fn request_historical(&mut self, oid: Oid) -> Result<bool, crate::RepositoryStateError> {
        let std::collections::hash_map::Entry::Vacant(slot) = self.first.entry(oid) else {
            return Ok(false);
        };
        if let Some(earlier) = &self.earlier
            && earlier
                .contains(oid)
                .map_err(crate::RepositoryStateError::read)?
        {
            return Ok(false);
        }
        slot.insert(());
        self.objects += 1;
        Ok(true)
    }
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

#[cfg(test)]
mod tests {
    use super::*;
    use gat_core::lock::{Entry, LockShardLevels};
    use gat_io::StateStore;

    fn oid(n: usize) -> Oid {
        let mut bytes = [0; 32];
        bytes[..4].copy_from_slice(&u32::try_from(n).unwrap().to_le_bytes());
        Oid::from_bytes(bytes)
    }

    // Leave room for one real request before eviction. The filler IDs
    // never recur, so only the paths under test need ledger rows.
    fn prime_window<K: Copy + Eq + std::hash::Hash>(demand: &mut ObjectDemand<'_, K>, key: K) {
        let window = ObjectDemand::<K>::WINDOW;
        demand.first.extend((1..window).map(|id| (oid(id), key)));
        demand.objects = window - 1;
    }

    #[test]
    fn current_demand_is_bounded_and_rechecks_eligibility_and_routes_after_eviction() {
        let tmp = crate::test_harness::git_repo();
        let repo = crate::test_harness::repository(tmp.path());
        let mut store = StateStore::open(repo.layout()).unwrap();
        let row = |name: &str, id| Entry {
            path: GatPath::parse_canonical(name).unwrap(),
            oid: oid(id),
        };
        let window = ObjectDemand::<u8>::WINDOW;
        let entries = [
            row("a/mounted", 0),
            row("b/first", 0),
            row("c/other", window),
            row("d/second", 0),
            row("e/first", 0),
            row("f/second", 0),
        ];
        store
            .upsert_desired_for_test(&entries, LockShardLevels::FLAT)
            .unwrap();

        let view = DesiredView::new(&store);
        let scope = Selection::root();
        let mut demand = ObjectDemand::new(Some(view), &scope);
        prime_window(&mut demand, 1_u8);
        let route = |path: &GatPath| match path.as_str() {
            "a/mounted" => None,
            "d/second" | "f/second" => Some(2_u8),
            _ => Some(1_u8),
        };
        let mut admitted = Vec::new();
        visit_current_state_objects::<crate::RepositoryStateError>(view, &scope, |object| {
            let Some(destination) = route(&object.representative_path) else {
                return Ok(());
            };
            let first = demand
                .admit::<crate::RepositoryStateError>(&object, destination, |p| Ok(route(p)))?;
            if object.oid == oid(0) && first {
                admitted.push(object.representative_path);
            }
            assert!(demand.first.len() + demand.other.len() <= window);
            Ok(())
        })
        .unwrap();
        assert_eq!(demand.objects(), window + 1);
        assert_eq!(admitted, ["b/first", "d/second"]);
    }

    #[test]
    fn historical_fetch_recognizes_evicted_current_objects_and_unselected_copies() {
        let tmp = crate::test_harness::git_repo();
        let repo = crate::test_harness::repository(tmp.path());
        let mut store = StateStore::open(repo.layout()).unwrap();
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
        let entries = [
            ("data/a", oid(0)),
            ("data/b", oid(window)),
            ("outside", historical),
        ]
        .map(|(name, oid)| Entry {
            path: GatPath::parse_canonical(name).unwrap(),
            oid,
        });
        store
            .upsert_desired_for_test(&entries, LockShardLevels::FLAT)
            .unwrap();
        let view = DesiredView::new(&store);
        let mut demand = ObjectDemand::new(Some(view), &scope);
        prime_window(&mut demand, ());
        visit_current_state_objects::<crate::RepositoryStateError>(view, &scope, |object| {
            assert!(demand.request(&object)?);
            Ok(())
        })
        .unwrap();
        assert_eq!(demand.first.len(), 1);
        assert!(!demand.request_historical(entries[0].oid).unwrap());
        assert!(!demand.request_historical(entries[1].oid).unwrap());
        assert!(demand.request_historical(historical).unwrap());
        assert!(!demand.request_historical(historical).unwrap());
        assert_eq!(demand.objects(), window + 2);
        assert_eq!(demand.first.len(), 2);
    }
}
