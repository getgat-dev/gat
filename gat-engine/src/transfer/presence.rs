//! Remote-presence obligations, probe failures and physical probe batching.

use super::diagnostic_remote;
use crate::path_policy::{EffectivePathPolicy, ResolvedRemote};
use crate::remote_catalog::RemoteCatalog;
use crate::remote_session::{OpenError, RemoteSessionError};
use gat_core::lexical_path::GatPath;
use gat_core::oid::Oid;
use std::error::Error;
use std::sync::Arc;

mod batch;
pub(crate) use batch::{AdmittedPresence, PresenceGroups, presence_stream};

#[derive(Debug, thiserror::Error)]
pub(crate) enum PresenceProbeError {
    #[error("presence check cancelled")]
    Cancelled,
    #[error("presence task failed")]
    Task(#[source] Arc<tokio::task::JoinError>),
    #[error("presence batch omitted an admitted result")]
    Incomplete,
    #[error("file presence check failed")]
    File(#[from] std::io::Error),
    #[error("remote presence check failed")]
    Remote(#[source] gat_io::RemoteError),
}

/// One streamed obligation whose object presence should be checked against
/// its already-resolved remote.
pub trait RemotePresenceObligation {
    fn oid(&self) -> Oid;
    fn resolved_remote(&self) -> &ResolvedRemote;
    fn representative_path(&self) -> &GatPath;
}

/// Everything a remote-presence probe can fail with.
#[derive(Debug, thiserror::Error)]
pub enum RemotePresenceError {
    #[error(transparent)]
    Identity(#[from] crate::RemoteIdentityError),
    #[error("presence check cancelled")]
    Cancelled,
    #[error("could not open remote `{remote_name}` for `{path}`")]
    RemoteOpen {
        remote_name: Arc<str>,
        route: Option<super::TransferRoute>,
        path: GatPath,
        #[source]
        source: Box<RemoteSessionError>,
    },
    #[error("could not check remote `{remote_name}` for `{path}`")]
    PresenceCheck {
        remote_name: Arc<str>,
        route: Option<super::TransferRoute>,
        path: GatPath,
        #[source]
        source: Box<dyn Error + Send + Sync>,
    },
}

impl RemotePresenceError {
    pub(crate) fn remote_open<T: RemotePresenceObligation>(
        catalog: &RemoteCatalog,
        policy: &EffectivePathPolicy,
        obligation: &T,
        error: OpenError,
    ) -> Self {
        let OpenError::Failed(source) = error else {
            return Self::Cancelled;
        };
        let (remote_name, route) = diagnostic_remote(catalog, policy, obligation.resolved_remote());
        Self::RemoteOpen {
            remote_name,
            route,
            path: obligation.representative_path().clone(),
            source: Box::new(source),
        }
    }

    pub(crate) fn presence_check<T: RemotePresenceObligation>(
        catalog: &RemoteCatalog,
        policy: &EffectivePathPolicy,
        obligation: &T,
        source: PresenceProbeError,
    ) -> Self {
        if matches!(source, PresenceProbeError::Cancelled) {
            return Self::Cancelled;
        }
        let (remote_name, route) = diagnostic_remote(catalog, policy, obligation.resolved_remote());
        Self::PresenceCheck {
            remote_name,
            route,
            path: obligation.representative_path().clone(),
            source: Box::new(source),
        }
    }
}
