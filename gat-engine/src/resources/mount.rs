//! `gat mount` orchestration over engine-owned source and mutation services.

use std::collections::BTreeMap;

use super::resource::NamedResource;
use crate::mount::MountSourceOrigin;
use crate::{
    ConfigLayers, LockedMount, MountChange, MountSourceError, MountSourceErrorKind,
    MountSourceLocation, MountTransition, MountWorkflowError, PreparedMountSource, Repository,
    RepositoryError,
};
use gat_core::config::{
    Config, ConfigScope, MountConfig, RESERVED_DEFAULT_ROUTE_NAME, RemoteConfig, RouteConfig,
    RoutesConfig,
};
use gat_core::git::{GitCommitId, GitRevisionSpec};
use gat_core::git_location::GitLocationSpec;
use gat_core::globs::GatGlobPattern;
use gat_core::lexical_path::{GatPath, GatSubpath};
use gat_core::name::{MountName, RemoteName, RouteName};
use gat_core::progress::ProgressReporter;
use gat_core::selection::Selection;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MountRequest {
    List,
    Show {
        name: MountName,
    },
    Add(MountAddRequest),
    Update(MountUpdateRequest),
    Remove {
        name: MountName,
        detach_only: bool,
        scope: ConfigScope,
    },
}

/// Defines a new mount at `scope` and imports its source rows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MountAddRequest {
    pub name: MountName,
    pub location: GitLocationSpec,
    /// `None` infers the target from the source location.
    pub target: Option<GatPath>,
    pub path: GatSubpath,
    pub revision: Option<GitRevisionSpec>,
    /// Remote for the bootstrapped target route; `None` uses the default.
    pub remote: Option<RemoteName>,
    /// Skips bootstrapping a route for the mount target.
    pub no_setup: bool,
    pub include: Vec<GatGlobPattern>,
    pub exclude: Vec<GatGlobPattern>,
    pub scope: ConfigScope,
}

