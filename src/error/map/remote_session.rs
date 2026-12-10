//! `Failure` mapping for `gat_engine::RemoteSessionError`.

use crate::error::Failure;
use gat_engine::RemoteSessionError;

impl From<RemoteSessionError> for Failure {
    fn from(err: RemoteSessionError) -> Self {
        match &err {
            RemoteSessionError::Identity(source) => (*source).into(),
            RemoteSessionError::Open { source } => {
                super::remote::RemoteOpenDiagnostic::new(source.kind(), source.template())
                    .into_failure(err)
            }
        }
    }
}
