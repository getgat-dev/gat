//! Semantic remote-opening failures exposed above the I/O boundary.

/// User-actionable classification for a remote that could not be validated
/// or opened. Classification contains no resolved endpoint values.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RemoteOpenFailureKind {
    NonUnicodeVariable {
        name: crate::EnvironmentName,
    },
    InvalidInterpolation,
    MissingVariable {
        name: crate::EnvironmentName,
    },
    AmbiguousVariable {
        name: crate::EnvironmentName,
    },
    MalformedUrl,
    UnsupportedBackend,
    InvalidFileRemote {
        reason: gat_io::InvalidFileRemoteReason,
    },
    /// The directory of a file remote does not exist.
    MissingFileRoot,
    FileOnlyOption,
    /// The URL has a fragment, which no backend reads.
    UnexpectedFragment,
    DisallowedScheme,
    UnsupportedCapability,
    /// No usable credentials were found to sign requests (missing,
    /// malformed, or expired).
    CredentialsUnavailable,
    /// The remote or its credential provider refused access.
    PermissionDenied,
    NotFound,
    /// The remote or its credential provider is throttling requests.
    RateLimited,
    /// The remote could not be reached, timed out, or failed transiently.
    Unavailable,
    ReadinessTimedOut {
        budget: std::time::Duration,
    },
    OperationFailed,
}

/// An opaque remote-opening failure that preserves the complete physical
/// source while exposing semantic classification and original typed context.
///
/// Cloneable, since one failed open is reported for every object that needs
/// the remote.
#[derive(Clone, Debug)]
pub struct RemoteOpenError {
    kind: RemoteOpenFailureKind,
    template: gat_core::endpoint::RemoteUrlTemplate,
    source: std::sync::Arc<gat_io::OpenRemoteError>,
}

impl RemoteOpenError {
    pub(crate) fn from_io(
        template: &gat_core::endpoint::RemoteUrlTemplate,
        source: gat_io::OpenRemoteError,
    ) -> Self {
        use gat_io::{InterpolateError, OpenRemoteError, RemoteError};

        let kind = match &source {
            OpenRemoteError::Interpolate(InterpolateError::NonUnicodeVariable { name }) => {
                RemoteOpenFailureKind::NonUnicodeVariable { name: name.clone() }
            }
            OpenRemoteError::Interpolate(
                InterpolateError::UnterminatedReference { .. }
                | InterpolateError::InvalidVariableName { .. },
            ) => RemoteOpenFailureKind::InvalidInterpolation,
            OpenRemoteError::Interpolate(InterpolateError::MissingVariable { name }) => {
                RemoteOpenFailureKind::MissingVariable { name: name.clone() }
            }
            OpenRemoteError::Interpolate(InterpolateError::AmbiguousVariable { name }) => {
                RemoteOpenFailureKind::AmbiguousVariable { name: name.clone() }
            }
            OpenRemoteError::Remote(remote) => match remote {
                RemoteError::MalformedUrl { .. } => RemoteOpenFailureKind::MalformedUrl,
                RemoteError::UnsupportedScheme { .. } => RemoteOpenFailureKind::UnsupportedBackend,
                RemoteError::InvalidFileRemote { reason } => {
                    RemoteOpenFailureKind::InvalidFileRemote { reason: *reason }
                }
                RemoteError::MissingFileRoot => RemoteOpenFailureKind::MissingFileRoot,
                RemoteError::FileOnlyOption => RemoteOpenFailureKind::FileOnlyOption,
                RemoteError::UnexpectedFragment => RemoteOpenFailureKind::UnexpectedFragment,
                RemoteError::DisallowedScheme => RemoteOpenFailureKind::DisallowedScheme,
                RemoteError::UnsupportedCapability { .. } => {
                    RemoteOpenFailureKind::UnsupportedCapability
                }
                RemoteError::PermissionDenied { denial, .. } => match denial {
                    gat_io::RemoteAccessDenial::CredentialsUnavailable => {
                        RemoteOpenFailureKind::CredentialsUnavailable
                    }
                    gat_io::RemoteAccessDenial::Refused => RemoteOpenFailureKind::PermissionDenied,
                },
                RemoteError::NotFound { .. } => RemoteOpenFailureKind::NotFound,
                RemoteError::ReadinessTimedOut { budget } => {
                    RemoteOpenFailureKind::ReadinessTimedOut { budget: *budget }
                }
                RemoteError::Unavailable { reason, .. } => match reason {
                    gat_io::RemoteUnavailability::RateLimited => RemoteOpenFailureKind::RateLimited,
                    gat_io::RemoteUnavailability::Transient => RemoteOpenFailureKind::Unavailable,
                },
                RemoteError::OperationFailed { .. }
                | RemoteError::CleanupTimedOut
                | RemoteError::SourceSizeChanged
                | RemoteError::PayloadLimitExceeded { .. } => {
                    RemoteOpenFailureKind::OperationFailed
                }
            },
        };
        Self {
            kind,
            template: template.clone(),
            source: std::sync::Arc::new(source),
        }
    }

    /// Original configuration context; presentation must use template redaction.
    #[must_use]
    pub const fn template(&self) -> &gat_core::endpoint::RemoteUrlTemplate {
        &self.template
    }

    #[must_use]
    pub const fn kind(&self) -> &RemoteOpenFailureKind {
        &self.kind
    }
}

impl std::fmt::Display for RemoteOpenError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("could not validate or open the remote")
    }
}

impl std::error::Error for RemoteOpenError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(self.source.as_ref())
    }
}
