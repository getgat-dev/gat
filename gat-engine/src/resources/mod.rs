//! Semantic resource operations; generic document publication stays internal.
mod remote;
pub use remote::{RemoteDefault, RemoteError, RemoteOutcome, RemoteRecord, RemoteRequest, remote};
mod route;
pub use route::{RouteError, RouteOutcome, RouteRecord, RouteRequest, route};
mod saved_selection;
pub use saved_selection::{
    SavedSelectionError, SelectionDefault, SelectionOutcome, SelectionRecord, SelectionRequest,
    named_selection, saved_selection,
};
mod mount;
pub use mount::{
    MountAddRequest, MountDetails, MountError, MountOutcome, MountRecord, MountRequest,
    MountRouteBootstrap, MountUpdateRequest, mount,
};
mod resource;
pub(crate) use resource::defining_scope;
pub use resource::{ResourceKind, ResourceScopeError};

/// An exclusive action on a named-resource default.
///
/// A request cannot combine setting a name with unsetting the default:
/// ```compile_fail
/// use gat_engine::{DefaultAction, RemoteRequest};
/// use gat_core::config::ConfigScope;
/// let request = RemoteRequest::Default {
///     action: DefaultAction::Unset,
///     name: Some("archive".into()),
///     scope: ConfigScope::Project,
/// };
/// ```
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DefaultAction<Name> {
    Get,
    Set(Name),
    Unset,
}

impl<Name> DefaultAction<Name> {
    const fn name(&self) -> Option<&Name> {
        match self {
            Self::Set(name) => Some(name),
            Self::Get | Self::Unset => None,
        }
    }
}

/// A chosen default with no corresponding definition in any scope.
/// Inspection reports this without failing or hiding the remaining definitions.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UndefinedDefault<Name> {
    pub name: Name,
    pub chosen_in: gat_core::config::ConfigScope,
}
