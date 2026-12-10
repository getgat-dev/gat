//! `Failure` mapping helpers for engine-owned remote-open errors.

use super::super::{Diagnostic, ErrorCode, Failure};
use crate::presentation::UserLine;
use gat_engine::{InvalidFileRemoteReason, RemoteOpenFailureKind};

const READINESS_TIMEOUT_HINT: &str = "Credential discovery or the remote endpoint may be \
     unreachable. Check the configured credential provider and network access.";
const LISTING_PERMISSION_HINT: &str = "Check the credentials resolved by this backend and \
     ensure they permit listing the configured remote root.";

pub(super) const fn remote_open_code(kind: &RemoteOpenFailureKind) -> ErrorCode {
    match kind {
        RemoteOpenFailureKind::NonUnicodeVariable { .. }
        | RemoteOpenFailureKind::InvalidInterpolation
        | RemoteOpenFailureKind::MissingVariable { .. } => ErrorCode::InvalidArgumentValue,
        RemoteOpenFailureKind::MalformedUrl
        | RemoteOpenFailureKind::UnsupportedBackend
        | RemoteOpenFailureKind::InvalidFileRemote { .. }
        | RemoteOpenFailureKind::FileOnlyOption
        | RemoteOpenFailureKind::DisallowedScheme
        | RemoteOpenFailureKind::UnsupportedCapability => ErrorCode::RemoteInvalid,
        RemoteOpenFailureKind::OperationFailed => ErrorCode::RemoteOperationFailed,
        RemoteOpenFailureKind::PermissionDenied => ErrorCode::RemotePermissionDenied,
        RemoteOpenFailureKind::NotFound => ErrorCode::ObjectMissing,
        RemoteOpenFailureKind::Unavailable | RemoteOpenFailureKind::ReadinessTimedOut { .. } => {
            ErrorCode::RemoteUnavailable
        }
    }
}

/// The classified presentation of a remote-open failure, built from the
/// failure's kind and endpoint template before the complete error that
/// carries them is moved into the [`Failure`]:
/// `RemoteOpenDiagnostic::new(kind, template).into_failure(outer_error)`.
pub(super) struct RemoteOpenDiagnostic {
    diagnostic: Diagnostic,
}

impl RemoteOpenDiagnostic {
    pub(super) fn new(
        kind: &RemoteOpenFailureKind,
        template: &gat_core::endpoint::RemoteUrlTemplate,
    ) -> Self {
        Self {
            diagnostic: remote_open_diagnostic(kind, template),
        }
    }

    /// Retains `source` (the complete error that carried the failure) as
    /// the hidden technical source.
    pub(super) fn into_failure(
        self,
        source: impl std::error::Error + Send + Sync + 'static,
    ) -> Failure {
        Failure::with_source(self.diagnostic, source)
    }
}

/// The diagnostic for a remote that could not be opened. The endpoint is
/// named only in redacted form.
fn remote_open_diagnostic(
    kind: &RemoteOpenFailureKind,
    template: &gat_core::endpoint::RemoteUrlTemplate,
) -> Diagnostic {
    let code = remote_open_code(kind);
    let subject = UserLine::redacted_url(&crate::redaction::render_remote_template(template));
    let remote = |summary: UserLine| Diagnostic::new(code, summary).with_subject(subject);
    match kind {
        RemoteOpenFailureKind::NonUnicodeVariable { name } => {
            non_unicode_variable_diagnostic(name.as_str())
        }
        RemoteOpenFailureKind::InvalidInterpolation => {
            super::interpolate::interpolation_syntax_diagnostic()
        }
        RemoteOpenFailureKind::MissingVariable { name } => {
            super::interpolate::missing_variable_diagnostic(name.as_str())
        }
        RemoteOpenFailureKind::MalformedUrl => remote("Invalid remote url".into()).with_hint(
            "Check the url scheme, host, and any `?query=params` against the backend's \
             documented options.",
        ),
        RemoteOpenFailureKind::UnsupportedBackend => remote("Unsupported remote scheme".into())
            .with_hint(
                "Check that this gat build was compiled with support for this backend, and \
             that the url scheme is spelled correctly.",
            ),
        RemoteOpenFailureKind::InvalidFileRemote { reason } => {
            let (summary, hint) = invalid_file_remote_wording(*reason);
            remote(summary.into()).with_hint(hint)
        }
        RemoteOpenFailureKind::FileOnlyOption => remote("Unsupported remote option".into())
            .with_hint("`dir_sync` applies only to `file://` remotes."),
        RemoteOpenFailureKind::DisallowedScheme => remote("Unsupported remote scheme".into())
            .with_hint(
                "gat supports `file://`, `s3://`, `azblob://`, `gcs://`, and `oss://` remotes \
             only.",
            ),
        RemoteOpenFailureKind::UnsupportedCapability => {
            remote("Remote does not support a required operation".into()).with_hint(
                "gat requires stat/read/write/list/delete for every remote, plus multipart \
             writes for non-file remotes; check this backend's own opendal capability docs.",
            )
        }
        RemoteOpenFailureKind::PermissionDenied => {
            remote("Permission denied while checking remote".into())
                .with_hint(LISTING_PERMISSION_HINT)
        }
        RemoteOpenFailureKind::NotFound => remote("Not found on remote".into()),
        RemoteOpenFailureKind::ReadinessTimedOut { budget } => remote(UserLine::compose([
            UserLine::authored("Remote did not become ready within "),
            seconds(*budget),
        ]))
        .with_hint(READINESS_TIMEOUT_HINT),
        RemoteOpenFailureKind::Unavailable => remote("Remote is unavailable".into())
            .with_hint("This may be transient; retrying later may succeed."),
        RemoteOpenFailureKind::OperationFailed => remote("Remote operation failed".into()),
    }
}