/// Changes an existing mount defined at `scope`; each `None` keeps the
/// current value.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MountUpdateRequest {
    pub name: MountName,
    pub location: Option<GitLocationSpec>,
    pub target: Option<GatPath>,
    pub path: Option<GatSubpath>,
    pub revision: Option<GitRevisionSpec>,
    /// Remote for the bootstrapped target route; `None` uses the default.
    pub remote: Option<RemoteName>,
    /// Skips bootstrapping a route for the mount target.
    pub no_setup: bool,
    pub include: Option<Vec<GatGlobPattern>>,
    pub exclude: Option<Vec<GatGlobPattern>>,
    pub scope: ConfigScope,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MountRecord {
    pub name: MountName,
    pub target: GatPath,
    pub location: GitLocationSpec,
    pub revision: Option<GitRevisionSpec>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MountRouteBootstrap {
    pub name: RouteName,
    pub path: GatPath,
    pub remote: RemoteName,
    pub previous: Option<RemoteName>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MountDetails {
    pub name: MountName,
    pub location: GitLocationSpec,
    pub path: GatSubpath,
    pub target: GatPath,
    pub revision: Option<GitRevisionSpec>,
    pub revision_lock: Option<GitCommitId>,
    pub include: Vec<GatGlobPattern>,
    pub exclude: Vec<GatGlobPattern>,
    pub tracked_rows: u64,
    pub route: Option<super::RouteRecord>,
    pub default_remote: Option<super::RemoteDefault>,
    pub scope: ConfigScope,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MountOutcome {
    List(Vec<MountRecord>),
    Show(Box<MountDetails>),
    Added {
        /// Scope the change was written to, including any bootstrapped route.
        scope: ConfigScope,
        name: MountName,
        target: GatPath,
        entries: usize,
        route: Option<MountRouteBootstrap>,
    },
    Updated {
        /// Scope the change was written to, including any bootstrapped route.
        scope: ConfigScope,
        name: MountName,
        target: GatPath,
        removed: usize,
        added: usize,
        route: Option<MountRouteBootstrap>,
    },
    Removed {
        /// Scope the change was written to.
        scope: ConfigScope,
        name: MountName,
        target: GatPath,
        owned_rows: u64,
        detach_only: bool,
        route_remaining: Option<super::RouteRecord>,
    },
}

#[derive(Debug, thiserror::Error)]
pub enum MountError {
    #[error("the mount target conflicts with a root-owned path")]
    RootOwnedAssets { path: GatPath },
    #[error("no mount named `{name}`")]
    NotFound { name: MountName },
    #[error("mount `{name}` already exists")]
    AlreadyExists { name: MountName },
    #[error("mount `{name}` is shadowed by {shadowing_scope}")]
    ShadowedOnAdd {
        name: MountName,
        shadowing_scope: ConfigScope,
    },
    #[error("mount `{name}` would shadow the definition at {existing_scope}")]
    WouldShadowExisting {
        name: MountName,
        existing_scope: ConfigScope,
    },
    #[error("mount `{name}` is shadowed by {shadowing_scope}")]
    ShadowedOnMutate {
        name: MountName,
        shadowing_scope: ConfigScope,
    },
    #[error("removing mount `{name}` would change ownership under `{revealed_target}`")]
    RemovalWouldRevealOwnershipChange {
        name: MountName,
        revealed_scope: ConfigScope,
        revealed_target: GatPath,
    },
    #[error("mount `{name}` is defined at {actual_scope}, not {requested_scope}")]
    WrongScope {
        name: MountName,
        requested_scope: ConfigScope,
        actual_scope: ConfigScope,
    },
    #[error("no gat remote named `{name}`")]
    ExplicitRemoteNotFound { name: RemoteName },
    #[error("route `{route}` is defined above the requested write scope")]
    RouteScopeConflict {
        route: RouteName,
        target: GatPath,
        remote: RemoteName,
        defining_scope: ConfigScope,
        write_scope: ConfigScope,
    },
    #[error("could not prepare mount source")]
    Source {
        kind: MountSourceErrorKind,
        location: GitLocationSpec,
        revision: Option<GitRevisionSpec>,
        #[source]
        source: Box<MountSourceError>,
    },
    #[error(transparent)]
    ReadLock(crate::RepositoryAccessError),
    #[error(transparent)]
    Repository(Box<RepositoryError>),
    #[error(transparent)]
    Workflow(Box<MountWorkflowError>),
}

impl From<RepositoryError> for MountError {
    fn from(error: RepositoryError) -> Self {
        Self::Repository(Box::new(error))
    }
}

impl From<MountWorkflowError> for MountError {
    fn from(error: MountWorkflowError) -> Self {
        Self::Workflow(Box::new(error))
    }
}

impl NamedResource for MountConfig {
    type Name = MountName;

    fn entries(config: &Config) -> &BTreeMap<Self::Name, Self> {
        &config.mounts.by_name
    }
}

type Result<T> = std::result::Result<T, MountError>;

pub fn mount(
    repo: &Repository,
    request: MountRequest,
    progress: &dyn ProgressReporter,
) -> Result<MountOutcome> {
    match request {
        MountRequest::List => list_mounts(repo),
        MountRequest::Show { name } => show_mount(repo, name),
        MountRequest::Add(request) => add_mount(repo, request, progress),
        MountRequest::Update(request) => update_mount(repo, request, progress),
        MountRequest::Remove {
            name,
            detach_only,
            scope,
        } => remove_mount(repo, name, detach_only, scope, progress),
    }
}

fn list_mounts(repo: &Repository) -> Result<MountOutcome> {
    let config = repo.load_config_layers()?.resource_view();
    config
        .mounts
        .validate_effective()
        .map_err(RepositoryError::InvalidEffectiveMounts)?;
    Ok(MountOutcome::List(
        config
            .mounts
            .by_name
            .into_iter()
            .map(|(name, mount)| MountRecord {
                name,
                target: mount.target,
                location: mount.url,
                revision: mount.rev,
            })
            .collect(),
    ))
}

/// Reads the configuration and `gat.lock` only, so it neither waits for a
/// mutation nor writes state.
fn show_mount(repo: &Repository, name: MountName) -> Result<MountOutcome> {
    let layers = repo.load_config_layers()?;
    let config = layers.resource_view();
    config
        .mounts
        .validate_effective()
        .map_err(RepositoryError::InvalidEffectiveMounts)?;
    let Some((source, scope)) = super::resource::definition::<MountConfig>(&layers, &name) else {
        return Err(MountError::NotFound { name });
    };
    let target = &source.target;
    let mut tracked_rows = 0;
    gat_io::LockStore::visit_repository(
        repo.layout(),
        Some(target),
        |path| path.starts_with(target.as_str()),
        |entry| {
            tracked_rows += u64::from(entry.path.is_or_under(target));
            Ok(())
        },
    )
    .map_err(|error| MountError::ReadLock(crate::RepositoryAccessError::from_lock(error)))?;
    let route = config
        .routes
        .route_for(target)
        .and_then(|(name, _)| super::RouteRecord::find(&layers, name));
    Ok(MountOutcome::Show(Box::new(MountDetails {
        name,
        location: source.url.clone(),
        path: source.path.clone(),
        target: target.clone(),
        revision: source.rev.clone(),
        revision_lock: source.rev_lock,
        include: source.include.clone(),
        exclude: source.exclude.clone(),
        tracked_rows,
        route,
        default_remote: super::RemoteDefault::effective(&layers),
        scope,
    })))
}

fn remove_mount(
    repo: &Repository,
    name: MountName,
    detach_only: bool,
    scope: ConfigScope,
    progress: &dyn ProgressReporter,
) -> Result<MountOutcome> {
    repo.mounts()
        .with_locked_config(scope, progress, |mount, layers, effective| {
            let mut post_config = layers.scoped(scope).clone();
            let existing = post_config
                .mounts
                .by_name
                .remove(&name)
                .ok_or_else(|| wrong_scope_or_not_found(layers, &name, scope))?;
            ensure_not_shadowed(layers, &name, scope)?;
            if !detach_only {
                effective
                    .mounts
                    .check_target(&name, &existing.target)
                    .map_err(RepositoryError::InvalidEffectiveMounts)?;
            }

            let post_effective = layers.candidate_effective(scope, &post_config)?;
            ensure_removal_does_not_reveal_ownership_change(
                layers,
                mount,
                &name,
                scope,
                &existing.target,
                detach_only,
            )?;
            // Removing a mount leaves all route definitions untouched. The
            // matching route can belong to a different configuration scope.
            let route_remaining = find_route_by_path(&post_effective.routes, &existing.target)
                .and_then(|(name, _)| super::RouteRecord::find(layers, name));
            let owned_rows = if detach_only {
                let count = mount.desired_count(&existing.target)?;
                mount.detach(scope, &post_config)?;
                count
            } else {
                mount
                    .apply(MountTransition {
                        scope,
                        name: name.clone(),
                        post_config,
                        change: MountChange::Remove {
                            target: existing.target.clone(),
                        },
                    })?
                    .removed as u64
            };
            Ok(MountOutcome::Removed {
                scope,
                name,
                target: existing.target,
                owned_rows,
                detach_only,
                route_remaining,
            })
        })
}

fn add_mount(
    repo: &Repository,
    request: MountAddRequest,
    progress: &dyn ProgressReporter,
) -> Result<MountOutcome> {
    let MountAddRequest {
        name,
        location,
        target,
        path,
        revision,
        remote,
        no_setup,
        include,
        exclude,
        scope,
    } = request;
    // Avoid source preparation for rejected names; recheck under the
    // mutation lock below because configuration can change meanwhile.
    {
        let layers = repo.load_config_layers()?;
        if layers.scoped(scope).mounts.by_name.contains_key(&name) {
            return Err(MountError::AlreadyExists { name });
        }
        ensure_add_not_shadowed(&layers, &name, scope)?;
    }
    let (location, parsed) = parse_source(
        repo,
        &location,
        revision.as_ref(),
        MountSourceOrigin::Argument,
    )?;
    let target = match target {
        Some(target) => target,
        None => parsed
            .inferred_target()
            .map_err(|error| source_error(error, location.clone(), revision.clone()))?,
    };
    let prepared = parsed
        .prepare(revision.as_ref(), progress, &repo.cancellation)
        .map_err(|error| source_error(error, location.clone(), revision.clone()))?;

    repo.mounts()
        .with_locked_config(scope, progress, |mount, layers, _effective_config| {
            let mut scoped = layers.scoped(scope).clone();
            if scoped.mounts.by_name.contains_key(&name) {
                return Err(MountError::AlreadyExists { name });
            }
            ensure_add_not_shadowed(layers, &name, scope)?;

            scoped.mounts.by_name.insert(
                name.clone(),
                MountConfig {
                    url: location,
                    target: target.clone(),
                    path: path.clone(),
                    rev: revision,
                    rev_lock: Some(prepared.rev_lock()),
                    include: include.clone(),
                    exclude: exclude.clone(),
                },
            );
            let effective = layers.candidate_effective(scope, &scoped)?;
            check_no_root_owned_assets(mount, &target, None)?;
            let route = if no_setup {
                None
            } else {
                let setup = StorageSetup {
                    layers,
                    scope,
                    scoped: &mut scoped,
                    effective: &effective,
                    source: prepared.config(),
                };
                setup.bootstrap_route(remote.as_ref(), &target, &name)?
            };
            let selection = Selection::from_scope_patterns(path, include, exclude);
            let applied = mount.apply(MountTransition {
                scope,
                name: name.clone(),
                post_config: scoped,
                change: MountChange::Add {
                    target: target.clone(),
                    source: prepared.into_rows(selection),
                },
            })?;
            Ok(MountOutcome::Added {
                scope,
                name,
                target,
                entries: applied.imported,
                route,
            })
        })
}

impl MountUpdateRequest {
    fn existing<'a>(&self, layers: &'a ConfigLayers) -> Result<&'a MountConfig> {
        let config = layers
            .scoped(self.scope)
            .mounts
            .by_name
            .get(&self.name)
            .ok_or_else(|| wrong_scope_or_not_found(layers, &self.name, self.scope))?;
        ensure_not_shadowed(layers, &self.name, self.scope)?;
        Ok(config)
    }

    fn source<'a>(
        &'a self,
        mount: &'a MountConfig,
    ) -> (&'a GitLocationSpec, Option<&'a GitRevisionSpec>) {
        (
            self.location.as_ref().unwrap_or(&mount.url),
            self.revision.as_ref().or(mount.rev.as_ref()),
        )
    }
}

