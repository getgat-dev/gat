//! Git repository discovery and semantic repository configuration access.

use gat_core::config::{Config, ConfigScope};
use gat_io::{AtomicError, ConfigurationLock, RepoLock};
use gat_io::{
    ConfigError, ConfigStore, ConfigWriteError, ScopedConfigError, ScopedConfigWriteError,
};
use std::path::PathBuf;

/// Typed failures from repository discovery and repo-local/global
/// `gat.yaml` path resolution and loading. `Config`'s own parsing/version
/// errors and mount/route validation surface here through
/// [`gat_io::ConfigError`]-carrying `#[source]`
/// fields (e.g. [`Self::ConfigLoad`], [`Self::InvalidEffectiveMounts`]).
#[derive(Debug, thiserror::Error)]
pub enum RepositoryError {
    #[error("operation cancelled")]
    Cancelled,
    #[error("could not recover pending mount changes before editing configuration")]
    PendingMountRecovery(#[source] Box<crate::MountWorkflowError>),
    /// Reported by commands that must not wait for the repository lock, so
    /// cannot recover: read-only ones and garbage collection. Others recover.
    #[error("a mount change is unfinished")]
    PendingMount,
    #[error("configuration changed since it was read")]
    ConfigurationChanged { scope: ConfigScope },
    #[error("could not lock settings")]
    SettingLock { source: gat_io::AtomicError },
    /// [`std::env::current_dir`] failed (e.g. the directory was deleted
    /// out from under the process, or is otherwise unreadable).
    #[error("could not resolve the current working directory")]
    CurrentDirectory(#[source] std::io::Error),

    /// No `.git` marker was found in the current directory or any
    /// ancestor.
    #[error("not a git repository (or any parent up to /)")]
    NotRepository,

    /// A global-scoped config operation was requested but
    /// `$HOME`/`%USERPROFILE%` is not set.
    #[error(
        "cannot resolve the global gat config path: $HOME (or %USERPROFILE% on Windows) is not set"
    )]
    ConfigPathUnavailable,

    /// Reading/parsing one scope's `gat.yaml` failed while resolving the
    /// effective config (`Repository::load_config`).
    #[error("failed to load the {scope} gat.yaml")]
    ConfigLoad {
        scope: ConfigScope,
        #[source]
        source: Box<ConfigError>,
    },

    /// The effective (merged) mount configuration is invalid.
    #[error("invalid effective mount configuration")]
    InvalidEffectiveMounts(#[source] gat_core::config::MountTargetOverlap),

    #[error("persisted configuration references an undefined remote")]
    UndefinedResourceRemote { name: gat_core::name::RemoteName },

    /// The effective (merged) route configuration is invalid.
    #[error("invalid effective route configuration")]
    InvalidEffectiveRoutes(#[source] gat_core::config::RouteConflict),
    #[error("invalid effective selections")]
    InvalidEffectiveSelections(#[source] gat_core::config::UnknownDefaultSelection),
    /// The invocation names a selection the effective configuration lacks.
    #[error("unknown selection")]
    UnknownSelection { name: gat_core::name::SelectionName },

    /// The parent directory of a scope's `gat.yaml` (`~/.gat/` or
    /// `<repo_root>/.gat/`) could not be created before writing.
    #[error("could not create the directory for the {scope} gat.yaml")]
    ConfigDirectoryCreate {
        scope: ConfigScope,
        #[source]
        source: ConfigWriteError,
    },

    /// The in-memory `Config` could not be serialized back to YAML before
    /// writing a scope's `gat.yaml`.
    #[error("failed to serialize the {scope} gat.yaml")]
    ConfigSerialize {
        scope: ConfigScope,
        #[source]
        source: ConfigWriteError,
    },

    /// Writing a scope's `gat.yaml` failed at the filesystem layer (e.g.
    /// disk full, permission denied).
    #[error("failed to write the {scope} gat.yaml")]
    ConfigWrite {
        scope: ConfigScope,
        kind: crate::repository_access::FilesystemFailureKind,
        #[source]
        source: ConfigWriteError,
    },
}

/// Safe classification of configuration access without exposing parser or OS text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConfigAccessFailureKind {
    /// The configuration is invalid in a way not attributable to one file
    /// (for example, the merged effective configuration).
    Invalid,
    /// Writing configuration failed at the filesystem layer.
    Filesystem(crate::FilesystemFailureKind),
    /// One scope's `gat.yaml` could not be loaded.
    Load(Box<ConfigLoadFailure>),
}

/// Why one `gat.yaml` file could not be loaded, with the file it concerns.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConfigLoadFailure {
    /// The configuration file that failed to load.
    pub file: PathBuf,
    pub cause: ConfigLoadCause,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConfigLoadCause {
    /// The file exists but could not be read.
    Unreadable(crate::FilesystemFailureKind),
    /// The file's contents were rejected.
    Invalid {
        problem: gat_core::config::ConfigDocumentProblem,
        location: Option<gat_core::config::ConfigDocumentLocation>,
    },
}

impl ConfigLoadFailure {
    fn classify(error: &ConfigError) -> Self {
        let cause = match error {
            ConfigError::Unreadable { source, .. } => {
                ConfigLoadCause::Unreadable(crate::repository_access::classify_io(source))
            }
            ConfigError::Invalid {
                problem, location, ..
            } => ConfigLoadCause::Invalid {
                problem: problem.clone(),
                location: *location,
            },
        };
        Self {
            file: error.path().to_path_buf(),
            cause,
        }
    }
}

impl RepositoryError {
    /// The scope whose document failed, where the failure is of one.
    #[must_use]
    pub const fn config_scope(&self) -> Option<ConfigScope> {
        match self {
            Self::ConfigurationChanged { scope }
            | Self::ConfigLoad { scope, .. }
            | Self::ConfigDirectoryCreate { scope, .. }
            | Self::ConfigSerialize { scope, .. }
            | Self::ConfigWrite { scope, .. } => Some(*scope),
            Self::Cancelled
            | Self::SettingLock { .. }
            | Self::CurrentDirectory(_)
            | Self::PendingMountRecovery(_)
            | Self::PendingMount
            | Self::NotRepository
            | Self::ConfigPathUnavailable
            | Self::UndefinedResourceRemote { .. }
            | Self::InvalidEffectiveMounts(_)
            | Self::InvalidEffectiveSelections(_)
            | Self::UnknownSelection { .. }
            | Self::InvalidEffectiveRoutes(_) => None,
        }
    }

    #[must_use]
    pub fn config_failure_kind(&self) -> ConfigAccessFailureKind {
        use crate::repository_access::classify_atomic_filesystem;
        match self {
            Self::ConfigLoad { source, .. } => {
                ConfigAccessFailureKind::Load(Box::new(ConfigLoadFailure::classify(source)))
            }
            Self::ConfigDirectoryCreate {
                source: ConfigWriteError::Write(source),
                ..
            } => ConfigAccessFailureKind::Filesystem(classify_atomic_filesystem(source)),
            Self::ConfigWrite { kind, .. } => ConfigAccessFailureKind::Filesystem(*kind),
            _ => ConfigAccessFailureKind::Invalid,
        }
    }
}

/// Maps physical discovery/layout failures 1:1 onto their semantic variants.
impl From<gat_io::LayoutError> for RepositoryError {
    fn from(err: gat_io::LayoutError) -> Self {
        use gat_io::LayoutError;
        match err {
            LayoutError::CurrentDirectory(source) => Self::CurrentDirectory(source),
            LayoutError::NotRepository => Self::NotRepository,
            LayoutError::ConfigPathUnavailable => Self::ConfigPathUnavailable,
        }
    }
}

#[derive(Debug)]
pub struct Repository {
    layout: gat_io::RepositoryLayout,
    /// Where the invocation's path arguments are anchored. Worktree pruning
    /// never removes the directory the invocation runs in.
    pathspec_base: gat_core::pathspec::PathspecBase,
    pub(crate) inputs: std::sync::Arc<gat_io::InvocationInputs>,
    pub(crate) cancellation: crate::TransferCancellation,
}

/// Publication capability tied to the repository whose configuration locks it owns.
/// It can only be created after pending mount recovery has completed.
pub(crate) struct ConfigurationEdit<'repo> {
    repo: &'repo Repository,
    pub(crate) scope: ConfigScope,
    lock: ConfigurationLock,
}

impl ConfigurationEdit<'_> {
    /// Validates `candidate` and writes it to the edited scope unless it equals
    /// the loaded configuration. Returns whether the configuration changed.
    pub(crate) fn commit(
        &self,
        layers: &ConfigLayers,
        candidate: &Config,
    ) -> Result<bool, RepositoryError> {
        let scope = self.scope;
        self.repo
            .validate_config_candidate(layers, candidate, scope)?;
        self.repo.check_cancelled()?;
        let changed = candidate != layers.scoped(scope);
        if changed {
            self.repo.save_config_scoped(&self.lock, candidate, scope)?;
        }
        Ok(changed)
    }
}

