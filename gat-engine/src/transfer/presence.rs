//! Remote-presence obligations, probe failures and physical probe batching.

use super::{RemoteCopy, diagnostic_remote, remote_io_class};
use crate::path_policy::EffectivePathPolicy;
use crate::remote_catalog::RemoteCatalog;
use crate::remote_session::{OpenError, RemoteSessionError};
use gat_core::lexical_path::GatPath;
use gat_io::RemoteErrorClass;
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
        kind: RemoteErrorClass,
        remote_name: Arc<str>,
        route: Option<super::TransferRoute>,
        path: GatPath,
        #[source]
        source: Box<dyn Error + Send + Sync>,
    },
}

impl RemotePresenceError {
    pub(crate) fn remote_open(
        catalog: &RemoteCatalog,
        policy: &EffectivePathPolicy,
        obligation: &RemoteCopy,
        error: OpenError,
    ) -> Self {
        let OpenError::Failed(source) = error else {
            return Self::Cancelled;
        };
        let (remote_name, route) = diagnostic_remote(catalog, policy, &obligation.remote);
        Self::RemoteOpen {
            remote_name,
            route,
            path: obligation.representative_path.clone(),
            source: Box::new(source),
        }
    }

    pub(crate) fn presence_check(
        catalog: &RemoteCatalog,
        policy: &EffectivePathPolicy,
        obligation: &RemoteCopy,
        source: PresenceProbeError,
    ) -> Self {
        if matches!(source, PresenceProbeError::Cancelled) {
            return Self::Cancelled;
        }
        let (remote_name, route) = diagnostic_remote(catalog, policy, &obligation.remote);
        Self::PresenceCheck {
            kind: match &source {
                PresenceProbeError::Remote(source) => source.class(),
                PresenceProbeError::File(source) => remote_io_class(source.kind()),
                PresenceProbeError::Cancelled
                | PresenceProbeError::Task(_)
                | PresenceProbeError::Incomplete => RemoteErrorClass::Failed,
            },
            remote_name,
            route,
            path: obligation.representative_path.clone(),
            source: Box::new(source),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_failed_check_keeps_the_class_of_its_cause() {
        let (_tmp, repo) = crate::transfer::fixtures::repository(&[(
            "origin",
            "s3://bucket?region=fixture".to_owned(),
        )]);
        let operation = crate::acquire_operation_without_desired_state(
            &repo,
            &gat_core::progress::NoopProgress,
        )
        .unwrap();
        let object = RemoteCopy::new(
            gat_core::oid::Oid::from_bytes([1; 32]),
            GatPath::parse_canonical("data").unwrap(),
            crate::transfer::fixtures::resolved(&operation, "origin"),
        );
        for (source, expected) in [
            (
                PresenceProbeError::File(std::io::ErrorKind::PermissionDenied.into()),
                RemoteErrorClass::PermissionDenied,
            ),
            (
                PresenceProbeError::Remote(gat_io::RemoteError::ReadinessTimedOut {
                    budget: std::time::Duration::ZERO,
                }),
                RemoteErrorClass::Unavailable,
            ),
            (PresenceProbeError::Incomplete, RemoteErrorClass::Failed),
        ] {
            let error = RemotePresenceError::presence_check(
                operation.remotes_catalog(),
                operation.policy(),
                &object,
                source,
            );
            assert!(
                matches!(&error, RemotePresenceError::PresenceCheck { kind, .. } if *kind == expected),
                "{error:?}"
            );
        }
    }
}