fn update_mount(
    repo: &Repository,
    request: MountUpdateRequest,
    progress: &dyn ProgressReporter,
) -> Result<MountOutcome> {
    let origin = if request.location.is_some() {
        MountSourceOrigin::Argument
    } else {
        MountSourceOrigin::Saved
    };
    loop {
        // Resolve and fetch outside the mutation lock. Compare the original
        // inputs on reentry, even if saving the URL changes its spelling.
        let layers = repo.load_config_layers()?;
        let (location, revision) = request.source(request.existing(&layers)?);
        let (saved_location, prepared_source) =
            prepare_source(repo, location, revision, origin, progress)?;
        let outcome = repo.mounts().with_locked_config(
            request.scope,
            progress,
            |mount, layers, effective| -> Result<Option<MountOutcome>> {
                let existing = request.existing(layers)?;
                effective
                    .mounts
                    .check_target(&request.name, &existing.target)
                    .map_err(RepositoryError::InvalidEffectiveMounts)?;
                if request.source(existing) != (location, revision) {
                    return Ok(None);
                }
                let target = request
                    .target
                    .clone()
                    .unwrap_or_else(|| existing.target.clone());
                let path = request
                    .path
                    .clone()
                    .unwrap_or_else(|| existing.path.clone());
                let include = request
                    .include
                    .clone()
                    .unwrap_or_else(|| existing.include.clone());
                let exclude = request
                    .exclude
                    .clone()
                    .unwrap_or_else(|| existing.exclude.clone());

                let mut scoped = layers.scoped(request.scope).clone();
                scoped.mounts.by_name.insert(
                    request.name.clone(),
                    MountConfig {
                        url: saved_location,
                        target: target.clone(),
                        path: path.clone(),
                        rev: revision.cloned(),
                        rev_lock: Some(prepared_source.rev_lock()),
                        include: include.clone(),
                        exclude: exclude.clone(),
                    },
                );
                let effective = layers.candidate_effective(request.scope, &scoped)?;
                check_no_root_owned_assets(mount, &target, Some(&existing.target))?;
                let route = if request.no_setup {
                    None
                } else {
                    let setup = StorageSetup {
                        layers,
                        scope: request.scope,
                        scoped: &mut scoped,
                        effective: &effective,
                        source: prepared_source.config(),
                    };
                    setup.bootstrap_route(request.remote.as_ref(), &target, &request.name)?
                };
                let selection = Selection::from_scope_patterns(path, include, exclude);
                let applied = mount.apply(MountTransition {
                    scope: request.scope,
                    name: request.name.clone(),
                    post_config: scoped,
                    change: MountChange::Update {
                        old_target: existing.target.clone(),
                        new_target: target.clone(),
                        source: prepared_source.into_rows(selection),
                    },
                })?;
                Ok(Some(MountOutcome::Updated {
                    scope: request.scope,
                    name: request.name.clone(),
                    target,
                    removed: applied.removed,
                    added: applied.imported,
                    route,
                }))
            },
        )?;

        if let Some(outcome) = outcome {
            return Ok(outcome);
        }
    }
}