/// One operation-scoped read of every `gat.yaml` layer.
///
/// Mount policy performs several provenance and candidate-effective checks
/// while holding repository mutation authority. Keeping the three decoded
/// layers together avoids re-reading the same files for each check.
#[derive(Clone, Debug)]
pub(crate) struct ConfigLayers {
    layers: [CapturedConfig; 3],
    overrides: gat_core::settings::SettingsLayer,
}

// Keep decoded content attached to the evidence captured from the same file.
#[derive(Clone, Debug)]
struct CapturedConfig {
    config: Config,
    revision: Option<gat_io::ConfigRevision>,
}

/// Effective policy plus the scope documents that established it. A mutation
/// decides ownership from this, then checks it again right before publishing:
/// `gat add` releases the repository lock while it ingests, and the global
/// scope can change at any time.
pub struct PinnedConfig {
    pub(crate) effective: Config,
    pub(crate) revisions: ConfigRevisions,
}

/// The scope documents that established an effective configuration.
pub(crate) struct ConfigRevisions([Option<gat_io::ConfigRevision>; 3]);

impl ConfigRevisions {
    pub(crate) fn require_current(&self, repo: &Repository) -> Result<(), RepositoryError> {
        repo.check_config_revisions(self.0.each_ref().map(Option::as_ref))
    }
}

/// Proof that a [`PinnedConfig`] was still current once the repository was
/// locked. Every change that a mutation makes requires it.
#[derive(Debug)]
#[must_use = "confirm the configuration right before the first change"]
pub struct Confirmed(());

impl PinnedConfig {
    #[must_use]
    pub const fn config(&self) -> &Config {
        &self.effective
    }

    /// Confirm the policy that a mutation was prepared under. The caller must
    /// hold the repository lock and publish next.
    ///
    /// # Errors
    /// Returns [`crate::RepositoryMutationError::Stale`] if a scope document
    /// changed, the failure to read one, or a cancellation of the invocation,
    /// for which this is the last point that has changed nothing.
    pub fn confirm<E>(&self, repo: &Repository) -> Result<Confirmed, E>
    where
        E: From<crate::RepoSnapshotError> + From<crate::RepositoryMutationError>,
    {
        match repo
            .check_cancelled()
            .and_then(|()| self.require_current(repo))
        {
            Ok(()) => Ok(Confirmed(())),
            Err(RepositoryError::ConfigurationChanged { .. }) => {
                Err(crate::RepositoryMutationError::Stale.into())
            }
            Err(error) => Err(crate::RepoSnapshotError::from(error).into()),
        }
    }

    pub(crate) fn require_current(&self, repo: &Repository) -> Result<(), RepositoryError> {
        self.revisions.require_current(repo)
    }
}

impl ConfigLayers {
    const fn index(scope: ConfigScope) -> usize {
        match scope {
            ConfigScope::Global => 0,
            ConfigScope::Project => 1,
            ConfigScope::Local => 2,
        }
    }

