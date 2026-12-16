//! Repository initialization capabilities for `gat init`.

use std::path::{Path, PathBuf};

use gat_core::managed_block;

use crate::repository::Repository;

pub use gat_core::git::ManagedHook;

/// Whether an idempotent initialization step changed its target.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IntegrationStatus {
    Changed,
    Unchanged,
}

/// Hooks changed by an install or uninstall operation.
#[derive(Debug, PartialEq, Eq)]
pub struct HookChanges {
    pub changed: Vec<ManagedHook>,
}

/// A resolved cache location retained as a typed engine result.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedCacheLocation(PathBuf);

impl ResolvedCacheLocation {
    pub(crate) const fn new(path: PathBuf) -> Self {
        Self(path)
    }

    /// The resolved host path for user-facing command output.
    ///
    /// Operational cache access remains inside the engine and I/O layers;
    /// this accessor exists only because `gat init` and `gat config get
    /// cache.location` deliberately display the resolved location.
    #[must_use]
    pub fn display_path(&self) -> &Path {
        &self.0
    }
}

/// Semantic initialization failure with its required diagnostic context.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InitializationErrorKind<'a> {
    OpenRepository { path: &'a Path },
    Read,
    NonUtf8Hook { path: &'a Path },
    Write,
    GitConfig,
    GitConfigLocked,
    ConfigScaffold,
    GatIgnoreScaffold,
}

/// Failure to converge repository initialization state. Its semantic view is
/// derived from the retained typed failure, so kind, context, and cause cannot
/// diverge.
#[derive(Debug)]
pub struct InitializationError(InitializationFailure);

#[derive(Debug)]
enum InitializationFailure {
    Git(gat_io::GitIntegrationError),
    ConfigScaffold(gat_io::ConfigWriteError),
    GatIgnoreScaffold(gat_io::AtomicError),
}

impl InitializationError {
    #[must_use]
    pub fn kind(&self) -> InitializationErrorKind<'_> {
        use gat_io::GitIntegrationErrorKind;
        match &self.0 {
            InitializationFailure::Git(source) => match source.kind() {
                GitIntegrationErrorKind::OpenRepository => {
                    InitializationErrorKind::OpenRepository {
                        path: source.path(),
                    }
                }
                GitIntegrationErrorKind::Read => InitializationErrorKind::Read,
                GitIntegrationErrorKind::NonUtf8 => InitializationErrorKind::NonUtf8Hook {
                    path: source.path(),
                },
                GitIntegrationErrorKind::Write => InitializationErrorKind::Write,
                GitIntegrationErrorKind::Config => InitializationErrorKind::GitConfig,
                GitIntegrationErrorKind::ConfigLocked => InitializationErrorKind::GitConfigLocked,
            },
            InitializationFailure::ConfigScaffold(_) => InitializationErrorKind::ConfigScaffold,
            InitializationFailure::GatIgnoreScaffold(_) => {
                InitializationErrorKind::GatIgnoreScaffold
            }
        }
    }

    #[must_use]
    pub fn filesystem_failure(&self) -> Option<crate::FilesystemFailureKind> {
        let kind = match &self.0 {
            InitializationFailure::Git(source) => source.io_kind(),
            InitializationFailure::ConfigScaffold(source) => match source {
                gat_io::ConfigWriteError::Write(source) => source.io_kind(),
                gat_io::ConfigWriteError::Serialize { .. } => None,
            },
            InitializationFailure::GatIgnoreScaffold(source) => source.io_kind(),
        };
        kind.map(crate::repository_access::classify_io_kind)
    }
}

impl From<gat_io::GitIntegrationError> for InitializationError {
    fn from(source: gat_io::GitIntegrationError) -> Self {
        Self(InitializationFailure::Git(source))
    }
}

impl From<gat_io::ConfigWriteError> for InitializationError {
    fn from(source: gat_io::ConfigWriteError) -> Self {
        Self(InitializationFailure::ConfigScaffold(source))
    }
}

impl std::fmt::Display for InitializationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.0 {
            InitializationFailure::Git(source) => std::fmt::Display::fmt(source, f),
            InitializationFailure::ConfigScaffold(_) => {
                f.write_str("creating the project gat.yaml failed")
            }
            InitializationFailure::GatIgnoreScaffold(_) => {
                f.write_str("creating the starter .gatignore failed")
            }
        }
    }
}

impl std::error::Error for InitializationError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match &self.0 {
            InitializationFailure::Git(source)
                if source.kind() == gat_io::GitIntegrationErrorKind::NonUtf8 =>
            {
                None
            }
            InitializationFailure::Git(source) => Some(source),
            InitializationFailure::ConfigScaffold(source) => Some(source),
            InitializationFailure::GatIgnoreScaffold(source) => Some(source),
        }
    }
}

/// One invocation-scoped handle for repository Git integration and init I/O.
pub struct InitializationService<'a> {
    repo: &'a Repository,
    git: gat_io::GitIntegration,
}

impl Repository {
    pub fn initialization(&self) -> Result<InitializationService<'_>, InitializationError> {
        let git = gat_io::GitIntegration::open(self.layout())?;
        Ok(InitializationService { repo: self, git })
    }

    /// Whether a live `gat.lock` exists, as in a clone of a repository that
    /// already uses Gat. One `lstat`; an unobservable lock reports `false`.
    #[must_use]
    pub fn tracks_content(&self) -> bool {
        gat_io::LockStore::repository_lock_present(self.layout()).unwrap_or(false)
    }

    /// Whether this repository tracks content in `gat.lock` but `gat init`
    /// never ran in this clone, leaving hooks and the merge driver unset.
    ///
    /// Costs one `lstat` and, only when a lock exists, one isolated
    /// repository open whose parsed local configuration supplies the answer.
    /// Advisory: any failure to observe either input reports `false` so a
    /// failed probe never adds output.
    #[must_use]
    pub fn git_integration_missing(&self) -> bool {
        self.tracks_content()
            && gat_io::GitIntegration::initialized_at(self.layout())
                .is_ok_and(|initialized| !initialized)
    }
}

