//! Reading a repository without changing it.
//!
//! `status`, `diff`, `ls-files` and every preview create and write nothing
//! below `.gat`, so they work in a read-only repository. They take no lock
//! either: waiting for one would need the lock file, and a long command would
//! block them. Instead they read the configuration and `gat.lock`, then check
//! that both belong together.
//!
//! Only a mount change couples the two. Its journal exists from before the
//! first publication until after the last one, and an update replaces the
//! configuration file after it deletes the old rows and before it adds the new
//! ones. A lock read counts if no journal exists before or after it and no
//! configuration file was replaced meanwhile. If the configuration that was
//! read is unchanged at the end too, both belong together.

mod listing;

use crate::operation::Operation;
use crate::operation_config::OperationConfig;
use crate::repo_snapshot::RepoSnapshotError;
use crate::repository::{PinnedConfig, Repository, RepositoryError};
use gat_core::config::Config;
use gat_core::history::HistorySelection;
use gat_core::lock::{CanonicalDesiredIdentity, EntryBuffer, EntryRef};
use gat_core::oid::Oid;
use gat_core::progress::ProgressHandle;
use gat_core::selection::Selection;
use gat_io::{LiveLockOids, ObservedDesired, ValidatedLock};
use rayon::iter::Either;

const ATTEMPTS: usize = 3;

type Result<T> = std::result::Result<T, RepoSnapshotError>;

/// Observe the configuration with whatever `read` takes from `gat.lock`.
///
/// # Errors
/// Fails with a pending mount change, or if the configuration keeps changing.
pub(crate) fn observe<T>(
    repo: &Repository,
    read: impl Fn(&Config) -> Result<T>,
) -> Result<(Config, T)> {
    until_settled(repo, || {
        let config = pin_config(repo)?;
        let read = read_between_mounts(repo, || read(config.config()))?;
        Ok(match read {
            Some(value) if is_current(repo, &config)? => Some((config.effective, value)),
            _ => None,
        })
    })
}

/// Repeat an attempt that a concurrent change made void, which is `None`.
fn until_settled<T>(
    repo: &Repository,
    mut attempt: impl FnMut() -> Result<Option<T>>,
) -> Result<T> {
    for _ in 0..ATTEMPTS {
        repo.check_cancelled()?;
        if let Some(value) = attempt()? {
            return Ok(value);
        }
    }
    Err(changed())
}

/// `None` if a configuration file was replaced meanwhile.
fn read_between_mounts<T>(
    repo: &Repository,
    read: impl FnOnce() -> Result<T>,
) -> Result<Option<T>> {
    let before = repo.config_files();
    repo.mounts().require_settled()?;
    let value = read()?;
    repo.mounts().require_settled()?;
    Ok((before == repo.config_files()).then_some(value))
}

/// Visit every object that `gat.lock` tracks and that `lock` has not lent yet,
/// at least once. Never misses the rows that a concurrent mount update is about
/// to put back.
///
/// # Errors
/// Fails with a pending mount change, or if the configuration keeps changing.
pub(crate) fn visit_tracked_oids(
    repo: &Repository,
    lock: &mut LiveLockOids,
    mut visit: impl FnMut(Oid),
) -> Result<()> {
    until_settled(repo, || {
        read_between_mounts(repo, || lock.visit(&mut visit).map_err(lock_error))
    })
    .map(drop)
}

/// A mount change in progress explains an invalid configuration better than
/// the configuration does.
fn pin_config(repo: &Repository) -> std::result::Result<PinnedConfig, RepositoryError> {
    let config = repo
        .load_config_layers()
        .and_then(crate::ConfigLayers::into_pinned);
    repo.mounts().require_settled()?;
    config
}

fn is_current(repo: &Repository, config: &PinnedConfig) -> Result<bool> {
    match config.require_current(repo) {
        Ok(()) => Ok(true),
        Err(RepositoryError::ConfigurationChanged { .. }) => Ok(false),
        Err(error) => Err(error.into()),
    }
}