    #[must_use]
    pub(crate) const fn scoped(&self, scope: ConfigScope) -> &Config {
        &self.layers[Self::index(scope)].config
    }

    pub(crate) fn unvalidated_effective(&self) -> Config {
        let mut config = self.resource_view();
        self.overrides.apply_to(&mut config);
        config
    }

    pub(crate) fn resource_view(&self) -> Config {
        Config::merge_layers(self.layers.iter().map(|layer| layer.config.clone()))
    }

    // Ordinary reads no longer need provenance after merging; move their decoded
    // layers instead of cloning every definition and compiled pattern.
    fn into_effective(self) -> std::result::Result<Config, RepositoryError> {
        let mut config = Config::merge_layers(self.layers.map(|layer| layer.config));
        self.overrides.apply_to(&mut config);
        validate_effective(config)
    }

    pub(crate) fn into_pinned(mut self) -> Result<PinnedConfig, RepositoryError> {
        let revisions = self.layers.each_mut().map(|layer| layer.revision.take());
        Ok(PinnedConfig {
            effective: self.into_effective()?,
            revisions: ConfigRevisions(revisions),
        })
    }

    pub(crate) fn candidate_effective(
        &self,
        scope: ConfigScope,
        scoped: &Config,
    ) -> std::result::Result<Config, RepositoryError> {
        let replaced = Self::index(scope);
        let layers = self.layers.iter().enumerate().map(|(index, layer)| {
            if index == replaced {
                scoped
            } else {
                &layer.config
            }
            .clone()
        });
        validate_effective(Config::merge_layers(layers))
    }
}

fn config_load_error(scope: ConfigScope, error: ScopedConfigError) -> RepositoryError {
    match error {
        ScopedConfigError::Layout(source) => source.into(),
        ScopedConfigError::Read(source) => RepositoryError::ConfigLoad {
            scope,
            source: Box::new(source),
        },
    }
}

fn validate_effective(effective: Config) -> std::result::Result<Config, RepositoryError> {
    effective
        .mounts
        .validate_effective()
        .map_err(RepositoryError::InvalidEffectiveMounts)?;
    effective
        .routes
        .validate_effective()
        .map_err(RepositoryError::InvalidEffectiveRoutes)?;
    effective
        .selections
        .validate_effective()
        .map_err(RepositoryError::InvalidEffectiveSelections)?;
    Ok(effective)
}

impl Repository {
    /// A coherent read disproves an exact (path, object, stat) tuple across
    /// revisions. Retire only that tuple, even if a transfer's selection has
    /// gone stale. Cache repair has no pinned selection to revalidate.
    pub(crate) fn invalidate_recovery_proofs(
        &self,
        rows: &[gat_io::MaterializedRow],
        selected: Option<gat_core::lock::CanonicalDesiredIdentity>,
    ) -> Result<(), crate::SyncError> {
        if rows.is_empty() && selected.is_none() {
            return Ok(());
        }
        let _lock = self.acquire_repository_lock()?;
        if !rows.is_empty() {
            gat_io::StateStore::open(self.layout())?.invalidate_proofs(rows)?;
        }
        if let Some(expected) = selected {
            self.require_desired_identity(expected)?;
        }
        Ok(())
    }

    /// This repo's physical layout, for delegating path/discovery logic to
    /// `gat-io`'s [`gat_io::RepositoryLayout`].
    pub(crate) const fn layout(&self) -> &gat_io::RepositoryLayout {
        &self.layout
    }

    /// Where this invocation's path arguments are anchored.
    #[must_use]
    pub const fn pathspec_base(&self) -> &gat_core::pathspec::PathspecBase {
        &self.pathspec_base
    }

    /// Every command looking for local object bytes shares the invocation's
    /// cancellation token, including commands that never open a remote.
    pub(crate) fn recovery_source(&self) -> gat_io::WorktreeSource {
        self.cancellation.recovery_source(self.worktree_client())
    }

