//! `Failure` mapping for typed transfer command and engine errors.

use super::super::super::{Diagnostic, ErrorCode, Failure};
use super::super::remote::remote_open_diagnostic;
use crate::presentation::UserLine;
use gat_core::lexical_path::GatPath;
use gat_engine::{RemoteSessionError, TransferRoute};

/// A transfer failure's presentation, built from the borrowed typed error
/// before the complete error moves into the [`Failure`] as its source.
enum Presentation {
    /// Fully described by the identity error's own mapping.
    Identity(gat_engine::RemoteIdentityError),
    Expected(Diagnostic),
    Infrastructure(Diagnostic),
    /// A classified remote-open failure, reframed around the transfer
    /// that selected the remote.
    RemoteOpen {
        open: Diagnostic,
        summary: UserLine,
    },
}

impl Presentation {
    /// The selected remote could not be opened, including its readiness
    /// check: the classified open failure becomes a detail of the
    /// transfer's own summary. The failure concerns the remote, not the
    /// object whose transfer happened to open it first, so no object path
    /// is attached.
    fn remote_open(
        remote_name: &str,
        route: Option<&TransferRoute>,
        source: &RemoteSessionError,
    ) -> Self {
        match source {
            RemoteSessionError::Identity(identity) => Self::Identity(*identity),
            RemoteSessionError::Open { source } => Self::RemoteOpen {
                open: remote_open_diagnostic(source.kind(), source.template()),
                summary: remote_action("Could not open ", remote_name, route),
            },
        }
    }

    fn into_failure(self, err: impl std::error::Error + Send + Sync + 'static) -> Failure {
        match self {
            Self::Identity(identity) => identity.into(),
            Self::Expected(diagnostic) => Failure::expected(diagnostic),
            Self::Infrastructure(diagnostic) => Failure::with_source(diagnostic, err),
            Self::RemoteOpen { open, summary } => {
                // The open failure's cause becomes the detail under the
                // transfer's summary; its subject (the redacted endpoint or
                // the offending variable) and hints stay.
                let (diagnostic, cause) = open.replace_summary(summary);
                let cause = UserLine::compose([cause, UserLine::authored(".")]);
                Failure::with_source(diagnostic.with_detail(cause), err)
            }
        }
    }
}

/// An infrastructure failure about the object that `path` selected.
fn object_failure(code: ErrorCode, summary: impl Into<UserLine>, path: &GatPath) -> Presentation {
    Presentation::Infrastructure(
        Diagnostic::new(code, summary).with_subject(UserLine::gat_path(path)),
    )
}

fn cancelled() -> Presentation {
    Presentation::Expected(super::super::cancelled("Transfer cancelled"))
}

/// ``{action}remote `name` via route `route` (`path`)``, naming the remote
/// (and route) that the failed transfer resolved.
fn remote_action(
    action: &'static str,
    remote_name: &str,
    route: Option<&TransferRoute>,
) -> UserLine {
    let mut parts = vec![
        UserLine::authored(action),
        UserLine::authored("remote "),
        UserLine::identifier(remote_name).inline(),
    ];
    if let Some(route) = route {
        parts.extend([
            UserLine::authored(" via route "),
            UserLine::identifier(route.name.as_str()).inline(),
            UserLine::authored(" ("),
            UserLine::gat_path(&route.path).inline(),
            UserLine::authored(")"),
        ]);
    }
    UserLine::compose(parts)
}

impl From<gat_command::PushError> for Failure {
    fn from(err: gat_command::PushError) -> Self {
        match err {
            gat_command::PushError::Repository(source) => (*source).into(),
            gat_command::PushError::Acquisition(source) => (*source).into(),
            gat_command::PushError::DesiredState(source) => source.into(),
            gat_command::PushError::History(source) => source.into(),
            gat_command::PushError::Lock(source) => source.into(),
            gat_command::PushError::RemoteCatalog(source) => source.into(),
            gat_command::PushError::RemoteSession(source) => source.into(),
            gat_command::PushError::UnknownOverride(source) => source.into(),
            gat_command::PushError::MissingRemoteConfig(source) => source.into(),
            gat_command::PushError::Presence(source) => source.into(),
            gat_command::PushError::Upload(source) => source.into(),
            gat_command::PushError::Recovery(source) => source.into(),
            gat_command::PushError::Partial { uploaded, source } => Self::from(*source)
                .map_diagnostic(|diagnostic| {
                    diagnostic.with_detail(UserLine::compose([
                        UserLine::authored("Uploaded "),
                        UserLine::counted(uploaded.get(), "object copy", "object copies"),
                        UserLine::authored(" before the operation stopped."),
                    ]))
                }),
        }
    }
}

impl From<gat_command::FetchError> for Failure {
    fn from(err: gat_command::FetchError) -> Self {
        match err {
            gat_command::FetchError::Repository(source) => (*source).into(),
            gat_command::FetchError::Acquisition(source) => (*source).into(),
            gat_command::FetchError::DesiredState(source) => source.into(),
            gat_command::FetchError::History(source) => source.into(),
            gat_command::FetchError::Lock(source) => source.into(),
            gat_command::FetchError::RemoteCatalog(source) => source.into(),
            gat_command::FetchError::RemoteSession(source) => source.into(),
            gat_command::FetchError::UnknownOverride(source) => source.into(),
            gat_command::FetchError::MissingRemoteConfig(source) => source.into(),
            gat_command::FetchError::Download(source) => source.into(),
            gat_command::FetchError::Partial { completed, source } => Self::from(*source)
                .map_diagnostic(|mut diagnostic| {
                    for (label, count, detail) in [
                        (
                            "Recovered ",
                            completed.recovered,
                            " locally before the operation stopped.",
                        ),
                        (
                            "Fetched ",
                            completed.downloaded,
                            " before the operation stopped.",
                        ),
                    ] {
                        if count > 0 {
                            diagnostic = diagnostic.with_detail(UserLine::compose([
                                UserLine::authored(label),
                                UserLine::counted(count, "object", "objects"),
                                UserLine::authored(detail),
                            ]));
                        }
                    }
                    diagnostic
                }),
        }
    }
}