/// Summary and hint for a `file://` remote url that violates a file-remote
/// rule.
const fn invalid_file_remote_wording(
    reason: InvalidFileRemoteReason,
) -> (&'static str, &'static str) {
    const INVALID_PATH: &str = "Invalid file remote path";
    match reason {
        InvalidFileRemoteReason::MissingAbsolutePath => (
            INVALID_PATH,
            "File remotes need three slashes and an absolute path, e.g. \
             `file:///absolute/path`.",
        ),
        InvalidFileRemoteReason::RelativeRoot => (
            INVALID_PATH,
            "The `root` option of a file remote must be an absolute path.",
        ),
        InvalidFileRemoteReason::InvalidDrivePath => (
            INVALID_PATH,
            "Write a drive-letter path as `file:///C:/absolute/path`.",
        ),
        InvalidFileRemoteReason::RepeatedDirectorySync => (
            "Invalid remote option",
            "`dir_sync` may appear only once in a file remote url.",
        ),
        InvalidFileRemoteReason::InvalidDirectorySync => (
            "Invalid remote option",
            "`dir_sync` must be `required` or `disabled`.",
        ),
        InvalidFileRemoteReason::UnsupportedOption => (
            "Unsupported remote option",
            "File remote urls support only the `root` and `dir_sync` options.",
        ),
    }
}

fn non_unicode_variable_diagnostic(name: &str) -> Diagnostic {
    Diagnostic::new(
        ErrorCode::InvalidArgumentValue,
        "Template variable is not Unicode",
    )
    .with_subject(UserLine::identifier(name))
}

/// `N seconds` for a readiness budget.
fn seconds(budget: std::time::Duration) -> UserLine {
    UserLine::compose([
        UserLine::count(budget.as_secs()),
        UserLine::authored(" seconds"),
    ])
}

