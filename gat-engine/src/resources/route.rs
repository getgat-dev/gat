//! `gat route` orchestration over repository-scoped configuration services.

use crate::Repository;
use crate::RepositoryError;
use gat_core::config::{ConfigScope, RESERVED_DEFAULT_ROUTE_NAME, RouteConfig};
use gat_core::lexical_path::GatPath;
use gat_core::name::{RemoteName, RouteName};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RouteRequest {
    List,
    Add {
        name: RouteName,
        remote: RemoteName,
        path: GatPath,
        scope: ConfigScope,
    },
    Update {
        name: RouteName,
        remote: Option<RemoteName>,
        path: Option<GatPath>,
        scope: ConfigScope,
    },
    Remove {
        name: RouteName,
        scope: ConfigScope,
    },
    Show {
        name: RouteName,
    },
}

/// The winning route definition and the availability of its destination.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RouteRecord {
    pub name: RouteName,
    pub path: GatPath,
    pub remote: RemoteName,
    pub remote_defined: bool,
    pub scope: ConfigScope,
}

impl RouteRecord {
    fn new(
        layers: &crate::ConfigLayers,
        name: &RouteName,
        route: &RouteConfig,
        scope: ConfigScope,
    ) -> Self {
        Self {
            name: name.clone(),
            path: route.path.clone(),
            remote: route.remote.clone(),
            remote_defined: remote_defined(layers, &route.remote),
            scope,
        }
    }

    pub(super) fn find(layers: &crate::ConfigLayers, name: &RouteName) -> Option<Self> {
        let (route, scope) = super::resource::definition(layers, |c| c.routes.by_name.get(name))?;
        Some(Self::new(layers, name, route, scope))
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RouteOutcome {
    List {
        routes: Vec<RouteRecord>,
        default_remote: Option<super::RemoteDefault>,
    },
    Added {
        /// Scope the change was written to.
        scope: ConfigScope,
        name: RouteName,
        path: GatPath,
        remote: RemoteName,
    },
    Updated {
        /// Scope the change was written to.
        scope: ConfigScope,
        name: RouteName,
        path: GatPath,
        remote: RemoteName,
        changed: bool,
    },
    Removed {
        /// Scope the change was written to.
        scope: ConfigScope,
        name: RouteName,
        revealed: Option<ConfigScope>,
    },
    Show(RouteRecord),
}

#[derive(Debug, thiserror::Error)]
pub enum RouteError {
    #[error(transparent)]
    Scope(#[from] super::resource::ResourceScopeError),
    #[error("no remote named `{remote}`")]
    UnknownRemote { remote: RemoteName },

    #[error("route name is reserved")]
    ReservedName,

    #[error("route `{name}` already exists")]
    AlreadyExists { name: RouteName },

    #[error("no route named `{name}`")]
    NotFound { name: RouteName },

    #[error(transparent)]
    Repository(Box<RepositoryError>),
}

impl From<RepositoryError> for RouteError {
    fn from(error: RepositoryError) -> Self {
        Self::Repository(Box::new(error))
    }
}

type Result<T> = std::result::Result<T, RouteError>;

pub fn route(repo: &Repository, request: RouteRequest) -> Result<RouteOutcome> {
    match request {
        RouteRequest::List => {
            let layers = repo.load_config_layers()?;
            let routes = super::resource::definitions(&layers, |c| &c.routes.by_name)
                .into_iter()
                .map(|(name, (route, scope))| RouteRecord::new(&layers, name, route, scope))
                .collect();
            Ok(RouteOutcome::List {
                routes,
                default_remote: super::RemoteDefault::effective(&layers),
            })
        }
        RouteRequest::Add {
            name,
            remote,
            path,
            scope,
        } => {
            let edit = repo.begin_configuration_edit()?;
            let layers = repo.load_config_layers()?;
            super::resource::check_add_scope(
                &layers,
                super::resource::ResourceKind::Route,
                name.as_str(),
                scope,
                |c| c.routes.by_name.contains_key(&name),
            )?;
            if name.as_str() == RESERVED_DEFAULT_ROUTE_NAME {
                return Err(RouteError::ReservedName);
            }
            validate_remote_exists(&layers, &remote)?;
            let mut cfg = layers.scoped(scope).clone();
            if cfg.routes.by_name.contains_key(&name) {
                return Err(RouteError::AlreadyExists { name });
            }
            cfg.routes.by_name.insert(
                name.clone(),
                RouteConfig {
                    path: path.clone(),
                    remote: remote.clone(),
                },
            );
            edit.commit(&layers, &cfg, scope)?;
            Ok(RouteOutcome::Added {
                scope,
                name,
                path,
                remote,
            })
        }
        RouteRequest::Update {
            name,
            remote,
            path,
            scope,
        } => {
            let edit = repo.begin_configuration_edit()?;
            let layers = repo.load_config_layers()?;
            super::resource::check_scope(
                &layers,
                super::resource::ResourceKind::Route,
                name.as_str(),
                scope,
                |c| c.routes.by_name.contains_key(&name),
            )?;
            if let Some(remote) = &remote {
                validate_remote_exists(&layers, remote)?;
            }
            let mut cfg = layers.scoped(scope).clone();
            let route = cfg
                .routes
                .by_name
                .get_mut(&name)
                .ok_or_else(|| RouteError::NotFound { name: name.clone() })?;
            if let Some(path) = path {
                route.path = path;
            }
            if let Some(remote) = remote {
                route.remote = remote;
            }
            let RouteConfig { path, remote } = route.clone();
            let changed = edit.commit(&layers, &cfg, scope)?;
            Ok(RouteOutcome::Updated {
                scope,
                name,
                path,
                remote,
                changed,
            })
        }
        RouteRequest::Remove { name, scope } => {
            let edit = repo.begin_configuration_edit()?;
            let layers = repo.load_config_layers()?;
            super::resource::check_scope(
                &layers,
                super::resource::ResourceKind::Route,
                name.as_str(),
                scope,
                |c| c.routes.by_name.contains_key(&name),
            )?;
            let mut cfg = layers.scoped(scope).clone();
            if cfg.routes.by_name.remove(&name).is_none() {
                return Err(RouteError::NotFound { name });
            }
            edit.commit(&layers, &cfg, scope)?;
            Ok(RouteOutcome::Removed {
                scope,
                revealed: super::resource::revealed_scope(&layers, scope, |c| {
                    c.routes.by_name.contains_key(&name)
                }),
                name,
            })
        }
        RouteRequest::Show { name } => {
            let layers = repo.load_config_layers()?;
            RouteRecord::find(&layers, &name)
                .map(RouteOutcome::Show)
                .ok_or(RouteError::NotFound { name })
        }
    }
}

fn remote_defined(layers: &crate::ConfigLayers, remote: &RemoteName) -> bool {
    super::resource::definition(layers, |c| c.remotes.by_name.get(remote)).is_some()
}

fn validate_remote_exists(layers: &crate::ConfigLayers, remote: &RemoteName) -> Result<()> {
    if remote_defined(layers, remote) {
        Ok(())
    } else {
        Err(RouteError::UnknownRemote {
            remote: remote.clone(),
        })
    }
}
