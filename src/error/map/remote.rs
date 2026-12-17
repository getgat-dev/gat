//! `Failure` mapping helpers for engine-owned remote-open errors.

use super::super::{Diagnostic, ErrorCode};
use crate::presentation::UserLine;
use gat_core::endpoint::{RemoteScheme, RemoteUrlTemplate, TemplateScheme};
use gat_engine::{InvalidFileRemoteReason, RemoteOpenFailureKind};

const READINESS_TIMEOUT_HINT: &str = "Credential discovery or the remote endpoint may be \
     unreachable. Check the configured credential provider and network access.";
const LISTING_PERMISSION_HINT: &str = "Check the credentials resolved by this backend and \
     ensure they permit listing the configured remote root.";
pub(super) const FILE_REMOTE_PERMISSION_HINT: &str =
    "Check that you can create, read and write files in the remote's directory.";
const PROVIDERS_REFERENCE_HINT: &str = "See https://getgat.dev/references/remote-providers for each provider's credential sources \
     and URL options.";
const REMOTE_NOT_FOUND_HINT: &str = "Check the bucket or container name, the prefix, and the \
     region or endpoint in the remote URL.";
const TRANSIENT_HINT: &str = "Check network access to the remote endpoint; this may be \
     transient, and retrying later may succeed.";

/// Where the standard credentials come from for the provider the
/// template's configured scheme names (configuration text, not error text);
/// generic when that scheme is unsupported or known only after expansion.
fn credentials_hint(template: &RemoteUrlTemplate) -> UserLine {
    match template.scheme() {
        TemplateScheme::Supported(RemoteScheme::S3) => "Set AWS_ACCESS_KEY_ID and \
            AWS_SECRET_ACCESS_KEY (plus AWS_SESSION_TOKEN for temporary credentials), or \
            select a profile with AWS_PROFILE or `profile=` in the remote URL."
            .into(),
        TemplateScheme::Supported(RemoteScheme::Azblob) => "Set AZURE_STORAGE_ACCOUNT_NAME and \
            AZURE_STORAGE_ACCOUNT_KEY, AZURE_STORAGE_SAS_TOKEN, or AZURE_STORAGE_BEARER_TOKEN."
            .into(),
        TemplateScheme::Supported(RemoteScheme::Gcs) => UserLine::use_hint(
            "gcloud auth application-default login",
            " or set GOOGLE_APPLICATION_CREDENTIALS to a credential file.",
        ),
        TemplateScheme::Supported(RemoteScheme::Oss) => "Set ALIBABA_CLOUD_ACCESS_KEY_ID and \
            ALIBABA_CLOUD_ACCESS_KEY_SECRET (plus ALIBABA_CLOUD_SECURITY_TOKEN for temporary \
            credentials)."
            .into(),
        TemplateScheme::Supported(RemoteScheme::File)
        | TemplateScheme::Unsupported
        | TemplateScheme::Deferred => {
            "Configure credentials for this remote's storage provider.".into()
        }
    }
}

/// Lists every [`RemoteScheme`], so the hint cannot drift from the allowlist.
fn supported_schemes_hint() -> UserLine {
    let schemes = RemoteScheme::ALL.map(|scheme| {
        UserLine::compose([
            UserLine::authored("`"),
            UserLine::authored(scheme.as_str()),
            UserLine::authored("://`"),
        ])
        .unbroken()
    });
    UserLine::compose([
        UserLine::authored("Supported remote schemes: "),
        UserLine::join(schemes, ", "),
        UserLine::authored("."),
    ])
}