fn changed() -> RepoSnapshotError {
    crate::DesiredRevisionError::from(crate::StaleDesiredRevisionError).into()
}

fn lock_error(error: gat_io::LockError) -> RepoSnapshotError {
    crate::DesiredRevisionError::from(error).into()
}

/// An [`Operation`] over the live lock for a command that changes nothing,
/// such as `gat status --remote`. It can never be asked to reconcile.
pub struct ObservedOperation<'repo> {
    operation: Operation<'repo>,
    selection: Selection,
    rows: PresenceEntries<'repo, ObservedRows>,
}

/// A remote status check visits either the current selection or committed
/// history. The latter needs no working rows or open database cursor.
pub enum PresenceEntries<'repo, T> {
    Current(T),
    History(&'repo HistorySelection),
}

enum ObservedRows {
    Lock(ValidatedLock),
    Selected(EntryBuffer),
}

impl ObservedRows {
    /// An intact mirror already describes the live generation. If the
    /// mirror cannot establish it, validate the lock before remote work.
    fn identity(repo: &Repository) -> Result<CanonicalDesiredIdentity> {
        if let Some(current) = ObservedDesired::from_mirror(repo.layout())
            && current.is_intact()
        {
            return Ok(current.identity());
        }
        Self::read(repo, None).map(|(identity, _)| identity)
    }

    fn read(
        repo: &Repository,
        selection: Option<&Selection>,
    ) -> Result<(CanonicalDesiredIdentity, Self)> {
        // Never hold a live mirror across remote calls. Larger scopes can
        // stream straight from the validated lock.
        if let Some(selection) = selection
            && let Some((identity, entries)) =
                ObservedDesired::scoped_snapshot(repo.layout(), selection)
        {
            return Ok((identity, Self::Selected(entries)));
        }
        repo.check_cancelled()?;
        let (identity, lock) = ObservedDesired::read_lock(repo.layout()).map_err(lock_error)?;
        Ok((identity, Self::Lock(lock)))
    }

    fn entries(&self, selection: &Selection) -> impl Iterator<Item = EntryRef<'_>> {
        match self {
            Self::Lock(lock) => {
                let selected = (!selection.is_unrestricted()).then_some(selection);
                Either::Left(lock.ordered_entries(selected))
            }
            Self::Selected(entries) => Either::Right(entries.entries()),
        }
    }
}

impl<'repo> ObservedOperation<'repo> {
    /// Resolve a selection and its command-specific metadata against
    /// the same configuration that supplies routes and mount ownership.
    ///
    /// # Errors
    /// Fails if the selection, configuration or lock cannot be observed.
    pub fn observe<T, E: From<RepoSnapshotError>>(
        repo: &'repo Repository,
        history: Option<&'repo HistorySelection>,
        resolve: impl Fn(&Config) -> std::result::Result<(Selection, T), E>,
    ) -> std::result::Result<(Self, T), E> {
        Self::observe_with(repo, history, resolve, |config| {
            crate::session::Session::new(repo, config)
        })
    }

    /// As [`Self::observe`], with small limits so that tests can exceed them
    /// without large fixtures.
    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    pub fn observe_with_limits<T, E: From<RepoSnapshotError>>(
        repo: &'repo Repository,
        limits: crate::limits::ExecutionLimits,
        history: Option<&'repo HistorySelection>,
        resolve: impl Fn(&Config) -> std::result::Result<(Selection, T), E>,
    ) -> std::result::Result<(Self, T), E> {
        Self::observe_with(repo, history, resolve, |config| {
            crate::session::Session::for_repository(repo, config, limits)
        })
    }

