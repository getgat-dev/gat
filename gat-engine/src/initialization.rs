//! Repository initialization capabilities for `gat init`.

use std::path::{Path, PathBuf};

use gat_core::managed_block;

use crate::repository::Repository;

pub use gat_core::git::ManagedHook;
pub use gat_io::GitIntegrationStatus;

/// What installing Gat's hooks came to.
#[derive(Debug, PartialEq, Eq)]
pub enum HookInstallation {
    /// Every managed hook holds Gat's block; these had to change.
    Installed(Vec<ManagedHook>),
    /// `core.hooksPath` makes Git run hooks from `hooks_dir` instead of the
    /// repository's own directory. That one is typically versioned or shared
    /// between repositories, so nothing was installed.
    Overridden { hooks_dir: PathBuf },
    /// The existing hook at `path` is not a UTF-8 shell script, so it cannot
    /// hold Gat's block, and nothing was installed.
    Foreign { path: PathBuf },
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

    pub fn install_merge_driver(&self) -> Result<GitIntegrationStatus, InitializationError> {
        self.git
            .install_merge_driver()
            .map_err(InitializationError::from)
    }

    pub fn uninstall_merge_driver(&self) -> Result<GitIntegrationStatus, InitializationError> {
        self.git
            .uninstall_merge_driver()
            .map_err(InitializationError::from)
    }

    /// Converges this clone's merge attributes on exactly the `wanted` ones.
    pub fn set_merge_attributes(
        &self,
        wanted: gat_io::MergeAttributes,
    ) -> Result<GitIntegrationStatus, InitializationError> {
        self.git
            .set_merge_attributes(wanted)
            .map_err(InitializationError::from)
    }

    /// Installs Gat's block in every managed hook, or in none if Git would
    /// not run them or one of them cannot hold it.
    ///
    /// # Errors
    ///
    /// Fails if a hook cannot be read or written.
    pub fn install_hooks(&self) -> Result<HookInstallation, InitializationError> {
        if let Some(hooks_dir) = self.git.overriding_hooks_dir()? {
            return Ok(HookInstallation::Overridden { hooks_dir });
        }
        let mut updates = Vec::new();
        for hook in ManagedHook::ALL {
            let existing = self.git.read_hook(hook)?.unwrap_or_default();
            // A compiled hook, for example, is not text.
            let Some((existing, new_at)) = String::from_utf8(existing)
                .ok()
                .and_then(|hook| shell_body_start(&hook).map(|at| (hook, at)))
            else {
                return Ok(HookInstallation::Foreign {
                    path: self.git.hook_path(hook),
                });
            };
            let mut updated = managed_block::upsert(&existing, &hook_body(hook), new_at);
            if existing.is_empty() {
                updated.insert_str(0, "#!/bin/sh\n");
            }
            if updated != existing {
                updates.push((hook, updated));
            }
        }
        for (hook, updated) in &updates {
            self.git.write_hook(*hook, updated.as_bytes())?;
        }
        Ok(HookInstallation::Installed(
            updates.into_iter().map(|(hook, _)| hook).collect(),
        ))
    }

    /// Removes Gat's block from every managed hook and returns the changed ones.
    /// Any other hook stays as it is, whatever it is written in.
    pub fn uninstall_hooks(&self) -> Result<Vec<ManagedHook>, InitializationError> {
        let mut changed = Vec::new();
        for hook in ManagedHook::ALL {
            let Some(existing) = self.git.read_hook(hook)? else {
                continue;
            };
            let Some(updated) = managed_block::remove(&existing) else {
                continue;
            };
            let rest_is_empty = updated
                .split(|byte| *byte == b'\n')
                .map(<[u8]>::trim_ascii)
                .all(|line| line.is_empty() || line == b"#!/bin/sh");
            if rest_is_empty {
                self.git.remove_hook(hook)?;
            } else {
                self.git.write_hook(hook, &updated)?;
            }
            changed.push(hook);
        }
        Ok(changed)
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

/// Where a shell hook's own code starts, after any shebang line, or `None`
/// if another interpreter runs it. Git runs a hook without one through `sh`.
fn shell_body_start(hook: &str) -> Option<usize> {
    let Some(command) = hook.strip_prefix("#!") else {
        return Some(0);
    };
    let line = command.split_inclusive('\n').next().unwrap_or_default();
    let name = |word: &str| word.rsplit(['/', '\\']).next().map(str::to_owned);
    let mut words = line.split_whitespace();
    let mut interpreter = name(words.next()?)?;
    if interpreter == "env" {
        // `env` runs the first word that is neither an option nor a variable.
        interpreter = name(words.find(|word| !word.starts_with('-') && !word.contains('='))?)?;
    }
    let interpreter = interpreter.strip_suffix(".exe").unwrap_or(&interpreter);
    matches!(
        interpreter,
        "sh" | "ash" | "bash" | "dash" | "ksh" | "mksh" | "zsh"
    )
    .then_some("#!".len() + line.len())
}

/// The managed block for `hook`, which runs before any user code. Git GUIs and
/// IDEs often run hooks without the user's shell `PATH`; a missing `gat` then
/// reports one line and leaves the Git command unaffected.
///
/// A failing `gat` must not keep the user's code from running, even under
/// `sh -e`, so its status is reported to Git only once the script exits.
///
/// The notice is part of the persisted hook script, not gat output: it runs
/// precisely when no gat process exists to render wording, and init's
/// idempotence compares these exact bytes.
fn hook_body(hook: ManagedHook) -> String {
    format!(
        concat!(
            "if command -v gat >/dev/null 2>&1; then\n",
            "    gat hook {hook} \"$@\" || trap \"exit $?\" EXIT\n",
            "else\n",
            "    echo 'gat: not found on PATH; skipped automatic sync. ",
            "Run \"gat sync\" once gat is available.' >&2\n",
            "fi\n",
        ),
        hook = hook.as_str()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_shell_hooks_accept_the_block_right_after_their_shebang() {
        for shebang in [
            "",
            "#!/bin/sh\n",
            "#!/bin/sh -e\r\n",
            "#! /usr/bin/env bash\n",
            "#!/usr/bin/env -S LANG=C zsh -f\n",
            "#!C:\\Git\\bin\\bash.exe\n",
            "#!/bin/dash",
        ] {
            assert_eq!(
                shell_body_start(shebang),
                Some(shebang.len()),
                "{shebang:?}"
            );
            if shebang.ends_with('\n') {
                assert_eq!(
                    shell_body_start(&format!("{shebang}exit 0\n")),
                    Some(shebang.len())
                );
            }
        }
        for shebang in [
            "#!/usr/bin/env python3\n",
            "#!/usr/bin/node\n",
            "#!/usr/bin/fish\n",
            "#!/usr/bin/env\n",
            "#!\necho no interpreter\n",
        ] {
            assert_eq!(shell_body_start(shebang), None, "{shebang:?}");
        }
    }
}