    pub(crate) fn worktree_client(&self) -> gat_io::WorktreeClient<'_> {
        let client = self.layout.worktree_client();
        // Outside the work tree there is no directory pruning could remove.
        match self.pathspec_base.working_directory() {
            Some(working_directory) => client.in_directory(working_directory),
            None => client,
        }
    }

    pub(crate) const fn from_layout(
        layout: gat_io::RepositoryLayout,
        pathspec_base: gat_core::pathspec::PathspecBase,
        inputs: std::sync::Arc<gat_io::InvocationInputs>,
        cancellation: crate::TransferCancellation,
    ) -> Self {
        Self {
            layout,
            pathspec_base,
            inputs,
            cancellation,
        }
    }

    /// Another worktree, observed by the same invocation.
    pub(crate) fn at_worktree(&self, root: PathBuf) -> Self {
        Self::from_layout(
            gat_io::RepositoryLayout::at(root.clone()),
            gat_core::pathspec::PathspecBase::in_directory(
                root,
                gat_core::lexical_path::GatSubpath::Root,
            ),
            std::sync::Arc::clone(&self.inputs),
            self.cancellation.clone(),
        )
    }

    /// Repository-bound mount recovery and state-transition service.
    ///
    /// The service owns repository mutation authority and exposes no journal,
    /// shape-lock, `SQLite`, or raw synchronization-path types.
    #[must_use]
    pub const fn mounts(&self) -> crate::mount::MountService<'_> {
        crate::mount::MountService::new(self)
    }

    pub(crate) fn acquire_repository_lock(&self) -> Result<RepoLock, AtomicError> {
        RepoLock::acquire_repository(self.layout())
    }

    pub(crate) fn acquire_configuration_lock(&self) -> Result<ConfigurationLock, AtomicError> {
        ConfigurationLock::acquire(self.layout(), self.global_config_dir().as_deref())
    }

    /// Fails once the invocation is cancelled.
    pub fn check_cancelled(&self) -> Result<(), RepositoryError> {
        if self.cancellation.is_cancelled() {
            Err(RepositoryError::Cancelled)
        } else {
            Ok(())
        }
    }

    pub(crate) fn begin_configuration_edit(
        &self,
        scope: ConfigScope,
    ) -> Result<ConfigurationEdit<'_>, RepositoryError> {
        let lock = self
            .acquire_configuration_lock()
            .and_then(|lock| lock.for_scope(scope))
            .map_err(|source| RepositoryError::SettingLock { source })?;
        let lock =
            crate::mount::recover_pending_locked(self, lock, &gat_core::progress::NoopProgress)
                .map_err(|source| RepositoryError::PendingMountRecovery(Box::new(source)))?;
        self.check_cancelled()?;
        Ok(ConfigurationEdit {
            repo: self,
            scope,
            lock,
        })
    }

    pub(crate) fn global_config_dir(&self) -> Option<PathBuf> {
        gat_io::RepositoryLayout::global_config_dir_from(self.inputs.home())
    }

    pub(crate) fn resolved_cache_root(&self) -> Result<gat_io::CacheRoot, RepositoryError> {
        Ok(self.resolved_cache_root_from(&self.load_config()?))
    }

    pub(crate) fn resolved_cache_root_from(&self, config: &Config) -> gat_io::CacheRoot {
        #[cfg(any(test, feature = "test-support"))]
        crate::test_support::record_cache_location_resolution();
        self.layout()
            .resolve_cache_root(config.cache.location.as_ref())
    }

    /// The cache directory that `config` selects, for display.
    #[allow(
        clippy::missing_panics_doc,
        reason = "Resolved cache paths are nonempty"
    )]
    #[must_use]
    pub fn resolved_cache_location(
        &self,
        config: &Config,
    ) -> gat_core::cache_location::CacheLocation {
        let root = self.resolved_cache_root_from(config);
        gat_core::cache_location::CacheLocation::try_from_path(root.display_path().to_path_buf())
            .expect("nonempty cache location")
    }

    pub fn validate_remote_url(
        &self,
        template: &gat_core::endpoint::RemoteUrlTemplate,
    ) -> Result<(), crate::RemoteOpenError> {
        crate::remote_catalog::validate_remote_url(template, &self.inputs.templates())
    }

    /// The effective `gat.yaml`: the global (`~/.gat/gat.yaml`), project
    /// (`<repo_root>/gat.yaml`), and local (`<repo_root>/.gat/gat.yaml`)
    /// files merged together, local overriding project overriding global,
    /// using each section's merge rules (see [`Config::merge_layers`]), with
    /// the invocation's environment overrides applied last. Every command
    /// that only reads config should go through this rather than reading
    /// one location directly, so a setting made at any location takes
    /// effect. A missing home directory drops the global layer instead of
    /// failing.
    ///
    /// # Errors
    /// Returns [`RepositoryError`] when a layer cannot be read or decoded,
    /// or when the merged mounts, routes, or selections are invalid.
    pub fn load_config(&self) -> std::result::Result<Config, RepositoryError> {
        self.load_config_layers()?.into_effective()
    }

    /// Reads every configuration layer once for operation-scoped policy.
    pub(crate) fn load_config_layers(&self) -> std::result::Result<ConfigLayers, RepositoryError> {
        #[cfg(any(test, feature = "test-support"))]
        crate::test_support::record_config_load();
        self.load_config_layers_with_global_dir(self.global_config_dir())
    }

    fn load_config_layers_with_global_dir(
        &self,
        global_config_dir: Option<PathBuf>,
    ) -> std::result::Result<ConfigLayers, RepositoryError> {
        let capture = |scope, global| {
            ConfigStore::capture_scope(self.layout(), scope, global)
                .map_err(|error| config_load_error(scope, error))
        };
        let (global, global_revision) = match global_config_dir.as_deref() {
            Some(dir) => {
                let (config, revision) = capture(ConfigScope::Global, Some(dir))?;
                (config, Some(revision))
            }
            None => (Config::default(), None),
        };
        let (project, project_revision) = capture(ConfigScope::Project, None)?;
        let (local, local_revision) = capture(ConfigScope::Local, None)?;
        Ok(ConfigLayers {
            layers: [
                CapturedConfig {
                    config: global,
                    revision: global_revision,
                },
                CapturedConfig {
                    config: project,
                    revision: Some(project_revision),
                },
                CapturedConfig {
                    config: local,
                    revision: Some(local_revision),
                },
            ],
            overrides: self.inputs.settings().clone(),
        })
    }

    /// Checks that `candidate` can replace `scope` and that every layer is still
    /// the one read. Returns the configuration this would put into effect for
    /// the invocation.
    pub(crate) fn validate_config_candidate(
        &self,
        layers: &ConfigLayers,
        candidate: &Config,
        scope: ConfigScope,
    ) -> Result<Config, RepositoryError> {
        let mut effective = layers.candidate_effective(scope, candidate)?;
        for name in effective
            .remotes
            .default
            .iter()
            .chain(effective.routes.by_name.values().map(|route| &route.remote))
        {
            if !effective.remotes.by_name.contains_key(name) {
                return Err(RepositoryError::UndefinedResourceRemote { name: name.clone() });
            }
        }
        self.check_config_revisions(
            layers
                .layers
                .each_ref()
                .map(|layer| layer.revision.as_ref()),
        )?;
        layers.overrides.apply_to(&mut effective);
        Ok(effective)
    }

    /// See [`ConfigStore::files`].
    pub(crate) fn config_files(&self) -> gat_io::ConfigFiles {
        ConfigStore::files(self.layout(), self.global_config_dir().as_deref())
    }

    fn check_config_revisions(
        &self,
        revisions: [Option<&gat_io::ConfigRevision>; 3],
    ) -> Result<(), RepositoryError> {
        let global_config_dir = self.global_config_dir();
        for check_scope in ConfigScope::ALL {
            if let Some(revision) = revisions[ConfigLayers::index(check_scope)] {
                let current = revision
                    .is_current(self.layout(), check_scope, global_config_dir.as_deref())
                    .map_err(|error| config_load_error(check_scope, error))?;
                if !current {
                    return Err(RepositoryError::ConfigurationChanged { scope: check_scope });
                }
            }
        }
        Ok(())
    }

    /// Writes `cfg` to `scope`'s `gat.yaml`, creating its parent directory
    /// (`~/.gat/` or `<repo_root>/.gat/`) first if needed -- unlike the
    /// project location, the global and local directories aren't
    /// guaranteed to exist yet.
    pub(crate) fn save_config_scoped(
        &self,
        _lock: &ConfigurationLock,
        cfg: &Config,
        scope: ConfigScope,
    ) -> Result<(), RepositoryError> {
        self.write_config_scoped(cfg, scope)
    }

    fn write_config_scoped(&self, cfg: &Config, scope: ConfigScope) -> Result<(), RepositoryError> {
        ConfigStore::save_scope(
            self.layout(),
            scope,
            self.global_config_dir().as_deref(),
            cfg,
        )
        .map_err(|error| Self::map_scoped_write_error(scope, error))
    }

    /// Makes the last published configuration of `scope` survive a power loss.
    pub(crate) fn sync_config_scoped(&self, scope: ConfigScope) -> Result<(), RepositoryError> {
        ConfigStore::sync_scope(self.layout(), scope, self.global_config_dir().as_deref())
            .map_err(|error| Self::map_scoped_write_error(scope, error))
    }

    fn map_scoped_write_error(
        scope: ConfigScope,
        error: ScopedConfigWriteError,
    ) -> RepositoryError {
        match error {
            ScopedConfigWriteError::Layout(source) => source.into(),
            ScopedConfigWriteError::Write(source) => Self::map_config_write_error(scope, source),
        }
    }

    /// Maps I/O-owned scoped write failures onto semantic repository errors
    /// without copying the physical config path into the engine API.
    fn map_config_write_error(scope: ConfigScope, err: ConfigWriteError) -> RepositoryError {
        match err {
            source @ ConfigWriteError::Serialize { .. } => {
                RepositoryError::ConfigSerialize { scope, source }
            }
            source @ ConfigWriteError::Write(AtomicError::DirectoryUnavailable { .. }) => {
                RepositoryError::ConfigDirectoryCreate { scope, source }
            }
            ConfigWriteError::Write(atomic) => RepositoryError::ConfigWrite {
                scope,
                kind: crate::repository_access::classify_atomic_filesystem(&atomic),
                source: ConfigWriteError::Write(atomic),
            },
        }
    }
}