/// The diagnostic for a remote that could not be opened. The endpoint is
/// named only in redacted form, as the subject. Each arm states its own error
/// code, so a variant's classification has exactly one source.
pub(super) fn remote_open_diagnostic(
    kind: &RemoteOpenFailureKind,
    template: &RemoteUrlTemplate,
) -> Diagnostic {
    let subject = UserLine::redacted_url(&crate::redaction::render_remote_template(template));
    let remote =
        |code: ErrorCode, summary: UserLine| Diagnostic::new(code, summary).with_subject(subject);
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
        RemoteOpenFailureKind::MalformedUrl => remote(
            ErrorCode::RemoteInvalid,
            "Invalid remote configuration".into(),
        )
        .with_hint(
            "Check the URL scheme, host, and any `?query=params` (such as the region) \
             against the backend's documented options.",
        )
        .with_hint(PROVIDERS_REFERENCE_HINT),
        RemoteOpenFailureKind::UnsupportedBackend => remote(
            ErrorCode::RemoteInvalid,
            "The remote backend does not support a requested operation or option".into(),
        )
        .with_hint("Check the URL's `?query=params` against the backend's documented options.")
        .with_hint(PROVIDERS_REFERENCE_HINT),
        RemoteOpenFailureKind::InvalidFileRemote { reason } => {
            let (summary, hint) = invalid_file_remote_wording(*reason);
            remote(ErrorCode::RemoteInvalid, summary.into()).with_hint(hint)
        }
        RemoteOpenFailureKind::FileOnlyOption => {
            remote(ErrorCode::RemoteInvalid, "Unsupported remote option".into())
                .with_hint("`dir_sync` applies only to `file://` remotes.")
        }
        RemoteOpenFailureKind::DisallowedScheme => {
            remote(ErrorCode::RemoteInvalid, "Unsupported remote scheme".into())
                .with_hint(supported_schemes_hint())
        }
        RemoteOpenFailureKind::UnsupportedCapability => remote(
            ErrorCode::RemoteInvalid,
            "Remote does not support a required operation".into(),
        )
        .with_hint(
            "Gat requires stat/read/write/list/delete for every remote, plus multipart \
             writes for non-file remotes; check this backend's own OpenDAL capability docs.",
        ),
        RemoteOpenFailureKind::CredentialsUnavailable => remote(
            ErrorCode::RemotePermissionDenied,
            "No usable credentials were found for the remote".into(),
        )
        .with_hint(credentials_hint(template))
        .with_hint(PROVIDERS_REFERENCE_HINT),
        RemoteOpenFailureKind::PermissionDenied
            if matches!(
                template.scheme(),
                TemplateScheme::Supported(RemoteScheme::File)
            ) =>
        {
            remote(
                ErrorCode::RemotePermissionDenied,
                "Permission denied for the file remote's directory".into(),
            )
            .with_hint(FILE_REMOTE_PERMISSION_HINT)
        }
        RemoteOpenFailureKind::PermissionDenied => remote(
            ErrorCode::RemotePermissionDenied,
            "The remote denied access with the resolved credentials".into(),
        )
        .with_hint(LISTING_PERMISSION_HINT)
        .with_hint(PROVIDERS_REFERENCE_HINT),
        RemoteOpenFailureKind::NotFound => remote(
            ErrorCode::ObjectMissing,
            "The remote bucket, container, or path was not found".into(),
        )
        .with_hint(REMOTE_NOT_FOUND_HINT),
        RemoteOpenFailureKind::RateLimited => remote(
            ErrorCode::RemoteUnavailable,
            "The remote is rate-limiting requests".into(),
        )
        .with_hint("Wait and retry, or lower `network.request_concurrency`."),
        RemoteOpenFailureKind::ReadinessTimedOut { budget } => remote(
            ErrorCode::RemoteUnavailable,
            UserLine::compose([
                UserLine::authored("Remote did not become ready within "),
                seconds(*budget),
            ]),
        )
        .with_hint(READINESS_TIMEOUT_HINT),
        RemoteOpenFailureKind::Unavailable => remote(
            ErrorCode::RemoteUnavailable,
            "The remote could not be reached or did not respond in time".into(),
        )
        .with_hint(TRANSIENT_HINT),
        RemoteOpenFailureKind::OperationFailed => remote(
            ErrorCode::RemoteOperationFailed,
            "The remote failed for an unexpected reason".into(),
        )
        .with_hint("Check the remote URL, credentials, and network access, then retry.")
        .with_hint(PROVIDERS_REFERENCE_HINT),
    }
}