    fn observe_with<T, E: From<RepoSnapshotError>>(
        repo: &'repo Repository,
        history: Option<&'repo HistorySelection>,
        resolve: impl Fn(&Config) -> std::result::Result<(Selection, T), E>,
        session: impl FnOnce(&Config) -> crate::session::Session,
    ) -> std::result::Result<(Self, T), E> {
        let (config, (resolved, identity, rows)) = observe(repo, |config| {
            let resolved = resolve(config);
            let (identity, rows) = if let Some(history) = history.filter(|_| resolved.is_ok()) {
                (
                    ObservedRows::identity(repo)?,
                    PresenceEntries::History(history),
                )
            } else {
                let selection = resolved.as_ref().ok().map(|(selection, _)| selection);
                let (identity, rows) = ObservedRows::read(repo, selection)?;
                (identity, PresenceEntries::Current(rows))
            };
            // A history walk with no matches might not yield a single row
            // at which the presence check could notice cancellation.
            repo.check_cancelled()?;
            Ok((resolved, identity, rows))
        })?;
        let config = OperationConfig::compile(repo, config).map_err(RepoSnapshotError::from)?;
        // A lock or configuration error takes precedence over an invalid
        // selection, as it does when observing the complete repository.
        let (selection, metadata) = resolved?;
        let session = session(config.config());
        let observed = Self {
            operation: Operation::new(repo, config, identity, session),
            selection,
            rows,
        };
        Ok((observed, metadata))
    }

    #[must_use]
    pub const fn operation(&self) -> &Operation<'repo> {
        &self.operation
    }

    /// Borrows a remote-presence check together with the rows to check.
    pub fn presence_check(
        &mut self,
        progress: ProgressHandle,
    ) -> (
        crate::PresenceCheck<'_>,
        &Selection,
        PresenceEntries<'_, impl Iterator<Item = EntryRef<'_>>>,
    ) {
        let check = crate::PresenceCheck::new(self.operation.transfer_services(), progress);
        let entries = match &self.rows {
            PresenceEntries::Current(rows) => {
                PresenceEntries::Current(rows.entries(&self.selection))
            }
            PresenceEntries::History(history) => PresenceEntries::History(history),
        };
        (check, &self.selection, entries)
    }
}