impl ConfigLayers {
    #[must_use]
    pub(crate) fn setting(
        &self,
        key: gat_core::settings::SettingKey,
    ) -> (
        Option<gat_core::settings::SettingAssignment>,
        gat_core::settings::SettingSource,
    ) {
        use gat_core::settings::SettingSource;
        let source = self.setting_source(key, None);
        let value = match source {
            SettingSource::Environment(_) => self.overrides.get(key),
            SettingSource::Scope(scope) => key.read(self.scoped(scope)),
            SettingSource::Default => key.default_value(),
        };
        (value, source)
    }

    fn setting_source(
        &self,
        key: gat_core::settings::SettingKey,
        candidate: Option<(ConfigScope, &Config)>,
    ) -> gat_core::settings::SettingSource {
        use gat_core::settings::SettingSource;
        if self.overrides.contains(key) {
            return SettingSource::Environment(key);
        }
        for scope in ConfigScope::ALL.into_iter().rev() {
            let config = match candidate {
                Some((replaced, config)) if scope == replaced => config,
                _ => self.scoped(scope),
            };
            if key.is_set(config) {
                return SettingSource::Scope(scope);
            }
        }
        SettingSource::Default
    }
}

impl Repository {
    #[allow(clippy::missing_panics_doc, reason = "Catalog defaults are exhaustive")]
    pub fn read_setting(
        &self,
        key: gat_core::settings::SettingKey,
    ) -> Result<
        (
            gat_core::settings::SettingAssignment,
            gat_core::settings::SettingSource,
        ),
        RepositoryError,
    > {
        let layers = self.load_config_layers()?;
        let (value, source) = layers.setting(key);
        let value = if key == gat_core::settings::SettingKey::CacheLocation {
            let mut config = Config::default();
            if let Some(value) = value {
                value.apply(&mut config);
            }
            gat_core::settings::SettingAssignment::CacheLocation(
                self.resolved_cache_location(&config),
            )
        } else {
            value.expect("every scalar/list setting has a default")
        };
        Ok((value, source))
    }

    pub fn change_setting(
        &self,
        scope: ConfigScope,
        change: gat_core::settings::SettingChange,
    ) -> Result<gat_core::settings::SettingSource, RepositoryError> {
        let edit = self.begin_configuration_edit(scope)?;
        let layers = self.load_config_layers()?;
        let key = match &change {
            gat_core::settings::SettingChange::Set(value) => value.key(),
            gat_core::settings::SettingChange::Unset(key) => *key,
        };
        let mut candidate = layers.scoped(scope).clone();
        match change {
            gat_core::settings::SettingChange::Set(assignment) => assignment.apply(&mut candidate),
            gat_core::settings::SettingChange::Unset(key) => key.unset(&mut candidate),
        }
        edit.commit(&layers, &candidate)?;
        Ok(layers.setting_source(key, Some((scope, &candidate))))
    }
}

#[cfg(any(test, feature = "test-support"))]
impl Repository {
    /// Fixture-only raw document publication; production uses semantic workflows.
    pub fn write_config_fixture(&self, config: &Config) -> Result<(), RepositoryError> {
        self.write_config_scoped(config, ConfigScope::Project)
    }
    pub fn write_scoped_config_fixture(
        &self,
        config: &Config,
        scope: ConfigScope,
    ) -> Result<(), RepositoryError> {
        self.write_config_scoped(config, scope)
    }