impl From<gat_engine::ReceiveError> for Failure {
    fn from(err: gat_engine::ReceiveError) -> Self {
        receive_presentation(&err).into_failure(err)
    }
}

fn cache_presentation(error: &gat_engine::TransferCacheError) -> Presentation {
    use gat_engine::{FilesystemFailureKind, TransferCacheOperation};
    let code = match error.kind {
        FilesystemFailureKind::Unavailable => ErrorCode::CacheUnavailable,
        kind => super::super::filesystem_code(kind),
    };
    let (summary, hint) = match error.operation {
        TransferCacheOperation::Verify => (
            "Could not verify the cached object",
            UserLine::authored("Check the cache directory and read permissions before retrying."),
        ),
        TransferCacheOperation::Recover => (
            "Could not cache the object from a working file",
            super::super::problem::cache_write_hint(error.kind),
        ),
        TransferCacheOperation::StoreDownload => (
            "Could not store the downloaded object",
            super::super::problem::cache_write_hint(error.kind),
        ),
    };
    Presentation::Infrastructure(
        Diagnostic::new(code, summary)
            .with_subject(UserLine::gat_path(&error.path))
            .with_hint(hint),
    )
}

fn receive_presentation(err: &gat_engine::ReceiveError) -> Presentation {
    use gat_engine::{ReceiveError, ReceiveRemoteFailureKind};
    match err {
        ReceiveError::Identity(source) => Presentation::Identity(*source),
        ReceiveError::Cancelled => cancelled(),
        ReceiveError::RemoteOpen {
            remote_name,
            route,
            source,
            ..
        } => Presentation::remote_open(remote_name, route.as_ref(), source),
        ReceiveError::RemoteRead {
            kind,
            remote_name,
            route,
            path,
            ..
        } => {
            let (code, message) = match kind {
                ReceiveRemoteFailureKind::PermissionDenied => {
                    (ErrorCode::RemotePermissionDenied, "Read access denied by ")
                }
                ReceiveRemoteFailureKind::NotFound => {
                    (ErrorCode::ObjectMissing, "Object missing from ")
                }
                ReceiveRemoteFailureKind::Unavailable => {
                    (ErrorCode::RemoteUnavailable, "Could not reach ")
                }
                ReceiveRemoteFailureKind::OperationFailed => (
                    ErrorCode::RemoteOperationFailed,
                    "Could not read the object from ",
                ),
            };
            let summary = remote_action(message, remote_name, route.as_ref());
            object_failure(code, summary, path)
        }
        ReceiveError::Cache(error) => cache_presentation(error),
        ReceiveError::HashMismatch { path, .. } => Presentation::Expected(
            Diagnostic::new(
                ErrorCode::ObjectCorrupt,
                "The downloaded object's content did not match its expected hash",
            )
            .with_subject(UserLine::gat_path(path))
            .with_hint("Verify the source and retry with a remote that holds a clean copy."),
        ),
        ReceiveError::TaskFailed { path, .. } => object_failure(
            ErrorCode::Internal,
            "The download task for this object did not complete normally",
            path,
        ),
    }
}

impl From<gat_engine::UploadError> for Failure {
    fn from(err: gat_engine::UploadError) -> Self {
        upload_presentation(&err, false).into_failure(err)
    }
}

