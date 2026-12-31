//! `gat route` orchestration over repository-scoped configuration services.

use std::collections::BTreeMap;

use super::resource::{
    EditableResource, NamedResource, ResourceEdit, ResourceKind, ResourceScopeError,
    defining_scope, definition, definitions,
};
use crate::Repository;
use crate::RepositoryError;
use gat_core::config::{
    Config, ConfigScope, RESERVED_DEFAULT_ROUTE_NAME, RemoteConfig, RouteConfig,
};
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
        let (route, scope) = definition::<RouteConfig>(layers, name)?;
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
    Scope(#[from] ResourceScopeError),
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

impl NamedResource for RouteConfig {
    type Name = RouteName;

    fn entries(config: &Config) -> &BTreeMap<Self::Name, Self> {
        &config.routes.by_name
    }
}

impl EditableResource for RouteConfig {
    const KIND: ResourceKind = ResourceKind::Route;
    const RESERVED_NAME: &'static str = RESERVED_DEFAULT_ROUTE_NAME;
    type Error = RouteError;

    fn entries_mut(config: &mut Config) -> &mut BTreeMap<Self::Name, Self> {
        &mut config.routes.by_name
    }

    fn reserved(_name: Self::Name) -> Self::Error {
        RouteError::ReservedName
    }

    fn already_exists(name: Self::Name) -> Self::Error {
        RouteError::AlreadyExists { name }
    }

    fn not_found(name: Self::Name) -> Self::Error {
        RouteError::NotFound { name }
    }
}

type Result<T> = std::result::Result<T, RouteError>;

pub fn route(repo: &Repository, request: RouteRequest) -> Result<RouteOutcome> {
    match request {
        RouteRequest::List => {
            let layers = repo.load_config_layers()?;
            let routes = definitions::<RouteConfig>(&layers)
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
            let definition = RouteConfig {
                path: path.clone(),
                remote: remote.clone(),
            };
            ResourceEdit::begin(repo, scope)?.add(&name, definition, |layers| {
                validate_remote_exists(layers, &remote)
            })?;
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
            let new_remote = remote.clone();
            let (RouteConfig { path, remote }, changed) = ResourceEdit::begin(repo, scope)?
                .update(
                    &name,
                    |layers| {
                        remote
                            .as_ref()
                            .map_or(Ok(()), |remote| validate_remote_exists(layers, remote))
                    },
                    |route: &mut RouteConfig| {
                        if let Some(path) = path {
                            route.path = path;
                        }
                        if let Some(remote) = new_remote {
                            route.remote = remote;
                        }
                    },
                )?;
            Ok(RouteOutcome::Updated {
                scope,
                name,
                path,
                remote,
                changed,
            })
        }
        RouteRequest::Remove { name, scope } => {
            let revealed = ResourceEdit::begin(repo, scope)?.remove::<RouteConfig>(&name)?;
            Ok(RouteOutcome::Removed {
                scope,
                name,
                revealed,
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
    defining_scope::<RemoteConfig>(layers, remote).is_some()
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
