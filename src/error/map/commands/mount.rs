//! `Failure` mapping for command and engine mount workflows.

use super::super::super::{Diagnostic, ErrorCode, Failure};
use crate::presentation::UserLine;
use gat_command::MountError;
use gat_engine::{LockFailureKind, MountSourceErrorKind};

fn mount_scope_diagnostic(
    code: ErrorCode,
    name: &gat_core::name::MountName,
    scope: gat_core::config::ConfigScope,
    requested: Option<gat_core::config::ConfigScope>,
) -> Diagnostic {
    Diagnostic::new(code, "Conflicting scope for mount")
        .with_subject(UserLine::identifier(name.as_str()))
        .with_detail(super::definition_scope(scope, requested))
        .with_hint(UserLine::use_hint(
            crate::presentation::config_scope_flag(scope),
            " to target the effective mount.",
        ))
}

impl From<MountError> for Failure {
    fn from(err: MountError) -> Self {
        match err {
            MountError::Repository(source) => (*source).into(),
            MountError::Workflow(source) => (*source).into(),
            MountError::RootOwnedAssets { ref path } => Self::expected(
                Diagnostic::new(
                    ErrorCode::MountOwnedPath,
                    "The mount target conflicts with a root-owned path",
                )
                .with_subject(UserLine::gat_path(path))
                .with_hint("Choose a target with no root-owned file at, above, or below it in `gat.lock`."),
            ),
            MountError::NotFound { ref name } => Self::expected(
                Diagnostic::new(ErrorCode::InvalidArgumentValue, "Unknown mount")
                    .with_subject(UserLine::identifier(name.as_str()))
                    .with_hint(UserLine::run_hint("gat mount list -o", " to check names.")),
            ),
            MountError::AlreadyExists { ref name } => Self::expected(
                Diagnostic::new(ErrorCode::Conflict, "Duplicate mount name")
                    .with_subject(UserLine::identifier(name.as_str()))
                    .with_hint(UserLine::run_hint(
                        "gat mount update --help",
                        " to see how to change the mount in place.",
                    )),
            ),
            MountError::ShadowedOnAdd {
                ref name,
                shadowing_scope: existing_scope,
            }
            | MountError::WouldShadowExisting {
                ref name,
                existing_scope,
            } => Self::expected(
                Diagnostic::new(
                    ErrorCode::Conflict,
                    "Another scope already defines this mount",
                )
                .with_subject(UserLine::identifier(name.as_str()))
                .with_detail(super::definition_scope(existing_scope, None))
                .with_hint(UserLine::run_hint(
                    "gat mount show <name>",
                    " to review the existing mount or choose a different name.",
                )),
            ),
            MountError::RemovalWouldRevealOwnershipChange {
                ref name,
                revealed_scope,
                ref revealed_target,
            } => Self::expected(
                Diagnostic::new(
                    ErrorCode::Conflict,
                    "Removing this mount would change ownership of tracked files",
                )
                .with_subject(UserLine::identifier(name.as_str()))
                .with_detail(UserLine::compose([
                    UserLine::authored("The "),
                    UserLine::authored(revealed_scope.as_str()),
                    UserLine::authored(" mount would take ownership under "),
                    UserLine::gat_path(revealed_target),
                    UserLine::authored("."),
                ]))
                .with_hint("Review the inherited mount target before removing the override."),
            ),
            MountError::ShadowedOnMutate {
                ref name,
                shadowing_scope,
            } => Self::expected(mount_scope_diagnostic(
                ErrorCode::Conflict,
                name,
                shadowing_scope,
                None,
            )),
            MountError::WrongScope {
                ref name,
                actual_scope,
                requested_scope,
            } => Self::expected(mount_scope_diagnostic(
                ErrorCode::InvalidArgumentValue,
                name,
                actual_scope,
                Some(requested_scope),
            )),
            MountError::ExplicitRemoteNotFound { ref name } => Self::expected(
                Diagnostic::new(
                    ErrorCode::InvalidArgumentValue,
                    "Unknown remote for this mount",
                )
                .with_subject(UserLine::identifier(name.as_str()))
                .with_hint(UserLine::run_hint(
                    "gat remote list -o",
                    " in the destination repository. For a source remote, check `gat.yaml` at the selected revision.",
                )),
            ),
            MountError::RouteScopeConflict {
                ref route,
                defining_scope,
                write_scope,
                ..
            } => Self::expected(
                Diagnostic::new(
                    ErrorCode::Conflict,
                    "Conflicting route from a higher-priority scope",
                )
                .with_subject(UserLine::identifier(route.as_str()))
                .with_detail(super::definition_scope(defining_scope, Some(write_scope)))
                .with_hint("To keep the existing route, replace `--remote` with `--no-setup` and retry."),
            ),
            MountError::Source {
                kind, ref location, ..
            } => match kind {
                MountSourceErrorKind::Cancelled => {
                    Self::expected(super::super::cancelled("Source clone cancelled"))
                }
                MountSourceErrorKind::InvalidLocation => Self::expected(
                    Diagnostic::new(
                        ErrorCode::InvalidArgumentValue,
                        "Not a recognized Git repository location",
                    )
                    .with_hint(
                        "Provide a local path, an `https://`/`http://`/`ssh://`/`git://`/`file://` \
                             URL, or an scp-like `[user@]host:path`.",
                    ),
                ),
                MountSourceErrorKind::MissingRepositoryName => Self::expected(
                    Diagnostic::new(
                        ErrorCode::InvalidArgumentValue,
                        "Could not infer a mount target name from that location",
                    )
                    .with_hint("Provide the target directory after the source URL."),
                ),
                MountSourceErrorKind::LocalSourceMissing => Self::expected(
                    Diagnostic::new(
                        ErrorCode::InvalidArgumentValue,
                        "Local mount source does not exist",
                    )
                    .with_hint("Check the path to the source Git repository."),
                ),
                MountSourceErrorKind::ResolveRevision => Self::with_source(
                    Diagnostic::new(
                        ErrorCode::InvalidArgumentValue,
                        "Could not resolve that revision in the source repository",
                    ),
                    err,
                ),
                MountSourceErrorKind::LoadLock(kind) => {
                    let mut diagnostic = super::super::repository::repository_access_diagnostic(
                        gat_engine::RepositoryAccessFailureKind::Lock(kind),
                    )
                    .with_detail("The affected lock belongs to the mount source repository.");
                    if kind == LockFailureKind::Corrupt {
                        diagnostic = diagnostic.without_hints().with_hint(
                            "Use `--rev` to select a valid source commit or commit a repaired gat.lock in the source repository.",
                        );
                    }
                    Self::with_source(diagnostic, err)
                }
                MountSourceErrorKind::ClonePrepare | MountSourceErrorKind::CloneFetch => {
                    let url = crate::redaction::RedactedUrl::render(location.as_location_str());
                    Self::with_source(
                        Diagnostic::new(
                            ErrorCode::RemoteUnavailable,
                            "Could not clone the source repository",
                        )
                        .with_subject(UserLine::redacted_url(&url)),
                        err,
                    )
                }
                MountSourceErrorKind::UnsupportedHashKind => Self::with_source(
                    Diagnostic::new(
                        ErrorCode::GitOperationFailed,
                        "The source repository uses an unsupported Git object hash format",
                    )
                    .with_hint("Use a source repository with a supported Git object format."),
                    err,
                ),
                MountSourceErrorKind::InferredTarget => Self::with_source(
                    Diagnostic::new(
                        ErrorCode::InvalidArgumentValue,
                        "Could not infer a valid mount target from that location",
                    ),
                    err,
                ),
                MountSourceErrorKind::ResolvePath
                | MountSourceErrorKind::CreateTemporary
                | MountSourceErrorKind::OpenRepository
                | MountSourceErrorKind::LoadConfig => Self::with_source(
                    Diagnostic::new(
                        ErrorCode::FilesystemUnavailable,
                        "Could not prepare the mount source repository",
                    ),
                    err,
                ),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gat_core::config::ConfigScope;
    use gat_engine::MountWorkflowError;

    #[test]
    fn shadowed_mount_operations_report_the_effective_scope_and_ownership_risk() {
        let add = Failure::from(MountError::WouldShadowExisting {
            name: "models".into(),
            existing_scope: ConfigScope::Project,
        });
        assert_eq!(
            add.diagnostic().detail().as_deref(),
            Some("Defined in: project")
        );
        let update = Failure::from(MountError::ShadowedOnMutate {
            name: "models".into(),
            shadowing_scope: ConfigScope::Local,
        });
        assert_eq!(update.diagnostic().code(), ErrorCode::Conflict);
        assert!(update.diagnostic().hints()[0].contains("--local"));
        let remove = Failure::from(MountError::RemovalWouldRevealOwnershipChange {
            name: "models".into(),
            revealed_scope: ConfigScope::Global,
            revealed_target: gat_core::lexical_path::GatPath::parse_canonical("data/models")
                .unwrap(),
        });
        let detail = remove.diagnostic().detail().unwrap();
        assert!(
            detail.contains("global") && detail.contains("data/models"),
            "{detail}"
        );
        assert!(remove.diagnostic().summary().contains("ownership"));
    }

    #[test]
    fn storage_hints_account_for_the_selected_revision_and_uncommitted_setup() {
        let absent = Failure::from(MountError::ExplicitRemoteNotFound {
            name: "origin".into(),
        });
        let hint = &absent.diagnostic().hints()[0];
        assert!(hint.contains("destination repository"));
        assert!(hint.contains("`gat.yaml` at the selected revision"));

        let conflict = Failure::from(MountError::RouteScopeConflict {
            route: "weights".into(),
            target: gat_core::lexical_path::GatPath::parse_canonical("models").unwrap(),
            remote: "origin".into(),
            defining_scope: gat_core::config::ConfigScope::Local,
            write_scope: gat_core::config::ConfigScope::Project,
        });
        assert!(conflict.diagnostic().hints()[0].contains("replace `--remote` with `--no-setup`"));
    }

    #[test]
    fn named_mount_rejections_identify_their_subject_on_one_line() {
        use gat_core::name::{MountName, RemoteName, RouteName};
        let mount = || MountName::from_string("models\nSENTINEL".into());
        let escaped = r#""models\nSENTINEL""#;
        for (error, subject) in [
            (MountError::NotFound { name: mount() }, escaped),
            (MountError::AlreadyExists { name: mount() }, escaped),
            (
                MountError::WrongScope {
                    name: mount(),
                    requested_scope: gat_core::config::ConfigScope::Project,
                    actual_scope: gat_core::config::ConfigScope::Local,
                },
                escaped,
            ),
            (
                MountError::ExplicitRemoteNotFound {
                    name: RemoteName::from_string("origin".into()),
                },
                "origin",
            ),
            (
                MountError::RouteScopeConflict {
                    route: RouteName::from_string("weights".into()),
                    target: gat_core::lexical_path::GatPath::parse_canonical("models").unwrap(),
                    remote: RemoteName::from_string("origin".into()),
                    defining_scope: gat_core::config::ConfigScope::Global,
                    write_scope: gat_core::config::ConfigScope::Project,
                },
                "weights",
            ),
        ] {
            let failure = Failure::from(error);
            let rendered = failure.diagnostic().subject().unwrap();
            assert_eq!(rendered, subject);
            assert!(!rendered.contains('\n'));
        }
    }

    #[test]
    fn injected_workflow_fault_maps_without_panicking_or_leaking_its_label() {
        let label = "SENTINEL_MOUNT_FAULT";
        let _guard = gat_core::fault::armed(label);
        let fault = gat_core::fault::hit(label).unwrap_err();
        let failure = Failure::from(MountWorkflowError::Fault(fault));
        assert_eq!(
            failure.diagnostic().code(),
            ErrorCode::FilesystemUnavailable
        );
        assert!(!failure.diagnostic().summary().contains(label));
        assert!(failure.diagnostic().subject().is_none());
        assert!(failure.technical_source().is_some());
    }

    /// A failed mount clone must never render the raw gix failure text
    /// or an unredacted credential-bearing URL; only the authored
    /// summary and the redacted subject may appear.
    #[test]
    fn source_clone_failure_never_renders_raw_gix_text_or_credentials() {
        let sentinel = "SENTINEL_GIX_CLONE_7c21fe08";
        let secret = "s3cr3t-token-9f0a";
        // hygiene-ok: synthetic credential-bearing test URL exercising redaction on a mount-clone failure; never dialed.
        let url = format!("https://user:{secret}@example.invalid/repo.git");
        let io_error = std::io::Error::other(format!("{sentinel}: connection reset"));
        let source =
            gat_engine::MountSourceError::test_error(MountSourceErrorKind::CloneFetch, io_error);
        let err = MountError::Source {
            kind: MountSourceErrorKind::CloneFetch,
            location: gat_core::git_location::GitLocationSpec::from_string(url),
            revision: None,
            source: Box::new(source),
        };
        let failure: Failure = err.into();
        let diagnostic = failure.diagnostic();
        let rendered = format!(
            "{}{}{}",
            diagnostic.summary(),
            diagnostic.subject().unwrap_or_default(),
            diagnostic.detail().unwrap_or_default()
        );
        assert!(
            !rendered.contains(sentinel),
            "rendered diagnostic must never contain the raw gix error text: {rendered}"
        );
        assert!(
            !rendered.contains(secret),
            "rendered diagnostic must never contain the unredacted credential: {rendered}"
        );
    }

    /// Malformed mount-transaction journal JSON
    /// must never render the raw `serde_json` parser message, only the
    /// static authored summary/hint.
    #[test]
    fn malformed_transaction_journal_json_never_renders_the_raw_serde_error_text() {
        let sentinel = "SENTINEL_SERDE_JSON_2b9f14ac";
        let json_err = serde_json::from_str::<serde_json::Value>(&format!("{{{sentinel}"))
            .expect_err("deliberately malformed JSON");
        let err = MountWorkflowError::ReadJournal {
            source: Box::new(json_err),
        };
        let failure: Failure = err.into();
        let diagnostic = failure.diagnostic();
        let rendered = format!(
            "{}{}{}",
            diagnostic.summary(),
            diagnostic.subject().unwrap_or_default(),
            diagnostic.detail().unwrap_or_default()
        );
        assert!(
            !rendered.contains(sentinel),
            "rendered diagnostic must never contain the raw serde_json error text: {rendered}"
        );
    }

    #[test]
    fn source_failures_classify_and_hide_their_source_text() {
        const SENTINEL: &str = "SENTINEL-mount-source-technical";
        for (kind, expected) in [
            (
                MountSourceErrorKind::ResolveRevision,
                ErrorCode::InvalidArgumentValue,
            ),
            (
                MountSourceErrorKind::UnsupportedHashKind,
                ErrorCode::GitOperationFailed,
            ),
            (
                MountSourceErrorKind::InferredTarget,
                ErrorCode::InvalidArgumentValue,
            ),
            (
                MountSourceErrorKind::ResolvePath,
                ErrorCode::FilesystemUnavailable,
            ),
            (
                MountSourceErrorKind::CreateTemporary,
                ErrorCode::FilesystemUnavailable,
            ),
            (
                MountSourceErrorKind::OpenRepository,
                ErrorCode::FilesystemUnavailable,
            ),
            (
                MountSourceErrorKind::LoadLock(gat_engine::LockFailureKind::Corrupt),
                ErrorCode::StateCorrupt,
            ),
            (
                MountSourceErrorKind::LoadLock(gat_engine::LockFailureKind::Unavailable),
                ErrorCode::StateUnavailable,
            ),
            (
                MountSourceErrorKind::LoadConfig,
                ErrorCode::FilesystemUnavailable,
            ),
        ] {
            let source =
                gat_engine::MountSourceError::test_error(kind, std::io::Error::other(SENTINEL));
            let failure = Failure::from(MountError::Source {
                kind,
                location: gat_core::git_location::GitLocationSpec::from_string(
                    "/srv/source".into(),
                ),
                revision: None,
                source: Box::new(source),
            });
            assert_eq!(failure.diagnostic().code(), expected, "{kind:?}");
            crate::error::map::assert_sentinel_hidden_but_retained(&failure, SENTINEL);
        }
    }

    #[test]
    fn unreadable_recovery_journal_requires_repair_without_rendering_its_source() {
        for context in 0..3 {
            let error = MountWorkflowError::ReadJournal {
                source: Box::new(std::io::Error::other("SENTINEL_JOURNAL")),
            };
            let failure: Failure = match context {
                0 => error.into(),
                1 => gat_engine::RepoSnapshotError::from(error).into(),
                _ => gat_engine::RepositoryError::PendingMountRecovery(Box::new(error)).into(),
            };
            assert_eq!(failure.diagnostic().code(), ErrorCode::RepairRequired);
            assert!(!format!("{:?}", failure.diagnostic()).contains("SENTINEL"));
            assert!(failure.technical_source().is_some());
        }
    }
}