/// Presents the primary upload failure; `cleanup_failed` records that a
/// cleanup wrapper around it also failed.
fn upload_presentation(err: &gat_engine::UploadError, cleanup_failed: bool) -> Presentation {
    use gat_engine::{
        FileUploadFailure, UploadCacheFailureKind, UploadError, UploadRemoteFailureKind,
        UploadWriteFailureKind,
    };
    match err {
        UploadError::Cleanup { primary, .. } | UploadError::FileCleanup { primary, .. } => {
            upload_presentation(primary, true)
        }
        UploadError::Identity(source) => Presentation::Identity(*source),
        UploadError::Cancelled if cleanup_failed => Presentation::Infrastructure(Diagnostic::new(
            ErrorCode::RemoteOperationFailed,
            "Transfer cancelled, but upload cleanup failed",
        )),
        UploadError::Cancelled => cancelled(),
        UploadError::FileWrite {
            kind,
            state,
            remote_name,
            route,
            path,
            source,
        } => {
            let cleanly_cancelled = *state == FileUploadFailure::Cancelled
                && !cleanup_failed
                && source.cleanup.is_none();
            let code = if cleanly_cancelled {
                ErrorCode::Interrupted
            } else {
                match kind {
                    UploadWriteFailureKind::PermissionDenied => ErrorCode::RemotePermissionDenied,
                    UploadWriteFailureKind::OperationFailed => ErrorCode::RemoteOperationFailed,
                }
            };
            let action = match state {
                FileUploadFailure::Published => {
                    "The object is published, but upload cleanup or durability failed on "
                }
                FileUploadFailure::Cancelled => "File upload cancelled on ",
                FileUploadFailure::NotPublished => "Could not publish the file upload to ",
            };
            let diagnostic =
                Diagnostic::new(code, remote_action(action, remote_name, route.as_ref()))
                    .with_subject(UserLine::gat_path(path));
            Presentation::Infrastructure(if code == ErrorCode::RemotePermissionDenied {
                diagnostic
                    .with_detail("Permission denied.")
                    .with_hint(super::super::remote::FILE_REMOTE_PERMISSION_HINT)
            } else {
                diagnostic
            })
        }
        UploadError::Cache(error) => cache_presentation(error),
        UploadError::CacheOpen { kind, path, .. } | UploadError::CacheRead { kind, path, .. } => {
            let code = match kind {
                UploadCacheFailureKind::PermissionDenied => ErrorCode::PermissionDenied,
                UploadCacheFailureKind::Missing => ErrorCode::ObjectMissing,
                UploadCacheFailureKind::Unavailable => ErrorCode::CacheUnavailable,
            };
            object_failure(code, "Could not read the cached object", path)
        }
        UploadError::WriterOpen {
            kind,
            remote_name,
            route,
            path,
            ..
        } => {
            let code = match kind {
                UploadRemoteFailureKind::PermissionDenied => ErrorCode::RemotePermissionDenied,
                UploadRemoteFailureKind::Unavailable => ErrorCode::RemoteUnavailable,
                UploadRemoteFailureKind::OperationFailed => ErrorCode::RemoteOperationFailed,
            };
            let summary =
                remote_action("Could not open an upload to ", remote_name, route.as_ref());
            object_failure(code, summary, path)
        }
        UploadError::WriterWrite {
            kind,
            remote_name,
            route,
            path,
            ..
        } => {
            let code = match kind {
                UploadWriteFailureKind::PermissionDenied => ErrorCode::RemotePermissionDenied,
                UploadWriteFailureKind::OperationFailed => ErrorCode::RemoteOperationFailed,
            };
            let summary = remote_action(
                "Could not write the object to ",
                remote_name,
                route.as_ref(),
            );
            object_failure(code, summary, path)
        }
        UploadError::WriterFinalize {
            remote_name,
            route,
            path,
            ..
        } => {
            let summary = remote_action(
                "Could not finalize the upload to ",
                remote_name,
                route.as_ref(),
            );
            object_failure(ErrorCode::RemoteOperationFailed, summary, path)
        }
        UploadError::TaskFailed { path, .. } => object_failure(
            ErrorCode::Internal,
            "The upload task for this object did not complete normally",
            path,
        ),
    }
}

impl From<gat_engine::RemotePresenceError> for Failure {
    fn from(err: gat_engine::RemotePresenceError) -> Self {
        use gat_engine::RemotePresenceError;
        let presentation = match &err {
            RemotePresenceError::Identity(source) => Presentation::Identity(*source),
            RemotePresenceError::Cancelled => cancelled(),
            RemotePresenceError::RemoteOpen {
                remote_name,
                route,
                source,
                ..
            } => Presentation::remote_open(remote_name, route.as_ref(), source),
            RemotePresenceError::PresenceCheck {
                remote_name,
                route,
                path,
                ..
            } => {
                let summary = UserLine::compose([
                    remote_action("Could not check ", remote_name, route.as_ref()),
                    UserLine::authored(" for this object"),
                ]);
                object_failure(ErrorCode::RemoteOperationFailed, summary, path)
            }
        };
        presentation.into_failure(err)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::map::assert_sentinel_hidden_but_retained;

    fn object_path() -> GatPath {
        GatPath::parse_canonical("assets/a.bin").unwrap()
    }

    /// Object-level transfer failures keep their classification and name the
    /// object, while the I/O text behind them stays technical.
    #[test]
    fn object_failures_classify_and_hide_their_source_text() {
        const SENTINEL: &str = "SENTINEL-transfer-io";
        let cases: Vec<(Failure, ErrorCode)> = vec![
            (
                gat_engine::UploadError::CacheRead {
                    kind: gat_engine::UploadCacheFailureKind::Missing,
                    path: object_path(),
                    source: std::io::Error::other(SENTINEL),
                }
                .into(),
                ErrorCode::ObjectMissing,
            ),
            (
                gat_engine::UploadError::WriterFinalize {
                    remote_name: "origin".into(),
                    route: None,
                    path: object_path(),
                    source: std::io::Error::other(SENTINEL),
                }
                .into(),
                ErrorCode::RemoteOperationFailed,
            ),
        ];
        for (failure, expected) in cases {
            assert_eq!(failure.diagnostic().code(), expected);
            assert_eq!(failure.diagnostic().subject(), Some("assets/a.bin"));
            assert_sentinel_hidden_but_retained(&failure, SENTINEL);
        }

        let mismatch: Failure = gat_engine::ReceiveError::HashMismatch {
            path: object_path(),
            expected: gat_core::oid::Oid::from_bytes([1; 32]),
            actual: gat_core::oid::Oid::from_bytes([2; 32]),
        }
        .into();
        assert_eq!(mismatch.diagnostic().code(), ErrorCode::ObjectCorrupt);
        assert_eq!(mismatch.diagnostic().subject(), Some("assets/a.bin"));
        assert!(!mismatch.diagnostic().hints().is_empty());
    }

    #[test]
    fn file_receive_source_failure_keeps_context_without_rendering_physical_paths() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        gat_io::initialize_backends();
        let remote = tempfile::tempdir().unwrap();
        let local = tempfile::tempdir().unwrap();
        let secret_path = remote.path().join("FILE-READ-SECRET");
        std::fs::create_dir(&secret_path).unwrap();
        let client = gat_io::RemoteClient::open(
            &gat_io::remote_file_url_for_test(&secret_path),
            &gat_io::InvocationInputs::from_pairs([] as [(&str, &str); 0])
                .unwrap()
                .templates(),
            gat_core::settings::NetworkOptions::default(),
        )
        .unwrap();
        let cache = gat_io::RepositoryLayout::at(local.path().to_owned()).resolve_cache_root(None);
        let gat_io::PreparedObjectRead::File(read) =
            client.prepare_read(gat_core::oid::Oid::from_bytes([0; 32]))
        else {
            panic!("file remotes read through admitted file transfers")
        };
        let error = read.receive(cache.writer(), || false).unwrap_err();
        let gat_io::FileReceiveError::Remote(source) = error else {
            panic!("expected remote source failure")
        };
        let failure: Failure = gat_engine::ReceiveError::RemoteRead {
            kind: gat_engine::ReceiveRemoteFailureKind::NotFound,
            remote_name: "origin".into(),
            route: Some(gat_engine::TransferRoute {
                name: gat_core::name::RouteName::from_string("assets".into()),
                path: gat_core::lexical_path::GatPath::parse_canonical("data files").unwrap(),
            }),
            path: gat_core::lexical_path::GatPath::parse_canonical("file.bin").unwrap(),
            source: Box::new(source),
        }
        .into();
        assert_eq!(failure.diagnostic().code(), ErrorCode::ObjectMissing);
        assert_eq!(
            failure.diagnostic().summary(),
            "Object missing from remote `origin` via route `assets` (`data files`)"
        );
        assert_eq!(failure.diagnostic().subject(), Some("file.bin"));
        crate::error::map::assert_sentinel_hidden(&failure, "FILE-READ-SECRET");
        assert!(
            failure
                .technical_source()
                .unwrap()
                .downcast_ref::<gat_engine::ReceiveError>()
                .is_some()
        );
    }