impl InitializationService<'_> {
    /// Records that initialization converged, so later commands can tell a
    /// clone that never ran `gat init` from one that opted out of hooks or
    /// the merge driver.
    pub fn record_initialized(&self) -> Result<(), InitializationError> {
        self.git.record_initialized()?;
        Ok(())
    }

    pub fn install_merge_driver(&self) -> Result<IntegrationStatus, InitializationError> {
        self.git
            .install_merge_driver()
            .map(map_status)
            .map_err(InitializationError::from)
    }

    pub fn uninstall_merge_driver(&self) -> Result<IntegrationStatus, InitializationError> {
        self.git
            .uninstall_merge_driver()
            .map(map_status)
            .map_err(InitializationError::from)
    }

    /// Converges this clone's merge attributes on exactly the `wanted` ones.
    pub fn set_merge_attributes(
        &self,
        wanted: gat_io::MergeAttributes,
    ) -> Result<IntegrationStatus, InitializationError> {
        self.git
            .set_merge_attributes(wanted)
            .map(map_status)
            .map_err(InitializationError::from)
    }

    pub fn install_hooks(&self) -> Result<HookChanges, InitializationError> {
        let mut changed = Vec::new();
        for hook in ManagedHook::ALL {
            let existing = self.git.read_hook(hook)?.unwrap_or_default();
            let body = hook_body(hook);
            let updated = managed_block::upsert(&existing, &body);
            let updated = if existing.is_empty() {
                format!("#!/bin/sh\n{updated}")
            } else {
                updated
            };
            if updated == existing {
                continue;
            }
            self.git.write_hook(hook, &updated)?;
            changed.push(hook);
        }
        Ok(HookChanges { changed })
    }

    pub fn uninstall_hooks(&self) -> Result<HookChanges, InitializationError> {
        let mut changed = Vec::new();
        for hook in ManagedHook::ALL {
            let Some(existing) = self.git.read_hook(hook)? else {
                continue;
            };
            let Some(updated) = managed_block::remove(&existing) else {
                continue;
            };
            let rest_is_empty = updated
                .lines()
                .all(|line| line.trim().is_empty() || line.trim() == "#!/bin/sh");
            if rest_is_empty {
                self.git.remove_hook(hook)?;
            } else {
                self.git.write_hook(hook, &updated)?;
            }
            changed.push(hook);
        }
        Ok(HookChanges { changed })
    }

    pub fn create_project_config_if_absent(
        &self,
        config: &gat_core::config::Config,
    ) -> Result<bool, InitializationError> {
        gat_io::ConfigStore::create_project_if_absent(self.repo.layout(), config)
            .map_err(InitializationError::from)
    }

    /// Writes `contents` as the repository's `.gatignore` unless it has
    /// one, and returns whether it was written.
    pub fn create_gatignore_if_absent(&self, contents: &str) -> Result<bool, InitializationError> {
        gat_io::GatIgnore::create_if_absent(self.repo.layout(), contents)
            .map_err(|source| InitializationError(InitializationFailure::GatIgnoreScaffold(source)))
    }

    pub fn initialize_cache(&self) -> Result<ResolvedCacheLocation, crate::RepositoryError> {
        let root = self.repo.resolved_cache_root()?;
        Ok(ResolvedCacheLocation::new(
            root.display_path().to_path_buf(),
        ))
    }
}

/// The managed block for `hook`. Git GUIs and IDEs often run hooks without
/// the user's shell `PATH`; a missing `gat` then reports one line and leaves
/// the Git command and any user hook code after the block unaffected.
///
/// The notice is part of the persisted hook script, not gat output: it runs
/// precisely when no gat process exists to render wording, and init's
/// idempotence compares these exact bytes.
fn hook_body(hook: ManagedHook) -> String {
    format!(
        concat!(
            "if command -v gat >/dev/null 2>&1; then\n",
            "    gat hook {hook} \"$@\" || exit $?\n",
            "else\n",
            "    echo 'gat: not found on PATH; skipped automatic sync. ",
            "Run \"gat sync\" once gat is available.' >&2\n",
            "fi\n",
        ),
        hook = hook.as_str()
    )
}

const fn map_status(status: gat_io::GitIntegrationStatus) -> IntegrationStatus {
    match status {
        gat_io::GitIntegrationStatus::Changed => IntegrationStatus::Changed,
        gat_io::GitIntegrationStatus::Unchanged => IntegrationStatus::Unchanged,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hook_body_dispatches_only_when_gat_resolves_and_never_fails_otherwise() {
        for hook in ManagedHook::ALL {
            let body = hook_body(hook);
            let dispatch = format!("    gat hook {} \"$@\" || exit $?\n", hook.as_str());
            assert_eq!(body.matches(&dispatch).count(), 1, "{body}");
            assert_eq!(body.matches("exit").count(), 1, "{body}");
            assert!(body.starts_with("if command -v gat >/dev/null 2>&1; then\n"));
            assert!(body.ends_with("fi\n"));
            assert!(body.contains("not found on PATH"));
        }
    }
}