    /// One scope's `gat.yaml` alone, without the layers merged over it.
    pub fn load_config_scoped(&self, scope: ConfigScope) -> Result<Config, RepositoryError> {
        ConfigStore::load_scope(self.layout(), scope, self.global_config_dir().as_deref())
            .map_err(|error| config_load_error(scope, error))
    }

    /// The live lock, even between two halves of a mount change.
    ///
    /// # Errors
    /// Returns an error if the lock cannot be read or is invalid.
    pub fn load_lock_fixture(
        &self,
    ) -> Result<gat_core::lock::Lock, Box<dyn std::error::Error + Send + Sync>> {
        Ok(gat_io::LockStore::load_repository(self.layout())?)
    }

    /// Fixture-only complete lock publication at the configured shard depth.
    /// It uses the production complete-publication path, so the desired-state
    /// mirror matches the published lock files.
    ///
    /// # Errors
    ///
    /// Returns the configuration, state, or lock failure that prevented
    /// publication.
    pub fn publish_lock_fixture(
        &self,
        lock: &gat_core::lock::Lock,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        gat_io::StateStore::publish_repository_for_test(
            self.layout(),
            lock,
            self.load_config()?.lock.shard_levels(),
        )?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn candidate_config_replaces_one_layer_without_changing_the_snapshot() {
        let definition = |name: &str| {
            let mut config = Config::default();
            config
                .selections
                .by_name
                .insert(name.into(), Default::default());
            config.selections.default = Some(name.into());
            config
        };
        let layers = ConfigLayers {
            overrides: Default::default(),
            layers: [
                definition("global"),
                definition("project"),
                definition("local"),
            ]
            .map(|config| CapturedConfig {
                config,
                revision: None,
            }),
        };
        let baseline = layers.clone().into_effective().unwrap();
        let candidate = definition("replacement");
        for (scope, removed) in [
            (ConfigScope::Global, "global"),
            (ConfigScope::Project, "project"),
            (ConfigScope::Local, "local"),
        ] {
            let effective = layers.candidate_effective(scope, &candidate).unwrap();
            let mut expected = baseline.selections.by_name.clone();
            expected.remove(removed);
            expected.insert("replacement".into(), Default::default());
            assert_eq!(effective.selections.by_name, expected);
            assert_eq!(
                effective.selections.default,
                Some(
                    if scope == ConfigScope::Local {
                        "replacement"
                    } else {
                        "local"
                    }
                    .into()
                )
            );
            assert_eq!(layers.clone().into_effective().unwrap(), baseline);
        }
        let mut invalid = candidate;
        invalid.selections.default = Some("missing".into());
        assert!(matches!(
            layers.candidate_effective(ConfigScope::Local, &invalid),
            Err(RepositoryError::InvalidEffectiveSelections(_))
        ));
        assert_eq!(layers.into_effective().unwrap(), baseline);
    }

    fn test_repo() -> tempfile::TempDir {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(tmp.path().join(".git")).unwrap();
        tmp
    }

    #[test]
    fn discovery_not_repository_error_preserves_its_semantic_kind() {
        let err = RepositoryError::from(gat_io::LayoutError::NotRepository);
        assert!(matches!(err, RepositoryError::NotRepository));
    }

    /// A directory with a real `.git` marker several levels below the
    /// walk's start is found -- `discover_from` walks up, not just checks
    /// the exact starting directory.
    #[test]
    fn discover_from_finds_a_git_marker_in_an_ancestor_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        std::fs::create_dir_all(root.join(".git")).unwrap();
        let nested = root.join("a").join("b").join("c");
        std::fs::create_dir_all(&nested).unwrap();

        let repo = crate::Invocation::from_pairs([] as [(&str, &str); 0])
            .unwrap()
            .discover_from(nested)
            .unwrap();
        assert_eq!(
            repo.resolved_cache_root_from(&Config::default())
                .display_path(),
            root.join(".gat/objects")
        );
    }

    /// `RepositoryError::CurrentDirectory` retains the underlying OS error
    /// as a technical source for the root presentation layer.
    #[test]
    fn current_directory_failure_retains_the_os_error_as_its_source() {
        const SENTINEL: &str = "gat-repository-test-sentinel: stale NFS file handle";
        let source = std::io::Error::other(SENTINEL);
        let err = RepositoryError::CurrentDirectory(source);
        let technical: &dyn std::error::Error = &err;
        let chained = std::iter::successors(Some(technical), |e| e.source())
            .any(|e| e.to_string().contains(SENTINEL));
        assert!(
            chained,
            "expected the OS message somewhere in the source chain"
        );
    }

    /// An explicit global scoped load without `$HOME`/`%USERPROFILE%`
    /// must fail with `ConfigPathUnavailable`, not panic or silently default.
    #[test]
    fn global_scoped_load_reports_config_path_unavailable_without_a_home_directory() {
        let tmp = test_repo();
        let repo = crate::test_harness::repository(tmp.path());
        let err = repo.load_config_scoped(ConfigScope::Global).unwrap_err();
        assert!(matches!(err, RepositoryError::ConfigPathUnavailable));
    }

    /// A malformed `gat.yaml` must surface as a typed `ConfigLoad` failure
    /// naming the failing scope without exposing its path, and the underlying YAML
    /// parser's raw message must stay out of the rendered diagnostic even
    /// though it's retained as a technical source.
    #[test]
    fn config_load_hides_the_raw_parser_message_but_keeps_it_as_a_technical_source() {
        const SENTINEL: &str = "gat-repository-test-sentinel-malformed-yaml";
        let tmp = test_repo();
        let repo = crate::test_harness::repository(tmp.path());
        // `git.ignore_patterns` is a sequence field; giving it a scalar
        // string makes `serde`'s own "invalid type" message echo that
        // string back verbatim -- exactly the kind of raw third-party
        // parser text that must never reach a user.
        std::fs::write(
            tmp.path().join("gat.yaml"),
            format!("git:\n  ignore_patterns: {SENTINEL}\n"),
        )
        .unwrap();

        let err = repo.load_config().unwrap_err();
        let RepositoryError::ConfigLoad { scope, source } = err else {
            panic!("expected RepositoryError::ConfigLoad, got {err:?}");
        };
        assert_eq!(scope, ConfigScope::Project);
        let ConfigError::Invalid {
            source: Some(gat_io::ConfigDecodeError::Yaml(yaml_source)),
            ..
        } = &*source
        else {
            panic!("expected an invalid YAML document, got {source:?}");
        };
        assert!(format!("{yaml_source}").contains(SENTINEL));
    }