/// Readiness wording shared by all workflows before workers receive a
/// client, naming the configured remote rather than its endpoint. `None`
/// for failures that have no readiness-specific wording.
pub(super) fn readiness_diagnostic(
    kind: &RemoteOpenFailureKind,
    remote_name: &str,
) -> Option<Diagnostic> {
    let remote = UserLine::with_identifier("remote '", remote_name, "'");
    match kind {
        RemoteOpenFailureKind::NonUnicodeVariable { name } => {
            Some(non_unicode_variable_diagnostic(name.as_str()))
        }
        RemoteOpenFailureKind::ReadinessTimedOut { budget } => Some(
            Diagnostic::new(
                ErrorCode::RemoteUnavailable,
                UserLine::compose([
                    UserLine::authored("Readiness check for "),
                    remote,
                    UserLine::authored(" did not complete within "),
                    seconds(*budget),
                ]),
            )
            .with_hint(READINESS_TIMEOUT_HINT),
        ),
        RemoteOpenFailureKind::PermissionDenied => Some(
            Diagnostic::new(
                ErrorCode::RemotePermissionDenied,
                UserLine::compose([
                    UserLine::authored("Permission denied while checking "),
                    remote,
                ]),
            )
            .with_hint(LISTING_PERMISSION_HINT),
        ),
        RemoteOpenFailureKind::InvalidInterpolation
        | RemoteOpenFailureKind::MissingVariable { .. }
        | RemoteOpenFailureKind::MalformedUrl
        | RemoteOpenFailureKind::UnsupportedBackend
        | RemoteOpenFailureKind::InvalidFileRemote { .. }
        | RemoteOpenFailureKind::FileOnlyOption
        | RemoteOpenFailureKind::DisallowedScheme
        | RemoteOpenFailureKind::UnsupportedCapability
        | RemoteOpenFailureKind::NotFound
        | RemoteOpenFailureKind::Unavailable
        | RemoteOpenFailureKind::OperationFailed => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn readiness_timeout_is_unavailable_with_budget_and_credential_provider_hint() {
        let kind = gat_engine::RemoteOpenFailureKind::ReadinessTimedOut {
            budget: std::time::Duration::from_secs(10),
        };
        let diagnostic = readiness_diagnostic(&kind, "origin").unwrap();
        assert_eq!(diagnostic.code(), ErrorCode::RemoteUnavailable);
        assert!(diagnostic.summary().contains("origin"));
        assert!(diagnostic.summary().contains("10 seconds"));
        assert!(
            diagnostic
                .hints()
                .join(" ")
                .contains("Credential discovery")
        );
        assert!(!diagnostic.hints().join(" ").contains("missing credentials"));
    }

    #[test]
    fn file_only_option_on_a_network_remote_is_an_invalid_remote() {
        let template = gat_core::endpoint::RemoteUrlTemplate::from_string(
            "s3://bucket/root?dir_sync=disabled&access_key_id=SYNTHETIC-SECRET".to_owned(),
        );
        let kind = gat_engine::RemoteOpenFailureKind::FileOnlyOption;
        let diagnostic = remote_open_diagnostic(&kind, &template);
        assert_eq!(diagnostic.code(), ErrorCode::RemoteInvalid);
        assert_eq!(diagnostic.summary(), "Unsupported remote option");
        assert!(diagnostic.hints().join(" ").contains("dir_sync"));
        assert!(!diagnostic.subject().unwrap().contains("SYNTHETIC-SECRET"));
    }

    #[test]
    fn invalid_file_remote_reasons_have_matching_expected_headlines() {
        let template = gat_core::endpoint::RemoteUrlTemplate::from_string(
            "file:///srv/gat?token=SYNTHETIC-SECRET".to_owned(),
        );
        for (reason, summary, hint) in [
            (
                InvalidFileRemoteReason::MissingAbsolutePath,
                "Invalid file remote path",
                "three slashes",
            ),
            (
                InvalidFileRemoteReason::RelativeRoot,
                "Invalid file remote path",
                "`root`",
            ),
            (
                InvalidFileRemoteReason::InvalidDrivePath,
                "Invalid file remote path",
                "drive-letter",
            ),
            (
                InvalidFileRemoteReason::RepeatedDirectorySync,
                "Invalid remote option",
                "only once",
            ),
            (
                InvalidFileRemoteReason::InvalidDirectorySync,
                "Invalid remote option",
                "`required` or `disabled`",
            ),
            (
                InvalidFileRemoteReason::UnsupportedOption,
                "Unsupported remote option",
                "`root` and `dir_sync`",
            ),
        ] {
            let kind = RemoteOpenFailureKind::InvalidFileRemote { reason };
            let diagnostic = remote_open_diagnostic(&kind, &template);
            assert_eq!(diagnostic.code(), ErrorCode::RemoteInvalid, "{reason:?}");
            assert_eq!(diagnostic.summary(), summary, "{reason:?}");
            assert!(diagnostic.hints().join(" ").contains(hint), "{reason:?}");
            assert!(!diagnostic.subject().unwrap().contains("SYNTHETIC-SECRET"));
        }
    }

    #[test]
    fn readiness_mapping_never_renders_backend_secrets_or_unredacted_endpoint() {
        for kind in [
            gat_engine::RemoteOpenFailureKind::PermissionDenied,
            gat_engine::RemoteOpenFailureKind::ReadinessTimedOut {
                budget: std::time::Duration::from_secs(10),
            },
        ] {
            let template = gat_core::endpoint::RemoteUrlTemplate::from_string(
                "s3://bucket/root?access_key_id=SYNTHETIC-SECRET".to_owned(),
            );
            let diagnostic = remote_open_diagnostic(&kind, &template);
            assert!(!diagnostic.summary().contains("SYNTHETIC-SECRET"));
            assert!(!diagnostic.subject().unwrap().contains("SYNTHETIC-SECRET"));
            assert!(!diagnostic.hints().join(" ").contains("SYNTHETIC-SECRET"));
            if kind == gat_engine::RemoteOpenFailureKind::PermissionDenied {
                assert!(diagnostic.hints().join(" ").contains("listing"));
            }
        }
    }
}
