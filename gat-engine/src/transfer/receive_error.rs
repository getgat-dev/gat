//! The one failure type for receiving a route-resolved object into the cache,
//! shared by the fail-fast download and best-effort repair coordinators.

use super::receive::{ReceiveObject, WorkerError};
use super::{
    TransferCacheError, TransferCacheOperation, TransferRoute, diagnostic_remote, remote_context,
};
use crate::path_policy::EffectivePathPolicy;
use crate::remote_catalog::RemoteCatalog;
use crate::remote_open::RemoteOpenError;
use crate::remote_session::OpenError;
use gat_core::lexical_path::GatPath;
use gat_core::oid::Oid;
use gat_io::{CacheError, RemoteErrorClass};
use std::error::Error;
use std::sync::Arc;

/// Everything receiving one route-resolved object can fail with.
#[derive(Debug, thiserror::Error)]
pub enum ReceiveError {
    #[error("receive cancelled")]
    Cancelled,
    #[error(
        "could not resolve/open {} for `{path}`",
        remote_context(.remote_name, .route.as_ref())
    )]
    RemoteOpen {
        remote_name: Arc<str>,
        route: Option<TransferRoute>,
        path: GatPath,
        source: Box<RemoteOpenError>,
    },
    #[error(
        "could not read from {} selected by `{path}`",
        remote_context(.remote_name, .route.as_ref())
    )]
    RemoteRead {
        kind: RemoteErrorClass,
        remote_name: Arc<str>,
        route: Option<TransferRoute>,
        path: GatPath,
        source: Box<dyn Error + Send + Sync>,
    },
    #[error("{0}")]
    Cache(#[source] TransferCacheError),
    #[error("received object hash mismatch for `{path}`: expected {expected}, got {actual}")]
    HashMismatch {
        path: GatPath,
        expected: Oid,
        actual: Oid,
    },
    #[error("the receive task for `{path}` did not complete normally")]
    TaskFailed {
        path: GatPath,
        source: tokio::task::JoinError,
    },
}

impl ReceiveError {
    /// Whether the failure lies with a remote (opening or reading it, or
    /// bytes it served that do not match their OID) rather than with local
    /// state such as the cache, or with cancellation. A best-effort caller
    /// may ignore remote failures; every other failure must propagate.
    #[must_use]
    pub const fn is_remote(&self) -> bool {
        match self {
            Self::RemoteOpen { .. } | Self::RemoteRead { .. } | Self::HashMismatch { .. } => true,
            Self::Cancelled | Self::Cache(_) | Self::TaskFailed { .. } => false,
        }
    }

    /// Whether the remote was read and does not hold the object.
    pub(super) const fn is_absent_object(&self) -> bool {
        matches!(
            self,
            Self::RemoteRead {
                kind: RemoteErrorClass::NotFound,
                ..
            }
        )
    }

    /// A failure to open the remote `object` is routed to.
    pub(super) fn remote_open(
        catalog: &RemoteCatalog,
        policy: &EffectivePathPolicy,
        object: &ReceiveObject,
        error: OpenError,
    ) -> Self {
        let OpenError::Failed(source) = error else {
            return Self::Cancelled;
        };
        let (remote_name, route) = diagnostic_remote(catalog, policy, &object.remote);
        Self::RemoteOpen {
            remote_name,
            route,
            path: object.representative_path.clone(),
            source: Box::new(source),
        }
    }

    pub(super) fn cache(
        operation: TransferCacheOperation,
        path: &GatPath,
        source: CacheError,
    ) -> Self {
        Self::Cache(TransferCacheError::new(operation, path.clone(), source))
    }

    /// Classifies a receive worker's failure for `object`.
    pub(super) fn from_worker(
        catalog: &RemoteCatalog,
        policy: &EffectivePathPolicy,
        object: &ReceiveObject,
        source: WorkerError,
    ) -> Self {
        let ReceiveObject {
            oid,
            representative_path: path,
            remote,
            ..
        } = object;
        let remote_read = |kind, source: Box<dyn Error + Send + Sync>| {
            let (remote_name, route) = diagnostic_remote(catalog, policy, remote);
            Self::RemoteRead {
                kind,
                remote_name,
                route,
                path: path.clone(),
                source,
            }
        };
        match source {
            WorkerError::Cancelled => Self::Cancelled,
            WorkerError::Remote(source) => remote_read(source.class(), Box::new(source)),
            WorkerError::Cache(source) => {
                Self::cache(TransferCacheOperation::StoreDownload, path, source)
            }
            WorkerError::HashMismatch { actual } => Self::HashMismatch {
                path: path.clone(),
                expected: *oid,
                actual,
            },
            WorkerError::Task(source) => Self::TaskFailed {
                path: path.clone(),
                source,
            },
        }
    }
}