fn parse_source(
    repo: &Repository,
    location: &GitLocationSpec,
    revision: Option<&GitRevisionSpec>,
    origin: MountSourceOrigin,
) -> Result<(GitLocationSpec, MountSourceLocation)> {
    MountSourceLocation::parse(repo, location, origin)
        .map_err(|error| source_error(error, location.clone(), revision.cloned()))
}

fn prepare_source(
    repo: &Repository,
    location: &GitLocationSpec,
    revision: Option<&GitRevisionSpec>,
    origin: MountSourceOrigin,
    progress: &dyn ProgressReporter,
) -> Result<(GitLocationSpec, PreparedMountSource)> {
    let (location, parsed) = parse_source(repo, location, revision, origin)?;
    let source = parsed
        .prepare(revision, progress, &repo.cancellation)
        .map_err(|error| source_error(error, location.clone(), revision.cloned()))?;
    Ok((location, source))
}

fn source_error(
    source: MountSourceError,
    location: GitLocationSpec,
    revision: Option<GitRevisionSpec>,
) -> MountError {
    MountError::Source {
        kind: source.kind(),
        location,
        revision,
        source: Box::new(source),
    }
}

fn check_no_root_owned_assets(
    mount: &mut LockedMount<'_, '_>,
    path: &GatPath,
    exclude_prefix: Option<&GatPath>,
) -> Result<()> {
    if mount.has_root_owned_assets(path, exclude_prefix)? {
        Err(MountError::RootOwnedAssets { path: path.clone() })
    } else {
        Ok(())
    }
}