    #[test]
    fn push_lock_failure_retains_the_core_error_without_io_rewrapping() {
        let source = gat_core::lock::LockError::from(
            gat_core::lexical_path::GatPath::normalize("../escape").unwrap_err(),
        );
        let failure: Failure = gat_command::PushError::Lock(source).into();

        assert_eq!(
            failure.diagnostic().code(),
            ErrorCode::PathOutsideRepository
        );
        assert!(
            failure
                .technical_source()
                .is_some_and(|source| source.downcast_ref::<gat_core::lock::LockError>().is_some())
        );
    }

    #[test]
    fn remote_presence_diagnostic_keeps_semantic_context_and_redacts_source() {
        const SENTINEL: &str = "SECRET-BACKEND-SENTINEL";
        let err = gat_engine::RemotePresenceError::PresenceCheck {
            remote_name: "origin".into(),
            route: Some(gat_engine::TransferRoute {
                name: gat_core::name::RouteName::from_string("assets".to_string()),
                path: gat_core::lexical_path::GatPath::parse_canonical("vendor/assets").unwrap(),
            }),
            path: gat_core::lexical_path::GatPath::parse_canonical("vendor/assets/a.bin").unwrap(),
            source: Box::new(std::io::Error::other(SENTINEL)),
        };

        let failure: Failure = err.into();
        let diagnostic = failure.diagnostic();
        assert!(diagnostic.summary().contains("origin"));
        assert!(diagnostic.summary().contains("assets"));
        assert!(diagnostic.summary().contains("vendor/assets"));
        assert_eq!(diagnostic.subject(), Some("vendor/assets/a.bin"));
        assert!(!diagnostic.summary().contains(SENTINEL));
        assert!(!diagnostic.subject().unwrap().contains(SENTINEL));
    }

    #[test]
    fn remote_open_uses_the_engine_classification_and_retains_transfer_context() {
        let source = gat_engine::test_support::remote_session_error_for_test(
            "unsupported://host/path?token=SYNTHETIC-SECRET",
        );
        let err = gat_engine::ReceiveError::RemoteOpen {
            remote_name: "origin".into(),
            route: None,
            path: gat_core::lexical_path::GatPath::parse_canonical("assets/a.bin").unwrap(),
            source,
        };

        let failure: Failure = err.into();
        let diagnostic = failure.diagnostic();
        assert_eq!(diagnostic.code(), ErrorCode::RemoteInvalid);
        assert!(
            diagnostic
                .summary()
                .starts_with("Could not open remote `origin`")
        );
        // The failure concerns the remote, so the object that happened to
        // open it is not the subject; the redacted endpoint is.
        assert_eq!(
            diagnostic.subject(),
            Some("unsupported://host/path?token=REDACTED")
        );
        // The classified open failure survives as a detail, with its hints.
        let detail = diagnostic.detail().unwrap();
        assert_eq!(detail, "Unsupported remote scheme.");
        assert!(!diagnostic.hints().is_empty());
        for text in [diagnostic.summary(), &detail, &diagnostic.hints().join(" ")] {
            assert!(!text.contains("SYNTHETIC-SECRET"), "{text}");
        }
        assert!(
            failure.technical_source().is_some_and(|source| {
                source.downcast_ref::<gat_engine::ReceiveError>().is_some()
            })
        );
    }