    #[test]
    fn objects_dir_override_wins_without_reading_process_environment() {
        let tmp = test_repo();
        let override_path = tmp.path().join("override-cache");
        let repo =
            crate::Invocation::from_pairs([("GAT_CACHE_LOCATION", override_path.as_os_str())])
                .unwrap()
                .repository_at(tmp.path().to_path_buf());
        let mut config = Config::default();
        config.cache.location = Some(
            gat_core::cache_location::CacheLocation::try_from_path("configured-cache".into())
                .expect("nonempty cache location"),
        );
        repo.write_config_fixture(&config).unwrap();
        assert_eq!(
            repo.resolved_cache_root().unwrap().display_path(),
            override_path
        );
    }

    /// `load_config` must fail closed on an invalid effective
    /// mount set even when it comes entirely from one hand-authored
    /// `gat.yaml`, not just a conflict introduced by `gat mount add`.
    #[test]
    fn load_config_fails_closed_on_hand_authored_overlapping_mount_targets() {
        let tmp = test_repo();
        let repo = crate::test_harness::repository(tmp.path());
        std::fs::write(
            tmp.path().join("gat.yaml"),
            "version: 1\n\
             mounts:\n\
             \x20\x20models:\n\
             \x20\x20\x20\x20url: ../models\n\
             \x20\x20\x20\x20target: vendor/models\n\
             \x20\x20assets:\n\
             \x20\x20\x20\x20url: ../assets\n\
             \x20\x20\x20\x20target: vendor\n",
        )
        .unwrap();

        let err = repo.load_config().unwrap_err();
        let RepositoryError::InvalidEffectiveMounts(source) = err else {
            panic!("expected RepositoryError::InvalidEffectiveMounts, got {err:?}");
        };
        assert!(format!("{source}").contains("overlaps"));
    }

    /// Injects a fake home directory through [`crate::Invocation::from_pairs`]
    /// instead of mutating the process environment.
    #[test]
    fn load_config_merges_global_project_and_local_with_local_winning() {
        let fake_home = tempfile::tempdir().unwrap();
        let global_dir =
            gat_io::RepositoryLayout::global_config_dir_from(Some(fake_home.path())).unwrap();

        let tmp = test_repo();
        let repo = crate::test_harness::repository(tmp.path());

        let mut global_cfg = gat_core::config::Config::default();
        global_cfg.cache.location = Some(
            gat_core::cache_location::CacheLocation::try_from_path("global-cache".into())
                .expect("nonempty cache location"),
        );
        global_cfg
            .selections
            .by_name
            .entry("runtime".into())
            .or_default()
            .include = vec![gat_core::globs::GatGlobPattern::parse("global-target").unwrap()];
        ConfigStore::save_scope(
            repo.layout(),
            ConfigScope::Global,
            Some(&global_dir),
            &global_cfg,
        )
        .unwrap();

        let mut project_cfg = gat_core::config::Config::default();
        project_cfg.cache.location = Some(
            gat_core::cache_location::CacheLocation::try_from_path("project-cache".into())
                .expect("nonempty cache location"),
        );
        repo.write_scoped_config_fixture(&project_cfg, ConfigScope::Project)
            .unwrap();

        let mut local_cfg = gat_core::config::Config::default();
        local_cfg
            .selections
            .by_name
            .entry("runtime".into())
            .or_default()
            .include = vec![gat_core::globs::GatGlobPattern::parse("local-target").unwrap()];
        repo.write_scoped_config_fixture(&local_cfg, ConfigScope::Local)
            .unwrap();

        let repo = crate::test_harness::repository_with_home(tmp.path(), fake_home.path());
        let merged = repo.load_config().unwrap();
        // project overrides global's `cache.location`...
        assert_eq!(
            merged.cache.location,
            Some(
                gat_core::cache_location::CacheLocation::try_from_path("project-cache".into())
                    .expect("nonempty cache location")
            )
        );
        // ...and local replaces the global selection; the absent project
        // selection does not affect inheritance.
        assert_eq!(
            merged.selections.by_name["runtime"].include,
            vec![gat_core::globs::GatGlobPattern::parse("local-target").unwrap()]
        );
    }

    #[test]
    fn save_config_scoped_local_and_project_do_not_clobber_each_other() {
        let tmp = test_repo();
        let repo = crate::test_harness::repository(tmp.path());

        let mut project_cfg = gat_core::config::Config::default();
        project_cfg.cache.location = Some(
            gat_core::cache_location::CacheLocation::try_from_path("project-cache".into())
                .expect("nonempty cache location"),
        );
        repo.write_scoped_config_fixture(&project_cfg, ConfigScope::Project)
            .unwrap();

        let mut local_cfg = gat_core::config::Config::default();
        local_cfg.cache.location = Some(
            gat_core::cache_location::CacheLocation::try_from_path("local-cache".into())
                .expect("nonempty cache location"),
        );
        repo.write_scoped_config_fixture(&local_cfg, ConfigScope::Local)
            .unwrap();

        assert_eq!(
            repo.load_config_scoped(ConfigScope::Project)
                .unwrap()
                .cache
                .location,
            Some(
                gat_core::cache_location::CacheLocation::try_from_path("project-cache".into())
                    .expect("nonempty cache location")
            )
        );
        assert_eq!(
            repo.load_config_scoped(ConfigScope::Local)
                .unwrap()
                .cache
                .location,
            Some(
                gat_core::cache_location::CacheLocation::try_from_path("local-cache".into())
                    .expect("nonempty cache location")
            )
        );
        // The local write must land under `.gat/`, not the project root.
        assert!(tmp.path().join(".gat").join("gat.yaml").is_file());
        assert!(tmp.path().join("gat.yaml").is_file());
    }