fn ensure_add_not_shadowed(
    layers: &ConfigLayers,
    name: &MountName,
    scope: ConfigScope,
) -> Result<()> {
    if let Some(shadowing_scope) = layers.shadowing_mount_scope(name, scope) {
        return Err(MountError::ShadowedOnAdd {
            name: name.clone(),
            shadowing_scope,
        });
    }
    if let Some((existing_scope, _)) = layers.lower_mount_target(name, scope) {
        return Err(MountError::WouldShadowExisting {
            name: name.clone(),
            existing_scope,
        });
    }
    Ok(())
}

fn ensure_not_shadowed(layers: &ConfigLayers, name: &MountName, scope: ConfigScope) -> Result<()> {
    if let Some(shadowing_scope) = layers.shadowing_mount_scope(name, scope) {
        return Err(MountError::ShadowedOnMutate {
            name: name.clone(),
            shadowing_scope,
        });
    }
    Ok(())
}

fn wrong_scope_or_not_found(
    layers: &ConfigLayers,
    name: &MountName,
    requested_scope: ConfigScope,
) -> MountError {
    match super::defining_scope::<MountConfig>(layers, name) {
        Some(actual_scope) if actual_scope != requested_scope => MountError::WrongScope {
            name: name.clone(),
            requested_scope,
            actual_scope,
        },
        _ => MountError::NotFound { name: name.clone() },
    }
}

fn ensure_removal_does_not_reveal_ownership_change(
    layers: &ConfigLayers,
    mount: &mut LockedMount<'_, '_>,
    name: &MountName,
    scope: ConfigScope,
    removed_target: &GatPath,
    detach_only: bool,
) -> Result<()> {
    if let Some((revealed_scope, target)) =
        layers.revealed_mount_target(name, scope, removed_target)
        && mount.has_root_owned_assets(target, (!detach_only).then_some(removed_target))?
    {
        return Err(MountError::RemovalWouldRevealOwnershipChange {
            name: name.clone(),
            revealed_scope,
            revealed_target: target.clone(),
        });
    }
    Ok(())
}

fn find_route_by_path<'a>(
    routes: &'a RoutesConfig,
    path: &GatPath,
) -> Option<(&'a RouteName, &'a RouteConfig)> {
    routes.by_name.iter().find(|(_, route)| route.path == *path)
}

/// Stores what a mount needs to transfer its files in the configuration that
/// will be written at `scope`.
struct StorageSetup<'a> {
    layers: &'a ConfigLayers,
    scope: ConfigScope,
    /// The configuration to write, and what it puts into effect.
    scoped: &'a mut Config,
    effective: &'a Config,
    source: &'a Config,
}