    #[test]
    fn remote_open_identity_failure_uses_the_identity_mapping() {
        let identity = gat_engine::RemoteIdentityError::ForeignOwner;
        let failure: Failure = gat_engine::RemotePresenceError::RemoteOpen {
            remote_name: "origin".into(),
            route: None,
            path: gat_core::lexical_path::GatPath::parse_canonical("assets/a.bin").unwrap(),
            source: Box::new(gat_engine::RemoteSessionError::Identity(identity)),
        }
        .into();
        assert_eq!(
            failure.diagnostic().summary(),
            Failure::from(identity).diagnostic().summary()
        );
    }

    #[test]
    fn download_diagnostic_keeps_semantic_context_and_redacts_source() {
        const SENTINEL: &str = "SECRET-DOWNLOAD-SENTINEL";
        for (kind, code, wording) in [
            (
                gat_engine::ReceiveRemoteFailureKind::NotFound,
                ErrorCode::ObjectMissing,
                "Object missing from",
            ),
            (
                gat_engine::ReceiveRemoteFailureKind::Unavailable,
                ErrorCode::RemoteUnavailable,
                "Could not reach",
            ),
            (
                gat_engine::ReceiveRemoteFailureKind::OperationFailed,
                ErrorCode::RemoteOperationFailed,
                "Could not read the object from",
            ),
            (
                gat_engine::ReceiveRemoteFailureKind::PermissionDenied,
                ErrorCode::RemotePermissionDenied,
                "Read access denied by",
            ),
        ] {
            let err = gat_engine::ReceiveError::RemoteRead {
                kind,
                remote_name: "origin".into(),
                route: Some(gat_engine::TransferRoute {
                    name: gat_core::name::RouteName::from_string("assets".to_string()),
                    path: gat_core::lexical_path::GatPath::parse_canonical("vendor/assets")
                        .unwrap(),
                }),
                path: gat_core::lexical_path::GatPath::parse_canonical("vendor/assets/a.bin")
                    .unwrap(),
                source: Box::new(std::io::Error::other(SENTINEL)),
            };

            let failure: Failure = err.into();
            let diagnostic = failure.diagnostic();
            assert!(diagnostic.summary().starts_with(wording));
            assert_eq!(diagnostic.code(), code);
            assert!(diagnostic.summary().contains("origin"));
            assert!(diagnostic.summary().contains("assets"));
            assert!(diagnostic.summary().contains("vendor/assets"));
            assert_eq!(diagnostic.subject(), Some("vendor/assets/a.bin"));
            assert!(!diagnostic.summary().contains(SENTINEL));
            assert!(!diagnostic.subject().unwrap().contains(SENTINEL));
        }
    }

    #[test]
    fn upload_writer_diagnostic_keeps_semantic_context_and_redacts_source() {
        const SENTINEL: &str = "SECRET-UPLOAD-SENTINEL";
        for (kind, code) in [
            (
                gat_engine::UploadWriteFailureKind::OperationFailed,
                ErrorCode::RemoteOperationFailed,
            ),
            (
                gat_engine::UploadWriteFailureKind::PermissionDenied,
                ErrorCode::RemotePermissionDenied,
            ),
        ] {
            let err = gat_engine::UploadError::WriterWrite {
                kind,
                remote_name: "origin".into(),
                route: Some(gat_engine::TransferRoute {
                    name: gat_core::name::RouteName::from_string("assets".to_string()),
                    path: gat_core::lexical_path::GatPath::parse_canonical("vendor/assets")
                        .unwrap(),
                }),
                path: gat_core::lexical_path::GatPath::parse_canonical("vendor/assets/a.bin")
                    .unwrap(),
                source: std::io::Error::other(SENTINEL),
            };
            let failure: Failure = err.into();
            let diagnostic = failure.diagnostic();
            assert_eq!(diagnostic.code(), code);
            assert!(diagnostic.summary().contains("origin"));
            assert!(diagnostic.summary().contains("assets"));
            assert!(diagnostic.summary().contains("vendor/assets"));
            assert_eq!(diagnostic.subject(), Some("vendor/assets/a.bin"));
            assert!(!diagnostic.summary().contains(SENTINEL));
            let source = failure
                .technical_source()
                .expect("with_source() must retain a technical source");
            assert!(source.downcast_ref::<gat_engine::UploadError>().is_some());
        }
    }

    #[test]
    fn cancellation_does_not_hide_a_failed_cleanup() {
        let cancelled = Failure::from(gat_engine::UploadError::Cancelled);
        assert_eq!(cancelled.diagnostic().code(), ErrorCode::Interrupted);
        let failure = Failure::from(gat_engine::UploadError::FileCleanup {
            primary: Box::new(gat_engine::UploadError::Cancelled),
            cleanup: Box::new(gat_io::FileWriteError {
                phase: gat_io::FileWritePhase::Cleanup,
                source: std::io::Error::other("CLEANUP-SECRET"),
                cleanup: None,
            }),
        });
        assert_eq!(
            failure.diagnostic().code(),
            ErrorCode::RemoteOperationFailed
        );
        assert!(failure.diagnostic().summary().contains("cleanup failed"));
        assert!(!failure.diagnostic().summary().contains("CLEANUP-SECRET"));
    }

