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

use crate::operation::Operation;
use crate::operation_config::OperationConfig;
use crate::repo_snapshot::RepoSnapshotError;
use crate::repository::{PinnedConfig, Repository, RepositoryError};
use gat_core::config::Config;
use gat_core::lock::{Entry, LockEntry};
use gat_core::oid::Oid;
use gat_core::progress::ProgressHandle;
use gat_core::selection::Selection;
use gat_io::{LiveLockOids, LockStore, ObservedDesired, ValidatedLock};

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
    lock: ValidatedLock,
}

impl<'repo> ObservedOperation<'repo> {
    /// # Errors
    /// Fails if the repository cannot be observed or its configuration does
    /// not compile.
    pub fn observe(repo: &'repo Repository) -> Result<Self> {
        Self::observe_with(repo, |config| crate::session::Session::new(repo, config))
    }

    /// As [`Self::observe`], with small limits so that tests can exceed them
    /// without large fixtures.
    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    pub fn observe_with_limits(
        repo: &'repo Repository,
        limits: crate::limits::ExecutionLimits,
    ) -> Result<Self> {
        Self::observe_with(repo, |config| {
            crate::session::Session::for_repository(repo, config, limits)
        })
    }

    fn observe_with(
        repo: &'repo Repository,
        session: impl FnOnce(&Config) -> crate::session::Session,
    ) -> Result<Self> {
        // The rows are read throughout network I/O, when the mirror may well
        // be rewritten, so they come from the lock.
        let (config, (identity, lock)) = observe(repo, |_| {
            ObservedDesired::read_lock(repo.layout()).map_err(lock_error)
        })?;
        let config = OperationConfig::compile(repo, config).map_err(RepoSnapshotError::from)?;
        let session = session(config.config());
        Ok(Self {
            operation: Operation::new(repo, config, identity, session),
            lock,
        })
    }

    #[must_use]
    pub const fn operation(&self) -> &Operation<'repo> {
        &self.operation
    }

    /// Borrows a remote-presence check together with the rows to check.
    pub fn presence_check(
        &mut self,
        progress: ProgressHandle,
    ) -> (crate::PresenceCheck<'_>, &ValidatedLock) {
        let check = crate::PresenceCheck::new(self.operation.transfer_services(), progress);
        (check, &self.lock)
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

    /// Stream the selected tracked entries in path order. `config` is the one
    /// that chose the selection, if any did.
    ///
    /// # Errors
    /// Returns the first error from `visit`, or a failure to observe the lock.
    pub fn visit_current_entries<E: From<RepoSnapshotError>>(
        &self,
        selection: &Selection,
        config: Option<&PinnedConfig>,
        mut visit: impl FnMut(LockEntry<'_>) -> std::result::Result<(), E>,
    ) -> std::result::Result<(), E> {
        let selected = (!selection.is_unrestricted()).then_some(selection);
        // Reading all of a flat lock is faster than reading it from the mirror,
        // but opening every file of a sharded one is not.
        let read = || {
            let found = (selected.is_some() || LockStore::is_directory(self.layout()))
                .then(|| self.mirrored_entries(selection))
                .flatten();
            let lock = match found {
                Some(_) => ValidatedLock::default(),
                None => LockStore::read_repository(self.layout()).map_err(lock_error)?,
            };
            Ok((found, lock))
        };
        let (found, lock) = until_settled(self, || read_between_mounts(self, read))?;
        if let Some(config) = config
            && !is_current(self, config)?
        {
            return Err(changed().into());
        }
        for row in found.into_iter().flatten() {
            visit(row.into())?;
        }
        lock.ordered_entries(selected)
            .try_for_each(|row| visit(row.into()))
    }

    /// The mirror's rows count only once it proves unchanged, so they cannot be
    /// streamed.
    fn mirrored_entries(&self, selection: &Selection) -> Option<Vec<Entry>> {
        let mirror = ObservedDesired::from_mirror(self.layout())?;
        let mut found = Vec::new();
        mirror
            .visit_entries::<gat_io::StateStoreError>(selection, |row| {
                found.push(row.into_owned());
                Ok(())
            })
            .ok()?;
        mirror.is_intact().then_some(found)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::RepoSnapshotErrorKind;
    use std::cell::Cell;

    fn save(repo: &Repository, auto_fetch: bool) {
        let mut config = Config::default();
        config.sync.auto_fetch = Some(auto_fetch);
        repo.write_config_fixture(&config).unwrap();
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