impl StorageSetup<'_> {
    /// Routes the mount's target to `explicit`, or to the source's default
    /// remote unless the target already has a route.
    fn bootstrap_route(
        mut self,
        explicit: Option<&RemoteName>,
        target: &GatPath,
        mount_name: &MountName,
    ) -> Result<Option<MountRouteBootstrap>> {
        let remote = if let Some(name) = explicit {
            Some(self.explicit_remote(name)?)
        } else if find_route_by_path(&self.effective.routes, target).is_some() {
            None
        } else {
            self.default_remote()
        };
        match remote {
            Some(remote) => self.write_route_if_changed(target, &remote, mount_name),
            None => Ok(None),
        }
    }

    fn explicit_remote(&mut self, name: &RemoteName) -> Result<RemoteName> {
        if self.effective.remotes.by_name.contains_key(name) {
            return Ok(name.clone());
        }
        let Some(remote) = self.source.remotes.by_name.get(name) else {
            return Err(MountError::ExplicitRemoteNotFound { name: name.clone() });
        };
        Ok(self.reuse_by_url_or_import(name, remote))
    }

    fn default_remote(&mut self) -> Option<RemoteName> {
        let name = self.source.remotes.default.as_ref()?;
        let remote = self.source.remotes.by_name.get(name)?;
        Some(self.reuse_by_url_or_import(name, remote))
    }

    /// A saved route must reach the source URL both here and where the
    /// configuration is used without this checkout's higher-scope overrides.
    fn reuse_by_url_or_import(
        &mut self,
        preferred: &RemoteName,
        remote: &RemoteConfig,
    ) -> RemoteName {
        let matches_at_write_scope = |name: &RemoteName| {
            ConfigScope::ALL
                .into_iter()
                .rev()
                .filter(|scope| scope.precedence() <= self.scope.precedence())
                .find_map(|scope| self.layers.scoped(scope).remotes.by_name.get(name))
                .is_some_and(|saved| saved.url == remote.url)
        };
        if let Some((name, _)) = self
            .effective
            .remotes
            .by_name
            .iter()
            .find(|(name, current)| current.url == remote.url && matches_at_write_scope(name))
        {
            return name.clone();
        }
        let name = RemoteName::from_string(unused_name(preferred.as_str(), |candidate| {
            self.effective.remotes.by_name.contains_key(candidate)
        }));
        self.scoped
            .remotes
            .by_name
            .insert(name.clone(), remote.clone());
        name
    }

    fn write_route_if_changed(
        &mut self,
        target: &GatPath,
        remote: &RemoteName,
        mount_name: &MountName,
    ) -> Result<Option<MountRouteBootstrap>> {
        let routes = &self.effective.routes;
        let existing = find_route_by_path(routes, target);
        let previous = existing.map(|(_, route)| route.remote.clone());
        if previous.as_ref() == Some(remote) {
            return Ok(None);
        }
        let name = if let Some((name, _)) = existing {
            if let Some(defining_scope) = super::defining_scope::<RouteConfig>(self.layers, name)
                && self.scope.precedence() < defining_scope.precedence()
            {
                return Err(MountError::RouteScopeConflict {
                    route: name.clone(),
                    target: target.clone(),
                    remote: remote.clone(),
                    defining_scope,
                    write_scope: self.scope,
                });
            }
            name.clone()
        } else {
            RouteName::from_string(unused_name(mount_name.as_str(), |candidate| {
                candidate == RESERVED_DEFAULT_ROUTE_NAME || routes.by_name.contains_key(candidate)
            }))
        };
        self.scoped.routes.by_name.insert(
            name.clone(),
            RouteConfig {
                path: target.clone(),
                remote: remote.clone(),
            },
        );
        Ok(Some(MountRouteBootstrap {
            name,
            path: target.clone(),
            remote: remote.clone(),
            previous,
        }))
    }
}

/// `preferred`, or the first of `preferred-2`, `preferred-3`, ... not in use.
fn unused_name(preferred: &str, is_used: impl Fn(&str) -> bool) -> String {
    let mut candidate = preferred.to_owned();
    let mut suffix = 1;
    while is_used(&candidate) {
        suffix += 1;
        candidate = format!("{preferred}-{suffix}");
    }
    candidate
}