    #[test]
    fn file_cancellation_without_cleanup_failure_remains_interrupted() {
        let failure = Failure::from(gat_engine::UploadError::FileWrite {
            kind: gat_engine::UploadWriteFailureKind::OperationFailed,
            state: gat_engine::FileUploadFailure::Cancelled,
            remote_name: "origin".into(),
            route: None,
            path: gat_core::lexical_path::GatPath::parse_canonical("file.bin").unwrap(),
            source: Box::new(gat_io::FileWriteError {
                phase: gat_io::FileWritePhase::Cancelled,
                source: std::io::Error::other("CANCELLATION-SECRET"),
                cleanup: None,
            }),
        });
        assert_eq!(failure.diagnostic().code(), ErrorCode::Interrupted);
        assert!(!failure.diagnostic().summary().contains("SECRET"));
    }

    #[test]
    fn file_publication_diagnostic_is_honest_and_redacts_both_sources() {
        for (state, phase) in [
            (
                gat_engine::FileUploadFailure::NotPublished,
                gat_io::FileWritePhase::Copy,
            ),
            (
                gat_engine::FileUploadFailure::Published,
                gat_io::FileWritePhase::DirectorySync,
            ),
            (
                gat_engine::FileUploadFailure::Cancelled,
                gat_io::FileWritePhase::Cancelled,
            ),
        ] {
            let published = state == gat_engine::FileUploadFailure::Published;
            let cancelled = state == gat_engine::FileUploadFailure::Cancelled;
            let failure: Failure = gat_engine::UploadError::FileWrite {
                kind: gat_engine::UploadWriteFailureKind::OperationFailed,
                state,
                remote_name: "origin".into(),
                route: None,
                path: gat_core::lexical_path::GatPath::parse_canonical("file.bin").unwrap(),
                source: Box::new(gat_io::FileWriteError {
                    phase,
                    source: std::io::Error::other("PRIMARY-SECRET"),
                    cleanup: (!published).then(|| std::io::Error::other("CLEANUP-SECRET")),
                }),
            }
            .into();
            let diagnostic = failure.diagnostic();
            assert!(!diagnostic.summary().contains("SECRET"));
            assert_eq!(diagnostic.subject(), Some("file.bin"));
            assert_eq!(diagnostic.summary().contains("is published"), published);
            assert_eq!(diagnostic.summary().contains("cancelled"), cancelled);
            let retained = failure
                .technical_source()
                .unwrap()
                .downcast_ref::<gat_engine::UploadError>()
                .unwrap();
            assert!(matches!(
                retained,
                gat_engine::UploadError::FileWrite { source, .. }
                    if source.cleanup.is_some() != published
            ));
        }
    }

    #[test]
    fn upload_payload_limit_retains_counts_without_rendering_low_level_context() {
        let failure: Failure = gat_engine::UploadError::WriterOpen {
            kind: gat_engine::UploadRemoteFailureKind::OperationFailed,
            remote_name: "origin".into(),
            route: None,
            path: gat_core::lexical_path::GatPath::parse_canonical("file.bin").unwrap(),
            source: Box::new(gat_io::RemoteError::PayloadLimitExceeded {
                required_bytes: 1024,
                limit_bytes: 512,
            }),
        }
        .into();
        assert!(failure.diagnostic().summary().contains("origin"));
        assert_eq!(failure.diagnostic().subject(), Some("file.bin"));
        let source = failure
            .technical_source()
            .unwrap()
            .downcast_ref::<gat_engine::UploadError>()
            .unwrap();
        assert!(
            matches!(source, gat_engine::UploadError::WriterOpen { source, .. }
            if matches!(source.as_ref(), gat_io::RemoteError::PayloadLimitExceeded {
                required_bytes: 1024, limit_bytes: 512, ..
            }))
        );
    }

    #[test]
    fn upload_cleanup_failure_retains_both_errors_without_rendering_sources() {
        let primary = gat_engine::UploadError::CacheRead {
            kind: gat_engine::UploadCacheFailureKind::Unavailable,
            path: gat_core::lexical_path::GatPath::parse_canonical("file.bin").unwrap(),
            source: std::io::Error::other("PRIMARY-SECRET"),
        };
        let cleanup = gat_io::RemoteError::CleanupTimedOut;
        let failure: Failure = gat_engine::UploadError::Cleanup {
            primary: Box::new(primary),
            cleanup: Box::new(cleanup),
        }
        .into();
        assert_eq!(failure.diagnostic().subject(), Some("file.bin"));
        assert!(!failure.diagnostic().summary().contains("SECRET"));
        let source = failure
            .technical_source()
            .unwrap()
            .downcast_ref::<gat_engine::UploadError>()
            .unwrap();
        assert!(matches!(source, gat_engine::UploadError::Cleanup { .. }));
    }

    /// A repository tracking `data.bin` through the remote `origin` at
    /// `remote_url`, with its object cache at `cache` and the object not
    /// cached, so a fetch must verify the cache and then open the remote.
    /// Whether the fetch fixture pushes its object before evicting it from
    /// the cache.
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Remote {
        Seeded,
        Empty,
    }