/// Summary and hint for a `file://` remote URL that violates a file-remote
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
            "`dir_sync` may appear only once in a file remote URL.",
        ),
        InvalidFileRemoteReason::InvalidDirectorySync => (
            "Invalid remote option",
            "`dir_sync` must be `required` or `disabled`.",
        ),
        InvalidFileRemoteReason::UnsupportedOption => (
            "Unsupported remote option",
            "File remote URLs support only the `root` and `dir_sync` options.",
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

/// The lowercase clause for the same failure inside a non-fatal finding
/// (a repair row), where a full diagnostic has no place. Kinds that are
/// configuration mistakes rather than remote conditions share one clause.
pub(super) const fn remote_open_clause(kind: Option<&RemoteOpenFailureKind>) -> &'static str {
    match kind {
        Some(RemoteOpenFailureKind::ReadinessTimedOut { .. }) => {
            "the remote readiness check timed out; check the credential provider and network \
             access"
        }
        Some(RemoteOpenFailureKind::PermissionDenied) => {
            "the remote denied access with the resolved credentials"
        }
        Some(RemoteOpenFailureKind::CredentialsUnavailable) => {
            "no usable credentials were found for the remote"
        }
        Some(RemoteOpenFailureKind::NotFound) => {
            "the remote bucket, container, or path was not found"
        }
        Some(RemoteOpenFailureKind::RateLimited) => "the remote is rate-limiting requests",
        Some(RemoteOpenFailureKind::Unavailable) => {
            "the remote could not be reached or did not respond in time"
        }
        Some(
            RemoteOpenFailureKind::NonUnicodeVariable { .. }
            | RemoteOpenFailureKind::InvalidInterpolation
            | RemoteOpenFailureKind::MissingVariable { .. }
            | RemoteOpenFailureKind::MalformedUrl
            | RemoteOpenFailureKind::UnsupportedBackend
            | RemoteOpenFailureKind::InvalidFileRemote { .. }
            | RemoteOpenFailureKind::FileOnlyOption
            | RemoteOpenFailureKind::DisallowedScheme
            | RemoteOpenFailureKind::UnsupportedCapability
            | RemoteOpenFailureKind::OperationFailed,
        )
        | None => "the remote could not be opened",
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
        let template = RemoteUrlTemplate::from("s3://bucket/prefix");
        let diagnostic = remote_open_diagnostic(&kind, &template);
        assert_eq!(diagnostic.code(), ErrorCode::RemoteUnavailable);
        assert!(diagnostic.summary().contains("10 seconds"));
        assert!(
            diagnostic
                .hints()
                .join(" ")
                .contains("Credential discovery")
        );
        assert!(!diagnostic.hints().join(" ").contains("missing credentials"));
    }

    /// A remote condition reads the same as a diagnostic summary and as a
    /// repair-row clause, apart from the leading capital.
    #[test]
    fn remote_conditions_share_wording_between_diagnostic_and_clause() {
        let template = RemoteUrlTemplate::from("s3://bucket/prefix");
        for kind in [
            RemoteOpenFailureKind::PermissionDenied,
            RemoteOpenFailureKind::CredentialsUnavailable,
            RemoteOpenFailureKind::NotFound,
            RemoteOpenFailureKind::RateLimited,
            RemoteOpenFailureKind::Unavailable,
        ] {
            let summary = remote_open_diagnostic(&kind, &template)
                .summary()
                .to_string();
            let clause = remote_open_clause(Some(&kind));
            assert_eq!(summary[1..], clause[1..], "{kind:?}");
            assert!(summary[..1].eq_ignore_ascii_case(&clause[..1]), "{kind:?}");
        }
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

    /// Every remote-level cause has its own summary and at least one hint,
    /// keeps the non-secret region visible, and never renders a secret that
    /// sits next to it in the url.
    #[test]
    fn remote_open_causes_are_explained_without_leaking_adjacent_secrets() {
        const SECRET: &str = "SENTINEL-remote-open-secret";
        let template = gat_core::endpoint::RemoteUrlTemplate::from_string(format!(
            "s3://bucket/root?access_key_id={SECRET}&region=eu-west-1&secret_access_key={SECRET}"
        ));
        for (kind, code, summary) in [
            (
                RemoteOpenFailureKind::CredentialsUnavailable,
                ErrorCode::RemotePermissionDenied,
                "No usable credentials were found for the remote",
            ),
            (
                RemoteOpenFailureKind::PermissionDenied,
                ErrorCode::RemotePermissionDenied,
                "The remote denied access with the resolved credentials",
            ),
            (
                RemoteOpenFailureKind::NotFound,
                ErrorCode::ObjectMissing,
                "The remote bucket, container, or path was not found",
            ),
            (
                RemoteOpenFailureKind::Unavailable,
                ErrorCode::RemoteUnavailable,
                "The remote could not be reached or did not respond in time",
            ),
            (
                RemoteOpenFailureKind::RateLimited,
                ErrorCode::RemoteUnavailable,
                "The remote is rate-limiting requests",
            ),
            (
                RemoteOpenFailureKind::MalformedUrl,
                ErrorCode::RemoteInvalid,
                "Invalid remote configuration",
            ),
            (
                RemoteOpenFailureKind::OperationFailed,
                ErrorCode::RemoteOperationFailed,
                "The remote failed for an unexpected reason",
            ),
        ] {
            let diagnostic = remote_open_diagnostic(&kind, &template);
            assert_eq!(diagnostic.code(), code, "{kind:?}");
            assert_eq!(diagnostic.summary(), summary, "{kind:?}");
            assert!(!diagnostic.hints().is_empty(), "{kind:?}");
            assert_eq!(
                diagnostic.subject(),
                Some(
                    "s3://bucket/root?access_key_id=REDACTED&region=eu-west-1&\
                     secret_access_key=REDACTED"
                ),
                "{kind:?}"
            );
            let rendered = format!(
                "{} {:?} {:?} {:?}",
                diagnostic.summary(),
                diagnostic.detail(),
                diagnostic.subject(),
                diagnostic.hints()
            );
            assert!(!rendered.contains(SECRET), "{rendered}");
        }
    }

    #[test]
    fn missing_credentials_point_at_the_providers_standard_sources() {
        for (url, expected) in [
            ("s3://bucket/root?region=eu-west-1", "AWS_ACCESS_KEY_ID"),
            ("azblob://container/root", "AZURE_STORAGE_ACCOUNT_KEY"),
            ("gcs://bucket/root", "GOOGLE_APPLICATION_CREDENTIALS"),
            ("oss://bucket/root", "ALIBABA_CLOUD_ACCESS_KEY_ID"),
            (
                "gcs://bucket/root",
                "Use `gcloud auth application-default login` or",
            ),
            // Unknown until expansion, or not a supported scheme: no guess.
            ("${REMOTE}", "Configure credentials"),
            ("${SCHEME}://bucket/root", "Configure credentials"),
            ("S3://bucket/root", "Configure credentials"),
        ] {
            let template = gat_core::endpoint::RemoteUrlTemplate::from_string(url.to_owned());
            let diagnostic =
                remote_open_diagnostic(&RemoteOpenFailureKind::CredentialsUnavailable, &template);
            let hints = diagnostic.hints().join(" ");
            assert!(hints.contains(expected), "{url}: {hints}");
            assert!(
                hints.contains("https://getgat.dev/references/remote-providers"),
                "{url}: {hints}"
            );
        }
    }

    #[test]
    fn disallowed_scheme_hint_lists_every_supported_scheme() {
        let template = RemoteUrlTemplate::from("ftp://host/path");
        let diagnostic =
            remote_open_diagnostic(&RemoteOpenFailureKind::DisallowedScheme, &template);
        assert_eq!(
            diagnostic.hints(),
            ["Supported remote schemes: `file://`, `s3://`, `azblob://`, `gcs://`, `oss://`."]
        );
    }

    #[test]
    fn remote_open_mapping_never_renders_backend_secrets_or_unredacted_endpoint() {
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