impl Repository {
    /// The configuration for a command that changes nothing.
    ///
    /// # Errors
    /// Fails with a pending mount change or an invalid configuration.
    pub fn observe_config(&self) -> std::result::Result<PinnedConfig, RepositoryError> {
        pin_config(self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::RepoSnapshotErrorKind;
    use crate::test_harness::entry;
    use gat_core::globs::GatGlobPattern;
    use gat_core::lexical_path::GatSubpath;
    use gat_core::lock::Lock;
    use gat_io::LockStore;
    use std::cell::Cell;

    fn save(repo: &Repository, auto_fetch: bool) {
        let mut config = Config::default();
        config.sync.auto_fetch = Some(auto_fetch);
        repo.write_config_fixture(&config).unwrap();
    }

    #[test]
    fn remote_selection_retries_with_the_configuration_and_keeps_its_own_rows() {
        let directory = crate::test_harness::test_repo();
        let repo = crate::test_harness::repository(directory.path());
        save(&repo, false);
        let lock = Lock {
            entries: vec![
                entry("a.txt", 1),
                entry("a/keep.bin", 2),
                entry("a/skip.bin", 3),
                entry("b/keep.bin", 4),
            ],
        };
        repo.publish_lock_fixture(&lock).unwrap();
        let identity = ObservedDesired::read_lock(repo.layout()).unwrap().0;
        let (observed, scope) = ObservedOperation::observe(&repo, None, |config| {
            let scope = if config.sync.auto_fetch == Some(true) {
                "a"
            } else {
                save(&repo, true);
                "b"
            };
            let selection = Selection::from_scope_patterns(
                GatSubpath::normalize(scope).unwrap(),
                vec![GatGlobPattern::parse("*.bin").unwrap()],
                vec![GatGlobPattern::parse("skip.*").unwrap()],
            );
            Ok::<_, RepoSnapshotError>((selection, scope))
        })
        .unwrap();
        assert_eq!(scope, "a");
        assert_eq!(observed.operation().desired_identity(), Some(identity));
        let PresenceEntries::Current(ObservedRows::Selected(rows)) = observed.rows else {
            panic!("a narrow scope should own the selected rows");
        };

        repo.publish_lock_fixture(&Lock::default()).unwrap();
        assert!(rows.entries().eq([lock.entries[1].as_borrowed()]));
    }

    #[test]
    fn cancellation_during_selection_stops_before_history_or_remote_work() {
        let history = HistorySelection::conservative_default();
        for source in [None, Some(&history)] {
            let directory = crate::test_harness::test_repo();
            let repo = crate::test_harness::repository(directory.path());
            repo.publish_lock_fixture(&Lock {
                entries: vec![entry("file.bin", 1)],
            })
            .unwrap();
            let result = ObservedOperation::observe(&repo, source, |_| {
                repo.cancellation.cancel();
                let path = GatSubpath::normalize("absent").unwrap();
                Ok::<_, RepoSnapshotError>((
                    Selection::from_scope_patterns(path, vec![], vec![]),
                    (),
                ))
            });
            assert!(matches!(
                result,
                Err(error) if error.kind() == &RepoSnapshotErrorKind::Cancelled
            ));
        }
    }

    #[test]
    fn remote_selection_keeps_the_last_row_on_both_sides_of_the_snapshot_limit() {
        let directory = crate::test_harness::test_repo();
        let repo = crate::test_harness::repository(directory.path());
        let lock = Lock {
            entries: (0..1_024)
                .map(|i| entry(&format!("dir/files/{i:04}"), 1))
                .chain([entry("dir/last", 2), entry("outside", 3)])
                .collect(),
        };
        repo.publish_lock_fixture(&lock).unwrap();

        for (scope, count) in [("dir/files", 1_024), ("dir", 1_025)] {
            let selection = Selection::from_scope_patterns(
                GatSubpath::normalize(scope).unwrap(),
                Vec::new(),
                Vec::new(),
            );
            let (_, rows) = ObservedRows::read(&repo, Some(&selection)).unwrap();
            assert_eq!(matches!(rows, ObservedRows::Selected(_)), count == 1_024);
            assert!(
                rows.entries(&selection).eq(lock.entries[..count]
                    .iter()
                    .map(gat_core::lock::Entry::as_borrowed))
            );
        }
    }

    #[test]
    fn remote_selection_bounds_candidate_reads_even_when_a_glob_rejects_the_prefix() {
        let directory = crate::test_harness::test_repo();
        let repo = crate::test_harness::repository(directory.path());
        let lock = Lock {
            entries: (0..1500)
                .map(|i| entry(&format!("dir/{i:04}"), 1))
                .collect(),
        };
        repo.publish_lock_fixture(&lock).unwrap();
        let reads = || gat_io::state_test_support::snapshot().candidate_rows;
        let before = reads();
        let (_, all) = ObservedRows::read(&repo, Some(&Selection::root())).unwrap();
        assert_eq!(reads(), before);
        assert_eq!(all.entries(&Selection::root()).count(), lock.entries.len());

        let narrow = Selection::from_scope_patterns(
            GatSubpath::Root,
            vec![
                GatGlobPattern::parse("dir/0001").unwrap(),
                GatGlobPattern::parse("dir/149*").unwrap(),
            ],
            vec![GatGlobPattern::parse("dir/1499").unwrap()],
        );
        let (_, included) = ObservedRows::read(&repo, Some(&narrow)).unwrap();
        assert!(matches!(included, ObservedRows::Selected(_)));
        assert_eq!(reads() - before, 11);
        assert!(
            included.entries(&narrow).eq(lock
                .entries
                .iter()
                .filter(|entry| narrow.matches(&entry.path))
                .map(gat_core::lock::Entry::as_borrowed))
        );

        let before = reads();
        let selection = Selection::from_scope_patterns(
            GatSubpath::normalize("dir").unwrap(),
            vec![GatGlobPattern::parse("*499").unwrap()],
            vec![GatGlobPattern::parse("0*").unwrap()],
        );
        let (_, filtered) = ObservedRows::read(&repo, Some(&selection)).unwrap();
        assert!((1..lock.entries.len()).contains(&(reads() - before)));
        assert!(matches!(filtered, ObservedRows::Lock(_)));
        assert!(
            filtered
                .entries(&selection)
                .eq([lock.entries[1499].as_borrowed()])
        );

        repo.cancellation.cancel();
        assert!(matches!(
            ObservedRows::read(&repo, Some(&selection)),
            Err(error) if error.kind() == &RepoSnapshotErrorKind::Cancelled
        ));
    }

    #[test]
    fn a_configuration_change_during_the_lock_read_starts_over() {
        let directory = crate::test_harness::git_repo();
        let repo = crate::test_harness::repository(directory.path());
        save(&repo, false);
        let reads = Cell::new(0);
        let (config, seen) = observe(&repo, |config| {
            reads.set(reads.get() + 1);
            if reads.get() == 1 {
                save(&repo, true);
            }
            Ok(config.sync.auto_fetch)
        })
        .unwrap();
        assert_eq!(reads.get(), 2);
        assert_eq!(seen, Some(true));
        assert_eq!(config.sync.auto_fetch, seen);

        // One that never settles is an error, not a mixed answer.
        let error = observe(&repo, |config| {
            save(&repo, config.sync.auto_fetch != Some(true));
            Ok(())
        })
        .unwrap_err();
        assert_eq!(error.kind(), &RepoSnapshotErrorKind::Conflict);
    }

    #[test]
    fn a_mount_update_that_finishes_during_the_lock_read_starts_over() {
        let directory = crate::test_harness::git_repo();
        let repo = crate::test_harness::repository(directory.path());
        let publish = |oids: &[char]| {
            let mut lock = gat_core::lock::Lock::default();
            for oid in oids {
                lock.upsert(
                    gat_core::lexical_path::GatPath::parse_canonical(&format!("vendor/{oid}"))
                        .unwrap(),
                    Oid::from_hex(&oid.to_string().repeat(64)).unwrap(),
                );
            }
            repo.publish_lock_fixture(&lock).unwrap();
        };
        // The update deletes the mount's rows, and puts them back only after
        // the reader has seen the lock without them. The configuration has
        // the same contents and no journal is left.
        save(&repo, true);
        publish(&['a']);
        let finish_update = |oids: &[char]| {
            save(&repo, true);
            publish(oids);
        };
        let reads = Cell::new(0);
        let (_, seen) = observe(&repo, |_| {
            reads.set(reads.get() + 1);
            let seen = LockStore::read_repository(repo.layout()).map_err(lock_error)?;
            if reads.get() == 1 {
                finish_update(&['a', 'b']);
            }
            Ok(seen.len())
        })
        .unwrap();
        assert_eq!((reads.get(), seen), (2, 2));

        let mut kept = std::collections::HashSet::new();
        visit_tracked_oids(&repo, &mut LiveLockOids::new(repo.layout()), |oid| {
            if kept.is_empty() {
                finish_update(&['a', 'b', 'c']);
            }
            kept.insert(oid);
        })
        .unwrap();
        assert_eq!(kept.len(), 3);
    }

    #[test]
    fn a_mount_change_that_starts_during_the_lock_read_is_reported() {
        let directory = crate::test_harness::git_repo();
        let repo = crate::test_harness::repository(directory.path());
        let error = observe(&repo, |_| {
            // Its presence alone marks a mount change as unfinished.
            let local = directory.path().join(".gat");
            std::fs::create_dir(&local).unwrap();
            std::fs::write(local.join("mount-transaction.json"), "{}").unwrap();
            Ok(())
        })
        .unwrap_err();
        assert_eq!(error.kind(), &RepoSnapshotErrorKind::MountPending);
    }
}