    fn uncached_fetch_fixture(
        remote_url: String,
        remote: Remote,
        cache: &std::path::Path,
    ) -> (
        ::test_support::TestRepo,
        gat_engine::Repository,
        gat_core::oid::Oid,
    ) {
        let tmp = ::test_support::git_repo_with_initial_commit();
        let repo = ::test_support::repository(tmp.path());
        let mut config = repo.load_config().unwrap();
        config.cache.location = Some(
            gat_core::cache_location::CacheLocation::try_from_path(cache.to_path_buf()).unwrap(),
        );
        repo.write_config_fixture(&config).unwrap();
        ::test_support::remote_add_with_default(&repo, "origin", remote_url).unwrap();
        tmp.write("data.bin", b"payload");
        ::test_support::add(
            &repo,
            &[std::path::PathBuf::from("data.bin")],
            &gat_core::progress::NoopProgress,
        )
        .unwrap();
        if remote == Remote::Seeded {
            gat_command::push(
                &repo,
                gat_command::TransferRequest::default(),
                &gat_core::progress::NoopProgress,
            )
            .unwrap();
        }
        let oid = gat_core::oid::Oid::from_bytes(*blake3::hash(b"payload").as_bytes());
        let cache_root = gat_engine::test_support::cache_root(&repo);
        cache_root.make_object_writable_for_test(&oid).unwrap();
        std::fs::remove_file(cache_root.object_path_for_test(&oid)).unwrap();
        (tmp, repo, oid)
    }

    fn fetch_error(repo: &gat_engine::Repository) -> gat_command::FetchError {
        gat_command::fetch(
            repo,
            gat_command::TransferRequest::default(),
            &gat_core::progress::NoopProgress,
        )
        .unwrap_err()
    }

    /// A cache that cannot hold the object a fetch needs (its cache shard is
    /// a regular file) fails as the transfer's own cache failure, naming the
    /// object while the cache's physical path stays technical. The remote
    /// holds the object: Windows reports the shard lookup as not found, so
    /// the failure surfaces when the downloaded object is stored.
    #[test]
    fn fetch_cache_failure_names_the_object_and_hides_the_cache_path() {
        const SENTINEL: &str = "SENTINEL-receive-cache-root";
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        gat_engine::initialize_backends();
        let remote = tempfile::tempdir().unwrap();
        let cache_parent = tempfile::tempdir().unwrap();
        let cache = cache_parent.path().join(SENTINEL);
        let (_tmp, repo, oid) = uncached_fetch_fixture(
            gat_io::remote_file_url_for_test(remote.path()),
            Remote::Seeded,
            &cache,
        );
        let shard = gat_engine::test_support::cache_root(&repo)
            .object_path_for_test(&oid)
            .parent()
            .unwrap()
            .to_owned();
        std::fs::remove_dir_all(&shard).unwrap();
        std::fs::write(&shard, b"not a shard directory").unwrap();

        let error = fetch_error(&repo);
        let gat_command::FetchError::Download(gat_engine::ReceiveError::Cache(cache)) = &error
        else {
            panic!("expected a local cache error, got {error:?}");
        };
        use gat_engine::TransferCacheOperation;
        let (summary, hint) = match cache.operation {
            TransferCacheOperation::Verify => {
                ("Could not verify the cached object", "read permissions")
            }
            TransferCacheOperation::StoreDownload => {
                ("Could not store the downloaded object", "free space")
            }
            TransferCacheOperation::Recover => panic!("fetch must not read the worktree"),
        };
        let failure = Failure::from(error);
        assert_eq!(failure.diagnostic().code(), ErrorCode::CacheUnavailable);
        assert_eq!(failure.diagnostic().summary(), summary);
        assert!(failure.diagnostic().hints()[0].contains(hint));
        assert_eq!(failure.diagnostic().subject(), Some("data.bin"));
        assert_sentinel_hidden_but_retained(&failure, SENTINEL);
    }

    #[test]
    fn push_and_pull_identify_local_recovery_writes_and_hide_the_cache_path() {
        const SENTINEL: &str = "SENTINEL-local-recovery-root";
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        gat_engine::initialize_backends();
        for pulling in [true, false] {
            let remote = tempfile::tempdir().unwrap();
            let cache_parent = tempfile::tempdir().unwrap();
            let (tmp, repo, oid) = uncached_fetch_fixture(
                gat_io::remote_file_url_for_test(remote.path()),
                Remote::Empty,
                &cache_parent.path().join(SENTINEL),
            );
            let object = gat_engine::test_support::cache_root(&repo).object_path_for_test(&oid);
            // Obstruct publication only after a genuine cache miss. This
            // distinguishes a recovery write from a verification failure.
            let _guard =
                gat_io::cache_race_test_hooks::install(tmp.path().join("data.bin"), move |_| {
                    let shard = object.parent().unwrap();
                    std::fs::remove_dir(shard).unwrap();
                    std::fs::write(shard, b"obstruction").unwrap();
                });
            let request = gat_command::TransferRequest::default();
            let progress = &gat_core::progress::NoopProgress;
            let failure = if pulling {
                Failure::from(gat_command::pull(&repo, request, progress).unwrap_err())
            } else {
                Failure::from(gat_command::push(&repo, request, progress).unwrap_err())
            };
            assert_eq!(failure.diagnostic().code(), ErrorCode::CacheUnavailable);
            assert_eq!(
                failure.diagnostic().summary(),
                "Could not cache the object from a working file"
            );
            assert!(failure.diagnostic().hints()[0].contains("free space"));
            assert_eq!(failure.diagnostic().subject(), Some("data.bin"));
            assert_sentinel_hidden_but_retained(&failure, SENTINEL);
        }
    }

    /// A loopback S3 endpoint that refuses every request with `403
    /// Forbidden`, quoting `message` in its error body.
    struct ForbiddingEndpoint {
        address: std::net::SocketAddr,
        stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
        worker: Option<std::thread::JoinHandle<()>>,
    }