    /// If the directory a scope's `gat.yaml` would live under cannot be
    /// created (here, a regular file already occupies that name), the
    /// failure surfaces as a typed `ConfigDirectoryCreate`, not a generic
    /// `anyhow` chain -- and the underlying `io::Error` stays out of the
    /// rendered diagnostic's summary/detail text (only in the technical
    /// source), per the "no raw OS messages" rule already established
    /// for `RepositoryError::CurrentDirectory`.
    #[test]
    fn save_config_scoped_reports_a_typed_error_when_the_parent_directory_cannot_be_created() {
        let tmp = test_repo();
        let repo = crate::test_harness::repository(tmp.path());
        // Occupy `.gat/` with a plain file so `create_dir_all` fails.
        std::fs::remove_dir_all(tmp.path().join(".gat")).ok();
        std::fs::write(tmp.path().join(".gat"), b"not a directory").unwrap();

        let cfg = gat_core::config::Config::default();
        let err = repo
            .write_scoped_config_fixture(&cfg, ConfigScope::Local)
            .unwrap_err();
        assert!(
            matches!(
                err,
                RepositoryError::ConfigDirectoryCreate {
                    scope: ConfigScope::Local,
                    ..
                }
            ),
            "expected ConfigDirectoryCreate, got {err:?}"
        );
    }

    /// If the `gat.yaml` path itself is occupied by a directory, the
    /// atomic write fails and surfaces as a typed `ConfigWrite` wrapping
    /// the typed `atomic::AtomicError` directly.
    #[test]
    fn save_config_scoped_reports_a_typed_error_when_the_write_itself_fails() {
        let tmp = test_repo();
        let repo = crate::test_harness::repository(tmp.path());
        std::fs::remove_file(tmp.path().join("gat.yaml")).ok();
        std::fs::create_dir_all(tmp.path().join("gat.yaml")).unwrap();

        let cfg = gat_core::config::Config::default();
        let err = repo
            .write_scoped_config_fixture(&cfg, ConfigScope::Project)
            .unwrap_err();
        assert!(
            matches!(
                err,
                RepositoryError::ConfigWrite {
                    scope: ConfigScope::Project,
                    ..
                }
            ),
            "expected ConfigWrite, got {err:?}"
        );
    }
}

#[cfg(test)]
mod revision_tests {
    use super::*;

    #[test]
    fn stale_or_foreign_scoped_candidates_cannot_overwrite_a_document() {
        let first = tempfile::tempdir().unwrap();
        let second = tempfile::tempdir().unwrap();
        let invocation = crate::Invocation::from_pairs([] as [(&str, &str); 0]).unwrap();
        let repo = invocation.repository_at(first.path().to_path_buf());
        let foreign = invocation.repository_at(second.path().to_path_buf());
        let layers = repo.load_config_layers().unwrap();
        let mut candidate = Config::default();
        candidate.sync.auto_fetch = Some(true);
        let foreign_edit = foreign
            .begin_configuration_edit(ConfigScope::Project)
            .unwrap();
        assert!(matches!(
            foreign_edit.commit(&layers, &candidate),
            Err(RepositoryError::ConfigurationChanged { .. })
        ));
        repo.write_config_fixture(&candidate).unwrap();
        let edit = repo.begin_configuration_edit(ConfigScope::Project).unwrap();
        assert!(matches!(
            edit.commit(&layers, &Config::default()),
            Err(RepositoryError::ConfigurationChanged {
                scope: ConfigScope::Project
            })
        ));
        assert_eq!(
            repo.load_config_scoped(ConfigScope::Project)
                .unwrap()
                .sync
                .auto_fetch,
            Some(true)
        );
    }

    #[test]
    fn an_unchanged_candidate_leaves_the_document_as_the_user_wrote_it() {
        let directory = tempfile::tempdir().unwrap();
        let repo = crate::test_harness::repository(directory.path());
        let edit = repo.begin_configuration_edit(ConfigScope::Project).unwrap();
        let path = directory.path().join("gat.yaml");
        let layers = repo.load_config_layers().unwrap();
        let candidate = Config::default();
        assert!(!edit.commit(&layers, &candidate).unwrap());
        assert!(!path.exists());

        let text = "# keep this comment\nsync:\n  auto_fetch: true\n";
        std::fs::write(&path, text).unwrap();
        let layers = repo.load_config_layers().unwrap();
        let mut candidate = layers.scoped(ConfigScope::Project).clone();
        assert!(!edit.commit(&layers, &candidate).unwrap());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
        candidate.sync.auto_fetch = Some(false);
        assert!(edit.commit(&layers, &candidate).unwrap());
        assert_ne!(std::fs::read_to_string(&path).unwrap(), text);
    }

    #[test]
    fn changed_global_dependency_invalidates_a_project_candidate() {
        let home = tempfile::tempdir().unwrap();
        let directory = tempfile::tempdir().unwrap();
        let repo = crate::test_harness::repository_with_home(directory.path(), home.path());
        let edit = repo.begin_configuration_edit(ConfigScope::Project).unwrap();
        let layers = repo.load_config_layers().unwrap();
        let mut global = Config::default();
        global.sync.auto_fetch = Some(true);
        repo.write_scoped_config_fixture(&global, ConfigScope::Global)
            .unwrap();
        assert!(matches!(
            edit.commit(&layers, &Config::default()),
            Err(RepositoryError::ConfigurationChanged {
                scope: ConfigScope::Global
            })
        ));
    }
}
