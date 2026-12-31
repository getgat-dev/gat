//! `Failure` mapping for the engine repository's typed errors.

use super::super::{Diagnostic, Failure};
use super::commands::repo_snapshot::acquisition_diagnostic;
use super::{filesystem_diagnostic, scoped_summary};
use crate::presentation::UserLine;
use gat_engine::{
    FilesystemFailureKind, LockFailureKind, RepositoryAccessFailureKind, RepositoryError,
};

pub(super) fn unknown_default_selection_diagnostic(name: &str) -> Diagnostic {
    Diagnostic::new("Default selection does not exist")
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
    Diagnostic::new("Two routes use the same path")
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

pub(super) fn configuration_changed_diagnostic(scope: gat_core::config::ConfigScope) -> Diagnostic {
    Diagnostic::new(scoped_summary(
        "The ",
        scope,
        " configuration changed during the operation",
    ))
    .with_hint("Review the changes and retry the command.")
}

impl From<RepositoryError> for Failure {
    fn from(err: RepositoryError) -> Self {
        match &err {
            RepositoryError::Cancelled => Self::new(super::cancelled("Operation cancelled")),
            RepositoryError::PendingMountRecovery(source) => {
                Self::new(acquisition_diagnostic(&source.failure_kind()))
            }
            RepositoryError::PendingMount => Self::new(super::mount::pending_diagnostic()),
            RepositoryError::ConfigurationChanged { scope } => {
                Self::new(configuration_changed_diagnostic(*scope))
            }
            RepositoryError::SettingLock { .. } => Self::new(Diagnostic::new(
                    "Could not lock the configuration for editing",
                )
                .with_hint("Wait for other Gat commands to finish and check that the configuration directory is writable.")),
            RepositoryError::CurrentDirectory(source) => Self::new(super::io_diagnostic(
                    source,
                    "Gat could not determine the current directory",
                )
                .with_hint(
                    "Check that the directory you ran gat from still exists and is readable.",
                )),
            RepositoryError::NotRepository => Self::new(Diagnostic::new("Not a Git repository")
                    .with_detail(
                        "No `.git` was found in the current directory or any parent directory.",
                    )
                    .with_hint(UserLine::compose([
                        UserLine::authored("Run this from inside a Git checkout, or "),
                        UserLine::command("git init"),
                        UserLine::authored(" first."),
                    ]))),
            RepositoryError::ConfigPathUnavailable => Self::new(Diagnostic::new(
                    "Cannot resolve the global Gat config path",
                )
                .with_detail(
                    "$HOME (or %USERPROFILE% on Windows) is not set, so `~/.gat/gat.yaml` has \
                     no location to resolve to.",
                )
                .with_hint("Set $HOME/%USERPROFILE%, or use a project/local config scope instead.")),
            RepositoryError::ConfigLoad { scope, .. } => {
                let summary = super::config_load_summary(Some(*scope));
                Self::new(config_diagnostic(&err, summary))
            }
            RepositoryError::UndefinedResourceRemote { name } => Self::new(Diagnostic::new(
                    "This change would leave an undefined remote",
                )
                .with_subject(UserLine::identifier(name.as_str()))
                .with_hint(UserLine::run_hint(
                    "gat route list -o",
                    " to check routes and the default. Keep the remote configured or change the references to it.",
                ))
                .with_hint("If several references are broken, correct them together in the configuration files for the listed scopes.")),
            RepositoryError::InvalidEffectiveMounts(
                gat_core::config::ConfigError::MountTargetOverlap {
                    name, target, other_name, other_target,
                },
            ) => Self::new(super::config::overlapping_mounts(name.as_deref(), target, other_name, other_target)),
            RepositoryError::InvalidEffectiveMounts(_) => Self::new(Diagnostic::new(
                    "The effective mount configuration is invalid",
                )
                .with_hint("Check the mount definitions in the global, project and local `gat.yaml` files.")),
            RepositoryError::InvalidEffectiveSelections(
                gat_core::config::ConfigError::UnknownSelection { name },
            ) => Self::new(unknown_default_selection_diagnostic(name.as_str())),
            RepositoryError::InvalidEffectiveSelections(_) => Self::new(Diagnostic::new(
                    "The effective selection configuration is invalid",
                )
                .with_hint(UserLine::run_hint(
                    "gat selection list -o",
                    " to inspect configured selections.",
                ))),
            RepositoryError::UnknownSelection { name } => {
                Self::new(super::config::unknown_selection(name.as_str()))
            }
            RepositoryError::InvalidEffectiveRoutes(
                gat_core::config::ConfigError::RouteConflict {
                    first_name,
                    second_name,
                    ..
                },
            ) => Self::new(route_conflict_diagnostic(first_name, second_name)),
            RepositoryError::InvalidEffectiveRoutes(_) => Self::new(Diagnostic::new(
                    "The effective route configuration is invalid",
                )
                .with_hint(UserLine::run_hint(
                    "gat route list -o",
                    " to inspect the effective routes.",
                ))),
            RepositoryError::ConfigDirectoryCreate { scope, .. } => {
                let summary = scoped_summary(
                    "Could not create the directory for the ",
                    *scope,
                    " gat.yaml",
                );
                Self::new(config_diagnostic(&err, summary)
                        .with_hint("Check that the parent directory is writable."))
            }
            RepositoryError::ConfigSerialize { scope, .. } => {
                let summary = scoped_summary("Could not serialize the ", *scope, " gat.yaml");
                Self::new(Diagnostic::new(summary))
            }
            RepositoryError::ConfigWrite { scope, kind, .. } => {
                let summary = scoped_summary("Could not write the ", *scope, " gat.yaml");
                Self::new(filesystem_diagnostic(*kind, summary)
                        .with_hint("Check that the file is writable and the disk is not full."))
            }
        }
    }
}

fn config_diagnostic(error: &RepositoryError, summary: UserLine) -> Diagnostic {
    super::config::configuration_diagnostic(&error.config_failure_kind(), summary)
}

impl From<gat_engine::RepositoryAccessError> for Failure {
    fn from(err: gat_engine::RepositoryAccessError) -> Self {
        Self::new(repository_access_diagnostic(err.kind()))
    }
}

pub(super) fn repository_access_diagnostic(kind: RepositoryAccessFailureKind) -> Diagnostic {
    const LOCK_INACCESSIBLE: &str = "Could not access gat.lock";
    let kind = match kind {
        RepositoryAccessFailureKind::Filesystem(kind) => {
            return filesystem_diagnostic(kind, "Could not acquire the repository lock");
        }
        RepositoryAccessFailureKind::RepositoryLocked => LockFailureKind::RepositoryLocked,
        RepositoryAccessFailureKind::Lock(kind) => kind,
    };
    match kind {
        LockFailureKind::RepositoryLocked => {
            Diagnostic::new("Another Gat process is modifying this repository")
                .with_detail("It will release the lock automatically when it finishes or exits.")
        }
        LockFailureKind::Corrupt => Diagnostic::new("gat.lock is corrupted")
            .with_hint(crate::presentation::RESTORE_LOCK_HINT),
        LockFailureKind::Incompatible => Diagnostic::new("Unsupported gat.lock format")
            .with_hint("Upgrade Gat or restore gat.lock from a compatible version."),
        LockFailureKind::InvalidPath => Diagnostic::new("gat.lock contains an invalid path")
            .with_hint(super::lock::RESTORE_LOCK_ROW_HINT),
        LockFailureKind::UnsupportedFileType => {
            Diagnostic::new("gat.lock is not a regular file or directory").with_hint(
                "gat.lock must be a regular file or directory, not a symlink, FIFO, socket, \
                 or device.",
            )
        }
        LockFailureKind::ReshapeAcrossMounts => {
            Diagnostic::new("Cannot change the shard layout of gat.lock")
                .with_detail(
                    "This moves gat.lock into the .gat directory, which must be on the same \
                     filesystem and mount.",
                )
                .with_hint(UserLine::compose([
                    UserLine::authored("Move .gat to the filesystem of the repository, or set "),
                    UserLine::command("lock.shard_levels"),
                    UserLine::authored(" back to the current layout."),
                ]))
        }
        LockFailureKind::PermissionDenied => {
            filesystem_diagnostic(FilesystemFailureKind::PermissionDenied, LOCK_INACCESSIBLE)
        }
        LockFailureKind::StorageExhausted => {
            filesystem_diagnostic(FilesystemFailureKind::StorageExhausted, LOCK_INACCESSIBLE)
        }
        LockFailureKind::Unavailable => Diagnostic::new(LOCK_INACCESSIBLE),
        LockFailureKind::RepairRequired => Diagnostic::new(
            "gat.lock was modified while being read",
        )
        .with_hint(UserLine::compose([
            UserLine::authored("Run the command again; if this recurs, run "),
            UserLine::command("gat system repair lock"),
            UserLine::authored("."),
        ])),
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
        assert_eq!(diagnostic.summary(), "Not a Git repository");
        assert_eq!(
            diagnostic.detail().as_deref(),
            Some("No `.git` was found in the current directory or any parent directory.")
        );
        assert_eq!(
            diagnostic.hints(),
            ["Run this from inside a Git checkout, or `git init` first."]
        );
    }

    #[test]
    fn current_directory_failure_hides_the_os_message() {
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
        super::super::assert_sentinel_hidden(&failure, PARSER_SENTINEL);
    }

    /// Every document problem renders its own typed explanation, whichever
    /// workflow (direct repository access or snapshot acquisition) hit it.
    #[test]
    fn each_config_document_problem_has_specific_wording() {
        for (text, detail) in [
            (
                "remotes:\n  origin:\n    urll: s3://x\n",
                "Unknown key `remotes.origin.urll` at line 3, column 5.",
            ),
            (
                "remotes:\n  origin: {url: s3://a}\n  origin: {url: s3://b}\n",
                "Duplicate key `remotes.origin` at line 3, column 3.",
            ),
            (
                "routes:\n  models:\n    path: models\n    remoet: bulk\n",
                "Unknown key `routes.models.remoet` at line 4, column 5.",
            ),
            (
                "cache:\n  materialization_strategy: [teleport]\n",
                "Invalid value for `cache.materialization_strategy[0]` at line 2, column 30; \
                 expected one of reflink, hardlink, symlink, copy.",
            ),
            ("foo: 1\n", "Unknown key `foo` at line 1, column 1."),
            ("remotes: [\n", "Invalid YAML syntax at line 2, column 1."),
            (
                "sync:\n  auto_fetch: sometimes\n",
                "Invalid value for `sync.auto_fetch` at line 2, column 15; expected true or false.",
            ),
            (
                "routes:\n  models:\n    path: ../escape\n    remote: origin\n",
                "Invalid value for `routes.models.path` at line 3, column 11; expected a relative path.",
            ),
            (
                "version: 7\n",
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
    fn repo_lock_failure_uses_semantic_diagnostics() {
        const SENTINEL: &str = "sentinel-private-gat-lock-shard";
        let err = RepositoryAccessError::for_test(
            RepositoryAccessFailureKind::Lock(LockFailureKind::PermissionDenied),
            std::io::Error::other(SENTINEL),
        );

        let failure = Failure::from(err);
        assert_eq!(failure.diagnostic().summary(), "Could not access gat.lock");
        let rendered = format!(
            "{}{}{:?}",
            failure.diagnostic().summary(),
            failure.diagnostic().detail().unwrap_or_default(),
            failure.diagnostic().hints()
        );
        assert!(!rendered.contains(SENTINEL));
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
        let source = || gat_core::config::ConfigError::InvalidMountGlobPattern {
            name: SENTINEL.to_owned(),
            field: "include",
            pattern: SENTINEL.to_owned(),
            source: Box::new(gat_core::globs::GatGlobPattern::parse("[").unwrap_err()),
        };
        for error in [
            RepositoryError::InvalidEffectiveMounts(source()),
            RepositoryError::InvalidEffectiveRoutes(source()),
            RepositoryError::InvalidEffectiveSelections(source()),
        ] {
            let failure = Failure::from(error);
            assert!(
                failure
                    .diagnostic()
                    .summary()
                    .ends_with("configuration is invalid")
            );
            assert!(!failure.diagnostic().hints().is_empty());
            super::super::assert_sentinel_hidden(&failure, SENTINEL);
        }
    }

    #[test]
    fn repository_and_snapshot_preserve_config_io_and_version_failures() {
        for (kind, cause) in [
            (
                std::io::ErrorKind::PermissionDenied,
                Some("Permission denied."),
            ),
            (std::io::ErrorKind::Other, None),
        ] {
            for snapshot in [false, true] {
                let error = RepositoryError::ConfigLoad {
                    scope: ConfigScope::Project,
                    source: Box::new(gat_io::ConfigError::Unreadable {
                        path: "repo/gat.yaml".into(),
                        source: std::io::Error::new(kind, "SENTINEL_OS"),
                    }),
                };
                let failure: Failure = if snapshot {
                    gat_engine::RepoSnapshotError::from(error).into()
                } else {
                    error.into()
                };
                assert_eq!(failure.diagnostic().detail().as_deref(), cause);
                assert!(!format!("{:?}", failure.diagnostic()).contains("SENTINEL"));
            }
        }
        for snapshot in [false, true] {
            let error = RepositoryError::ConfigLoad {
                scope: ConfigScope::Local,
                source: Box::new(gat_io::ConfigError::Invalid {
                    path: "repo/.gat/gat.yaml".into(),
                    problem: gat_core::config::ConfigDocumentProblem::UnsupportedVersion {
                        found: 99,
                        expected: 1,
                    },
                    location: None,
                    source: None,
                }),
            };
            let failure: Failure = if snapshot {
                gat_engine::RepoSnapshotError::from(error).into()
            } else {
                error.into()
            };
            assert_eq!(
                failure.diagnostic().summary(),
                "Could not load the local gat.yaml"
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
        assert_eq!(
            failure.diagnostic().summary(),
            "Gat could not determine the current directory"
        );
        let failure: Failure = RepositoryError::ConfigDirectoryCreate {
            scope: ConfigScope::Global,
            source: gat_io::ConfigWriteError::Write(gat_io::AtomicError::DirectoryUnavailable {
                path: "SENTINEL".into(),
                source: std::io::Error::new(std::io::ErrorKind::StorageFull, "SENTINEL"),
            }),
        }
        .into();
        assert_eq!(
            failure.diagnostic().summary(),
            "Could not create the directory for the global gat.yaml"
        );
        assert!(!format!("{:?}", failure.diagnostic()).contains("SENTINEL"));
    }
}