    impl ForbiddingEndpoint {
        fn new(message: &'static str) -> Self {
            use std::io::{Read, Write};
            let listener = std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).unwrap();
            let address = listener.local_addr().unwrap();
            let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            let stopped = std::sync::Arc::clone(&stop);
            let worker = std::thread::spawn(move || {
                let body = format!(
                    "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
                     <Error><Code>AccessDenied</Code><Message>{message}</Message></Error>"
                );
                while let Ok((mut stream, _)) = listener.accept() {
                    if stopped.load(std::sync::atomic::Ordering::Acquire) {
                        break;
                    }
                    let mut request = Vec::new();
                    while !request.ends_with(b"\r\n\r\n") {
                        let mut byte = [0];
                        if stream.read(&mut byte).unwrap_or(0) == 0 {
                            break;
                        }
                        request.push(byte[0]);
                    }
                    let _ = write!(
                        stream,
                        "HTTP/1.1 403 Forbidden\r\nContent-Type: application/xml\r\n\
                         Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                }
            });
            Self {
                address,
                stop,
                worker: Some(worker),
            }
        }

        fn url(&self) -> String {
            // hygiene-ok: endpoint belongs to this fixture's ephemeral loopback listener.
            format!(
                "s3://fixture?endpoint=http://{}&region=fixture&skip_signature=true",
                self.address
            )
        }
    }

    impl Drop for ForbiddingEndpoint {
        fn drop(&mut self) {
            self.stop.store(true, std::sync::atomic::Ordering::Release);
            let _ = std::net::TcpStream::connect(self.address);
            if let Some(worker) = self.worker.take() {
                worker.join().unwrap();
            }
        }
    }

    /// A remote whose readiness check is refused is reported like any other
    /// open failure of the named remote, with the endpoint as the subject,
    /// while the backend's own refusal text stays technical.
    #[test]
    fn fetch_readiness_denial_is_reported_as_an_open_failure_of_the_remote() {
        const SENTINEL: &str = "SENTINEL-receive-readiness-refusal";
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        gat_engine::initialize_backends();
        let endpoint = ForbiddingEndpoint::new(SENTINEL);
        let cache = tempfile::tempdir().unwrap();
        let (_tmp, repo, _) = uncached_fetch_fixture(endpoint.url(), Remote::Empty, cache.path());

        let error = fetch_error(&repo);
        assert!(
            matches!(
                &error,
                gat_command::FetchError::Download(gat_engine::ReceiveError::RemoteOpen { .. })
            ),
            "{error:?}"
        );
        let failure = Failure::from(error);
        assert_eq!(
            failure.diagnostic().code(),
            ErrorCode::RemotePermissionDenied
        );
        assert_eq!(
            failure.diagnostic().summary(),
            "Could not open remote `origin`"
        );
        assert_eq!(
            failure.diagnostic().detail().as_deref(),
            Some("The remote denied access with the resolved credentials.")
        );
        assert!(
            failure
                .diagnostic()
                .subject()
                .is_some_and(|subject| subject.starts_with("s3://fixture?endpoint="))
        );
        assert_sentinel_hidden_but_retained(&failure, SENTINEL);
    }

    /// A cancelled (never-panicked) `JoinError` is the easiest one to
    /// construct synchronously in a unit test; used below to exercise
    /// both task-failure mappers without spinning up a runtime.
    fn cancelled_join_error() -> tokio::task::JoinError {
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("current-thread runtime");
        rt.block_on(async {
            let handle = tokio::spawn(std::future::pending::<()>());
            handle.abort();
            handle.await.expect_err("aborted task yields a JoinError")
        })
    }

    #[test]
    fn upload_task_failed_retains_the_whole_typed_error_as_the_technical_source() {
        let err = gat_engine::UploadError::TaskFailed {
            path: gat_core::lexical_path::GatPath::parse_canonical("objects/up/loaded").unwrap(),
            source: cancelled_join_error(),
        };
        let failure: Failure = err.into();
        let diagnostic = failure.diagnostic();
        assert!(!diagnostic.summary().contains("JoinError"));
        assert!(!diagnostic.summary().contains("cancelled"));
        let source = failure
            .technical_source()
            .expect("with_source() must retain a technical source");
        let typed = source
            .downcast_ref::<gat_engine::UploadError>()
            .expect("the whole UploadError must be retained, not just its JoinError");
        assert!(matches!(
            typed,
            gat_engine::UploadError::TaskFailed { path, .. }
                if path.as_str() == "objects/up/loaded"
        ));
    }

    /// Download task-failure retention mirrors the upload-side test above.
    #[test]
    fn download_task_failed_retains_the_whole_typed_error_as_the_technical_source() {
        let err = gat_engine::ReceiveError::TaskFailed {
            path: gat_core::lexical_path::GatPath::parse_canonical("objects/down/loaded").unwrap(),
            source: cancelled_join_error(),
        };
        let failure: Failure = err.into();
        let diagnostic = failure.diagnostic();
        assert!(!diagnostic.summary().contains("JoinError"));
        assert!(!diagnostic.summary().contains("cancelled"));
        let source = failure
            .technical_source()
            .expect("with_source() must retain a technical source");
        let typed = source
            .downcast_ref::<gat_engine::ReceiveError>()
            .expect("the whole ReceiveError must be retained, not just its JoinError");
        assert!(matches!(
            typed,
            gat_engine::ReceiveError::TaskFailed { path, .. }
                if path.as_str() == "objects/down/loaded"
        ));
    }
}
