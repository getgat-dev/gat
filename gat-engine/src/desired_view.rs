//! Read-only desired-state view.
//!
//! [`DesiredView`] is the narrow capability through which route/ownership
//! planners (`push`, `fetch`, ...) read current desired rows. It borrows a
//! desired-state mirror refreshed in the same [`gat_io::RepoLock`]
//! acquisition as the paired [`crate::snapshot::Snapshot`], so both describe
//! the same `gat.lock` generation.
//!
//! [`DesiredView::visit_entries`] streams semantic entries through the caller's
//! typed error surface. Storage errors become [`crate::RepositoryStateError`];
//! callback errors retain their original type.

use crate::repository::Repository as Repo;
use gat_core::lock::LockEntry;
use gat_core::selection::Selection;
use gat_io::{DesiredQuery, StateStore, StateStoreError};

/// A read-only view over one operation's desired-state mirror that exposes
/// only visiting desired rows for a selection. The state store's
/// materialized-ledger reads and every write API stay unreachable through
/// this type.
#[derive(Clone, Copy)]
pub struct DesiredView<'a> {
    store: &'a StateStore,
}

impl<'a> DesiredView<'a> {
    /// Wrap an already-open, freshly refreshed store's desired-state reads.
    pub(crate) const fn new(store: &'a StateStore) -> Self {
        Self { store }
    }

    pub(crate) fn earlier_copies(self, selection: &'a Selection) -> gat_io::EarlierCopies<'a> {
        gat_io::EarlierCopies::new(self.store, selection)
    }

    pub(crate) fn recovery_sources(
        self,
        worktree: gat_io::WorktreeSource,
        selection: &'a Selection,
        eligible: impl FnMut(&gat_core::lexical_path::GatPath) -> bool + 'a,
    ) -> gat_io::RecoverySources<'a> {
        gat_io::RecoverySources::from_store(worktree, self.store, selection, eligible)
    }

    /// A rebuilt ledger requires the same validation here and at checkout.
    pub(crate) fn checkout_sources(
        self,
        worktree: gat_io::WorktreeSource,
        selection: &'a Selection,
        policy: crate::ReconciliationPolicy,
    ) -> gat_io::RecoverySources<'a> {
        let sources = self.recovery_sources(worktree, selection, |_| true);
        match policy
            .for_ledger(self.store.validation_required())
            .validation()
        {
            crate::Validation::Validate => sources.for_validation(),
            crate::Validation::TrustState => sources,
        }
    }

    /// Streams semantic desired entries matching `selection` into `visit`
    /// in path order without exposing the state store's query or cursor
    /// row types.
    ///
    /// # Errors
    /// Returns the first error from `visit` unchanged, or a state-read
    /// failure converted from [`crate::RepositoryStateError`].
    pub fn visit_entries<E>(
        &self,
        selection: &Selection,
        mut visit: impl FnMut(LockEntry<'_>) -> std::result::Result<(), E>,
    ) -> std::result::Result<(), E>
    where
        E: From<crate::RepositoryStateError>,
    {
        enum Bridge<E> {
            State(StateStoreError),
            Callback(E),
        }

        impl<E> From<StateStoreError> for Bridge<E> {
            fn from(error: StateStoreError) -> Self {
                Self::State(error)
            }
        }

        self.store
            .with_desired_rows(DesiredQuery::for_selection(selection), |rows| {
                rows.try_for_each(|row| visit(row).map_err(Bridge::Callback))
            })
            .map_err(|error| match error {
                Bridge::State(error) => E::from(crate::RepositoryStateError::read(error)),
                Bridge::Callback(error) => error,
            })
    }
}

/// Streams semantic entries from one freshly refreshed desired-state mirror
/// through an engine-owned error surface.
pub(crate) fn visit_current_desired_entries(
    repo: &Repo,
    selection: &Selection,
    mut visit: impl FnMut(LockEntry<'_>),
) -> Result<(), crate::RepositoryStateError> {
    let mut store = StateStore::open(repo.layout()).map_err(crate::RepositoryStateError::open)?;
    // Disjoint selection ranges can open separate statements during one listing.
    store
        .refresh_and_pin_desired_state(repo.layout())
        .map_err(|error| crate::RepositoryStateError::refresh(error.into()))?;
    DesiredView::new(&store).visit_entries::<crate::RepositoryStateError>(selection, |entry| {
        visit(entry);
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn current_entries_keep_one_generation_across_selected_ranges() {
        use gat_core::globs::GatGlobPattern;
        use gat_core::lexical_path::{GatPath, GatSubpath};
        use gat_core::lock::Lock;
        use gat_core::oid::Oid;

        let tmp = crate::test_harness::git_repo();
        let repo = crate::test_harness::repository(tmp.path());
        let mut original = Lock::default();
        for path in ["a/first", "z/last"] {
            original.upsert(
                GatPath::parse_canonical(path).unwrap(),
                Oid::from_bytes([1; 32]),
            );
        }
        repo.publish_lock_fixture(&original).unwrap();
        let selection = Selection::from_scope_patterns(
            GatSubpath::Root,
            ["a/**", "z/**"]
                .map(|pattern| GatGlobPattern::parse(pattern).unwrap())
                .into(),
            vec![],
        );
        let mut seen = Vec::new();
        repo.visit_current_desired_entries(&selection, |row| {
            seen.push(row.into_owned());
            if seen.len() == 1 {
                repo.publish_lock_fixture(&Lock::default()).unwrap();
            }
        })
        .unwrap();
        assert_eq!(seen, original.entries);
    }

    /// [`DesiredView::visit_entries`] must
    /// observe the same rows a direct [`StateStore::with_desired_rows`]
    /// call would, proving the narrower view is not silently missing rows.
    #[test]
    fn view_visits_the_same_rows_as_the_underlying_store() {
        use gat_core::lock::Entry;

        let tmp = crate::test_harness::git_repo();
        let repo = crate::test_harness::repository(tmp.path());
        let mut store = StateStore::open(repo.layout()).expect("open store");
        store
            .upsert_desired_for_test(
                &[Entry {
                    path: gat_core::lexical_path::GatPath::parse_canonical("a.bin").unwrap(),
                    oid: gat_core::oid::Oid::from_hex(&"0".repeat(64)).unwrap(),
                }],
                gat_core::lock::LockShardLevels::FLAT,
            )
            .unwrap();

        let mut seen = Vec::new();
        DesiredView::new(&store)
            .visit_entries(&Selection::default(), |row| {
                seen.push(row.into_owned().path);
                Ok::<(), crate::RepositoryStateError>(())
            })
            .unwrap();
        assert_eq!(seen, vec!["a.bin".to_string()]);
    }
}
