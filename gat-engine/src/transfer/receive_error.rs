//! The one failure type for receiving a route-resolved object into the cache,
//! shared by the fail-fast download and best-effort repair coordinators.

use super::receive::{ReceiveObject, WorkerError};
use super::{
    ReceiveCacheFailureKind, ReceiveRemoteFailureKind, TransferCacheSource, TransferRoute,
    diagnostic_remote,
};
use crate::path_policy::EffectivePathPolicy;
use crate::remote_catalog::RemoteCatalog;
use crate::remote_session::{OpenError, RemoteSessionError};
use gat_core::lexical_path::GatPath;
use gat_core::oid::Oid;
use gat_io::CacheError;
use std::error::Error;
use std::sync::Arc;

/// Everything receiving one route-resolved object can fail with.
#[derive(Debug)]
pub enum ReceiveError {
    Identity(crate::RemoteIdentityError),
    Cancelled,
    RemoteOpen {
        remote_name: Arc<str>,
        route: Option<TransferRoute>,
        path: GatPath,
        source: RemoteSessionError,
    },
    RemoteRead {
        kind: ReceiveRemoteFailureKind,
        remote_name: Arc<str>,
        route: Option<TransferRoute>,
        path: GatPath,
        source: Box<dyn Error + Send + Sync>,
    },
    Cache {
        kind: ReceiveCacheFailureKind,
        path: GatPath,
        source: TransferCacheSource,
    },
    HashMismatch {
        path: GatPath,
        expected: Oid,
        actual: Oid,
    },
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
            Self::Identity(_) | Self::Cancelled | Self::Cache { .. } | Self::TaskFailed { .. } => {
                false
            }
        }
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
            source,
        }
    }

    pub(super) fn cache(path: &GatPath, source: CacheError) -> Self {
        Self::Cache {
            kind: ReceiveCacheFailureKind::classify(&source),
            path: path.clone(),
            source: TransferCacheSource::new(source),
        }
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
            WorkerError::Remote(source) => remote_read(
                ReceiveRemoteFailureKind::from_remote(&source),
                Box::new(source),
            ),
            // Reading a file remote's source file is a remote read even though
            // the cache ingest performs it.
            WorkerError::Cache(CacheError::SourceUnreadable { source }) => remote_read(
                ReceiveRemoteFailureKind::from_io(source.kind()),
                Box::new(CacheError::SourceUnreadable { source }),
            ),
            WorkerError::Cache(source) => Self::cache(path, source),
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

impl std::fmt::Display for ReceiveError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Identity(source) => std::fmt::Display::fmt(source, f),
            Self::Cancelled => f.write_str("receive cancelled"),
            Self::RemoteOpen {
                remote_name,
                route,
                path,
                ..
            } => {
                f.write_str("could not resolve/open ")?;
                super::write_remote_context(f, remote_name, route.as_ref())?;
                write!(f, " for `{path}`")
            }
            Self::RemoteRead {
                remote_name,
                route,
                path,
                ..
            } => {
                f.write_str("could not read from ")?;
                super::write_remote_context(f, remote_name, route.as_ref())?;
                write!(f, " selected by `{path}`")
            }
            Self::Cache { path, .. } => {
                write!(f, "could not cache the received object for `{path}`")
            }
            Self::HashMismatch {
                path,
                expected,
                actual,
            } => write!(
                f,
                "received object hash mismatch for `{path}`: expected {expected}, got {actual}"
            ),
            Self::TaskFailed { path, .. } => {
                write!(f, "the receive task for `{path}` did not complete normally")
            }
        }
    }
}

impl Error for ReceiveError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Identity(source) => Some(source),
            Self::Cancelled | Self::HashMismatch { .. } => None,
            Self::RemoteOpen { source, .. } => Some(source),
            Self::RemoteRead { source, .. } => Some(source.as_ref()),
            Self::Cache { source, .. } => Some(source),
            Self::TaskFailed { source, .. } => Some(source),
        }
    }
}
