//! `Failure` mapping for the engine repository's typed errors.

use super::super::{Diagnostic, ErrorCode, Failure};
use super::{filesystem_code, scoped_summary};
use crate::presentation::UserLine;
use gat_engine::{LockFailureKind, RepoError, RepositoryAccessFailureKind, RepositoryError};

pub(super) fn unknown_selection_diagnostic(name: &str) -> Diagnostic {
    Diagnostic::new(ErrorCode::InvalidConfig, "Default selection does not exist")
        .with_subject(UserLine::identifier(name))
        .with_hint(UserLine::compose([
            UserLine::run_hint(
                "gat selection list -o",
                " to check names. In the scope that set the default, run ",
            ),
            UserLine::command("gat selection default <name>"),
            UserLine::authored(" or "),
            UserLine::command("gat selection default --unset"),
            UserLine::authored("."),
        ]))
}

pub(super) fn route_conflict_diagnostic(first: &str, second: &str) -> Diagnostic {
    Diagnostic::new(ErrorCode::InvalidConfig, "Two routes use the same path")
        .with_detail(UserLine::compose([
            UserLine::authored("Routes: "),
            UserLine::quoted(first),
            UserLine::authored(" and "),
            UserLine::quoted(second),
            UserLine::authored("."),
        ]))
        .with_hint(UserLine::run_hint(
            "gat route list -o",
            " and choose a different path for one route.",
        ))
}

impl From<RepositoryError> for Failure {
    fn from(err: RepositoryError) -> Self {
        match &err {
            RepositoryError::Cancelled => Self::expected(super::cancelled("Operation cancelled")),
            RepositoryError::PendingMountRecovery(source) => Self::with_source(
                super::mount::recovery_diagnostic(source.recovery_failure_kind()),
                err,
            ),
            RepositoryError::ConfigurationChanged { scope } => Self::with_source(
                Diagnostic::new(
                    ErrorCode::RepositoryUnavailable,
                    scoped_summary("The ", *scope, " configuration changed during the operation"),
                )
                .with_hint("Review the changes and retry the command."),
                err,
            ),
            RepositoryError::SettingLock { .. } => Self::with_source(
                Diagnostic::new(
                    ErrorCode::RepositoryUnavailable,
                    "Could not lock the configuration for editing",
                )
                .with_hint("Wait for other Gat commands to finish and check that the configuration directory is writable."),
                err,
            ),
            RepositoryError::CurrentDirectory(source) => Self::with_source(
                Diagnostic::new(
                    super::io_code(source),
                    "Gat could not determine the current directory",
                )
                .with_hint(
                    "Check that the directory you ran gat from still exists and is readable.",
                ),
                err,
            ),
            RepositoryError::NotRepository => Self::expected(
                Diagnostic::new(ErrorCode::NotRepository, "Not a Git repository")
                    .with_detail(
                        "No `.git` was found in the current directory or any parent directory.",
                    )
                    .with_hint(UserLine::compose([
                        UserLine::authored("Run this from inside a Git checkout, or "),
                        UserLine::command("git init"),
                        UserLine::authored(" first."),
                    ])),
            ),
            RepositoryError::ConfigPathUnavailable => Self::expected(
                Diagnostic::new(
                    ErrorCode::InvalidConfig,
                    "Cannot resolve the global Gat config path",
                )
                .with_detail(
                    "$HOME (or %USERPROFILE% on Windows) is not set, so `~/.gat/gat.yaml` has \
                     no location to resolve to.",
                )
                .with_hint("Set $HOME/%USERPROFILE%, or use a project/local config scope instead."),
            ),
            RepositoryError::ConfigLoad { scope, .. }
            | RepositoryError::ConfigLoadScoped { scope, .. } => {
                let summary = super::config_load_summary(Some(*scope));
                Self::with_source(config_diagnostic(&err, summary), err)
            }
            RepositoryError::UndefinedResourceRemote { name } => Self::with_source(
                Diagnostic::new(
                    ErrorCode::InvalidConfig,
                    "This change would leave an undefined remote",
                )
                .with_subject(UserLine::identifier(name.as_str()))
                .with_hint(UserLine::run_hint(
                    "gat route list -o",
                    " to check routes and the default. Keep the remote configured or change the references to it.",
                ))
                .with_hint("If several references are broken, correct them together in the configuration files for the listed scopes."),
                err,
            ),
            RepositoryError::InvalidEffectiveMounts(
                gat_core::config::ConfigError::MountTargetOverlap {
                    name, target, other_name, other_target,
                },
            ) => Self::with_source(
                super::config::overlapping_mounts(name.as_deref(), target, other_name, other_target),
                err,
            ),
            RepositoryError::InvalidEffectiveMounts(_) => Self::with_source(
                Diagnostic::new(
                    ErrorCode::InvalidConfig,
                    "The effective mount configuration is invalid",
                )
                .with_hint("Check the mount definitions in the global, project and local `gat.yaml` files."),
                err,
            ),
            RepositoryError::InvalidEffectiveSelections(
                gat_core::config::ConfigError::UnknownSelection { name },
            ) => Self::with_source(unknown_selection_diagnostic(name.as_str()), err),
            RepositoryError::InvalidEffectiveSelections(_) => Self::with_source(
                Diagnostic::new(
                    ErrorCode::InvalidConfig,
                    "The effective selection configuration is invalid",
                )
                .with_hint(UserLine::run_hint(
                    "gat selection list -o",
                    " to inspect configured selections.",
                )),
                err,
            ),
            RepositoryError::InvalidEffectiveRoutes(
                gat_core::config::ConfigError::RouteConflict {
                    first_name,
                    second_name,
                    ..
                },
            ) => Self::with_source(route_conflict_diagnostic(first_name, second_name), err),
            RepositoryError::InvalidEffectiveRoutes(_) => Self::with_source(
                Diagnostic::new(
                    ErrorCode::InvalidConfig,
                    "The effective route configuration is invalid",
                )
                .with_hint(UserLine::run_hint(
                    "gat route list -o",
                    " to inspect the effective routes.",
                )),
                err,
            ),
            RepositoryError::ConfigDirectoryCreate { scope, .. } => {
                let summary = scoped_summary(
                    "Could not create the directory for the ",
                    *scope,
                    " gat.yaml",
                );
                Self::with_source(
                    config_diagnostic(&err, summary)
                        .with_hint("Check that the parent directory is writable."),
                    err,
                )
            }
            RepositoryError::ConfigSerialize { scope, .. } => {
                let summary = scoped_summary("Could not serialize the ", *scope, " gat.yaml");
                Self::with_source(Diagnostic::new(ErrorCode::InvalidConfig, summary), err)
            }
            RepositoryError::ConfigWrite { scope, kind, .. } => {
                let summary = scoped_summary("Could not write the ", *scope, " gat.yaml");
                Self::with_source(
                    Diagnostic::new(filesystem_code(*kind), summary)
                        .with_hint("Check that the file is writable and the disk is not full."),
                    err,
                )
            }
        }
    }
}

fn config_diagnostic(error: &RepositoryError, summary: UserLine) -> Diagnostic {
    super::config::configuration_diagnostic(&error.config_failure_kind(), summary)
}

impl From<RepoError> for Failure {
    fn from(err: RepoError) -> Self {
        match err {
            RepoError::Config(source) => (*source).into(),
            RepoError::Access(source) => {
                let kind = source.kind();
                repository_access_failure(kind, RepoError::Access(source))
            }
            RepoError::RemoteConfig(source) => source.into(),
        }
    }
}

pub(super) fn repository_access_failure(
    kind: RepositoryAccessFailureKind,
    source: impl std::error::Error + Send + Sync + 'static,
) -> Failure {
    Failure::with_source(repository_access_diagnostic(kind), source)
}

pub(super) fn repository_access_diagnostic(kind: RepositoryAccessFailureKind) -> Diagnostic {
    let kind = match kind {
        RepositoryAccessFailureKind::Filesystem(kind) => {
            return Diagnostic::new(
                filesystem_code(kind),
                "Could not acquire the repository lock",
            );
        }
        RepositoryAccessFailureKind::RepositoryLocked => LockFailureKind::RepositoryLocked,
        RepositoryAccessFailureKind::Lock(kind) => kind,
    };
    let diagnostic = |summary: &'static str| Diagnostic::new(super::lock_code(kind), summary);
    match kind {
        LockFailureKind::RepositoryLocked => {
            diagnostic("Another Gat process is modifying this repository")
                .with_detail("It will release the lock automatically when it finishes or exits.")
        }
        LockFailureKind::Corrupt => diagnostic("gat.lock is corrupted")
            .with_hint("Restore gat.lock from a trusted version-control revision before retrying."),
        LockFailureKind::Incompatible => diagnostic("Unsupported gat.lock format")
            .with_hint("Upgrade Gat or restore gat.lock from a compatible version."),
        LockFailureKind::InvalidPath => diagnostic("gat.lock contains an invalid path")
            .with_hint(super::lock::RESTORE_LOCK_ROW_HINT),
        LockFailureKind::UnsupportedFileType => {
            diagnostic("gat.lock is not a regular file or directory").with_hint(
                "gat.lock must be a regular file or directory, not a symlink, FIFO, socket, \
                 or device.",
            )
        }
        LockFailureKind::PermissionDenied
        | LockFailureKind::StorageExhausted
        | LockFailureKind::Unavailable => diagnostic("Could not access gat.lock"),
        LockFailureKind::RepairRequired => diagnostic("gat.lock was modified while being read")
            .with_hint(UserLine::compose([
                UserLine::authored("Run the command again; if this recurs, run "),
                UserLine::command("gat system repair lock"),
                UserLine::authored("."),
            ])),
        LockFailureKind::InvalidArgument => diagnostic("Could not resolve a gat.lock pattern"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gat_engine::{RepositoryAccessError, RepositoryAccessFailureKind};

    #[test]
    fn not_repository_maps_to_a_specific_diagnostic_with_an_actionable_hint() {
        let failure = Failure::from(RepositoryError::NotRepository);
        let diagnostic = failure.diagnostic();
        assert_eq!(diagnostic.code(), ErrorCode::NotRepository);
        assert_eq!(diagnostic.summary(), "Not a Git repository");
        assert_eq!(
            diagnostic.detail().as_deref(),
            Some("No `.git` was found in the current directory or any parent directory.")
        );
        assert_eq!(
            diagnostic.hints(),
            ["Run this from inside a Git checkout, or `git init` first."]
        );
        assert!(failure.technical_source().is_none());
    }

    #[test]
    fn current_directory_failure_hides_the_os_message_but_retains_its_source() {
        const SENTINEL: &str = "gat-repository-test-sentinel: stale NFS file handle";
        let failure = Failure::from(RepositoryError::CurrentDirectory(std::io::Error::other(
            SENTINEL,
        )));
        let diagnostic = failure.diagnostic();
        assert!(!diagnostic.summary().contains(SENTINEL));
        assert!(
            diagnostic
                .detail()
                .is_none_or(|detail| !detail.contains(SENTINEL))
        );
        assert!(
            diagnostic
                .hints()
                .iter()
                .all(|hint| !hint.contains(SENTINEL))
        );

        let technical: &dyn std::error::Error = failure
            .technical_source()
            .expect("CurrentDirectory carries a technical source");
        assert!(
            std::iter::successors(Some(technical), |error| error.source())
                .any(|error| error.to_string().contains(SENTINEL))
        );
    }

    /// The failing file is named and the typed cause explained; the parser's
    /// own message (which echoes the rejected value) stays technical.
    #[test]
    fn repository_config_failure_names_the_file_and_cause_but_keeps_parser_text_technical() {
        const PARSER_SENTINEL: &str = "gat-config-parser-sentinel";
        let root = tempfile::tempdir().unwrap();
        let file = root.path().join("gat.yaml");
        std::fs::write(
            &file,
            format!("git:\n  ignore_patterns: {PARSER_SENTINEL}\n"),
        )
        .unwrap();

        let error = ::test_support::repository(root.path())
            .load_config()
            .unwrap_err();
        let failure = Failure::from(error);
        let diagnostic = failure.diagnostic();
        assert_eq!(diagnostic.code(), ErrorCode::InvalidConfig);
        assert_eq!(diagnostic.summary(), "Could not load the project gat.yaml");
        assert_eq!(diagnostic.subject(), file.to_str());
        assert_eq!(
            diagnostic.detail().as_deref(),
            Some(
                "Invalid value for `git.ignore_patterns` at line 2, column 20; expected a list \
                 of Git ignore patterns."
            )
        );
        assert!(
            diagnostic.hints()[0].contains("https://getgat.dev/references/configuration"),
            "{:?}",
            diagnostic.hints()
        );
        super::super::assert_sentinel_hidden_but_retained(&failure, PARSER_SENTINEL);
    }

    /// Every document problem renders its own typed explanation, whichever
    /// workflow (direct repository access or snapshot acquisition) hit it.
    #[test]
    fn each_config_document_problem_has_specific_wording() {
        for (text, code, detail) in [
            (
                "remotes:\n  origin:\n    urll: s3://x\n",
                ErrorCode::InvalidConfig,
                "Unknown key `remotes.origin.urll` at line 3, column 5.",
            ),
            (
                "routes:\n  models:\n    path: models\n    remoet: bulk\n",
                ErrorCode::InvalidConfig,
                "Unknown key `routes.models.remoet` at line 4, column 5.",
            ),
            (
                "cache:\n  materialization_strategy: [teleport]\n",
                ErrorCode::InvalidConfig,
                "Invalid value for `cache.materialization_strategy[0]` at line 2, column 30; \
                 expected one of reflink, hardlink, symlink, copy.",
            ),
            (
                "foo: 1\n",
                ErrorCode::InvalidConfig,
                "Unknown key `foo` at line 1, column 1.",
            ),
            (
                "remotes: [\n",
                ErrorCode::InvalidConfig,
                "Invalid YAML syntax at line 2, column 1.",
            ),
            (
                "sync:\n  auto_fetch: sometimes\n",
                ErrorCode::InvalidConfig,
                "Invalid value for `sync.auto_fetch` at line 2, column 15; expected true or false.",
            ),
            (
                "routes:\n  models:\n    path: ../escape\n    remote: origin\n",
                ErrorCode::InvalidConfig,
                "Invalid value for `routes.models.path`; expected a relative path.",
            ),
            (
                "version: 7\n",
                ErrorCode::UnsupportedConfigVersion,
                "Found configuration version 7; this version of Gat supports version 1.",
            ),
        ] {
            let root = tempfile::tempdir().unwrap();
            std::fs::write(root.path().join("gat.yaml"), text).unwrap();
            let repository = ::test_support::repository(root.path());
            for failure in [
                Failure::from(repository.load_config().unwrap_err()),
                Failure::from(gat_engine::RepoSnapshotError::from(
                    repository.load_config().unwrap_err(),
                )),
            ] {
                let diagnostic = failure.diagnostic();
                assert_eq!(diagnostic.code(), code, "{text:?}");
                assert_eq!(diagnostic.detail().as_deref(), Some(detail), "{text:?}");
                assert!(!diagnostic.hints().is_empty(), "{text:?}");
            }
        }
    }

    /// Unknown keys are user-authored text: they render through the key
    /// constructor, so terminal control sequences cannot reach the output.
    #[test]
    fn unknown_key_names_cannot_inject_terminal_control_sequences() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("gat.yaml"), "\"evil\\e[31m\\nkey\": 1\n").unwrap();
        let failure = Failure::from(
            ::test_support::repository(root.path())
                .load_config()
                .unwrap_err(),
        );
        let detail = failure.diagnostic().detail().unwrap();
        assert!(
            detail.starts_with(r#"Unknown key "evil\u{1b}[31m\nkey""#),
            "{detail}"
        );
        assert!(!detail.contains(['\u{1b}', '\n']), "{detail:?}");
    }

    #[test]
    fn repo_lock_failure_uses_semantic_diagnostics_and_retains_the_outer_error() {
        const SENTINEL: &str = "sentinel-private-gat-lock-shard";
        let err = RepoError::Access(RepositoryAccessError::for_test(
            RepositoryAccessFailureKind::Lock(LockFailureKind::PermissionDenied),
            std::io::Error::other(SENTINEL),
        ));

        let failure = Failure::from(err);
        assert_eq!(failure.diagnostic().code(), ErrorCode::PermissionDenied);
        let rendered = format!(
            "{}{}{:?}",
            failure.diagnostic().summary(),
            failure.diagnostic().detail().unwrap_or_default(),
            failure.diagnostic().hints()
        );
        assert!(!rendered.contains(SENTINEL));

        let technical = failure
            .technical_source()
            .expect("repository access retains its complete source");
        assert!(technical.downcast_ref::<RepoError>().is_some());
        assert!(
            std::iter::successors(Some(technical as &dyn std::error::Error), |error| error
                .source())
            .any(|error| error.to_string().contains(SENTINEL))
        );
    }
}

#[cfg(test)]
mod access_classification_tests {
    use super::*;
    use gat_core::config::ConfigScope;

    /// Invalid effective configuration names its kind; the core config
    /// error behind it stays technical.
    #[test]
    fn invalid_effective_configuration_hides_the_core_error_text() {
        const SENTINEL: &str = "SENTINEL-effective-config";
        let source = || gat_core::config::ConfigError::InvalidRoutePath {
            name: SENTINEL.to_owned(),
            path: SENTINEL.to_owned(),
            source: Box::new(gat_core::lexical_path::LexicalPathError::NotRelative {
                input: SENTINEL.to_owned(),
            }),
        };
        for error in [
            RepositoryError::InvalidEffectiveMounts(source()),
            RepositoryError::InvalidEffectiveRoutes(source()),
            RepositoryError::InvalidEffectiveSelections(source()),
        ] {
            let failure = Failure::from(error);
            assert_eq!(failure.diagnostic().code(), ErrorCode::InvalidConfig);
            assert!(!failure.diagnostic().hints().is_empty());
            super::super::assert_sentinel_hidden_but_retained(&failure, SENTINEL);
        }
    }

    #[test]
    fn repository_and_snapshot_preserve_config_io_and_version_failures() {
        for scoped in [false, true] {
            for (kind, expected) in [
                (
                    std::io::ErrorKind::PermissionDenied,
                    ErrorCode::PermissionDenied,
                ),
                (std::io::ErrorKind::Other, ErrorCode::FilesystemUnavailable),
            ] {
                for snapshot in [false, true] {
                    let source = gat_io::ConfigError::Unreadable {
                        path: "repo/gat.yaml".into(),
                        source: std::io::Error::new(kind, "SENTINEL_OS"),
                    };
                    let error = if scoped {
                        RepositoryError::ConfigLoadScoped {
                            scope: ConfigScope::Project,
                            source,
                        }
                    } else {
                        RepositoryError::ConfigLoad {
                            scope: ConfigScope::Project,
                            source,
                        }
                    };
                    let failure: Failure = if snapshot {
                        gat_engine::RepoSnapshotError::from(error).into()
                    } else {
                        error.into()
                    };
                    assert_eq!(failure.diagnostic().code(), expected);
                    assert!(!format!("{:?}", failure.diagnostic()).contains("SENTINEL"));
                    assert!(failure.technical_source().is_some());
                }
            }
        }
        for snapshot in [false, true] {
            let error = RepositoryError::ConfigLoad {
                scope: ConfigScope::Local,
                source: gat_io::ConfigError::Invalid {
                    path: "repo/.gat/gat.yaml".into(),
                    problem: gat_core::config::ConfigDocumentProblem::UnsupportedVersion {
                        found: 99,
                        expected: 1,
                    },
                    location: None,
                    source: None,
                },
            };
            let failure: Failure = if snapshot {
                gat_engine::RepoSnapshotError::from(error).into()
            } else {
                error.into()
            };
            assert_eq!(
                failure.diagnostic().code(),
                ErrorCode::UnsupportedConfigVersion
            );
            assert!(failure.diagnostic().detail().unwrap().contains("99"));
            assert_eq!(failure.diagnostic().subject(), Some("repo/.gat/gat.yaml"));
        }
    }

    #[test]
    fn current_directory_and_config_directory_failures_are_filesystem_errors() {
        let failure: Failure = RepositoryError::CurrentDirectory(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "SENTINEL",
        ))
        .into();
        assert_eq!(failure.diagnostic().code(), ErrorCode::PermissionDenied);
        let failure: Failure = RepositoryError::ConfigDirectoryCreate {
            scope: ConfigScope::Global,
            source: gat_io::ConfigWriteError::Write(gat_io::AtomicError::DirectoryUnavailable {
                path: "SENTINEL".into(),
                source: std::io::Error::new(std::io::ErrorKind::StorageFull, "SENTINEL"),
            }),
        }
        .into();
        assert_eq!(failure.diagnostic().code(), ErrorCode::StorageExhausted);
        assert!(!format!("{:?}", failure.diagnostic()).contains("SENTINEL"));
    }
}
