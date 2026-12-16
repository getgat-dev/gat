//! `Failure` mapping for `gat_command::InitError`.

use super::super::super::{Diagnostic, ErrorCode, Failure};
use crate::presentation::UserLine;
use gat_command::InitError;
use gat_engine::InitializationErrorKind;

impl From<InitError> for Failure {
    fn from(err: InitError) -> Self {
        let source = match err {
            InitError::Repository(source) => return (*source).into(),
            InitError::Engine(ref source) => source,
        };
        match source.kind() {
            InitializationErrorKind::OpenRepository { path } => Self::with_source(
                Diagnostic::new(
                    filesystem_or(source, ErrorCode::RepositoryUnavailable),
                    "Could not open the git repository",
                )
                .with_subject(UserLine::path(path)),
                err,
            ),
            InitializationErrorKind::NonUtf8Hook { path } => Self::expected(
                Diagnostic::new(
                    ErrorCode::GitOperationFailed,
                    "An existing git hook is not valid UTF-8",
                )
                .with_subject(UserLine::path(path))
                .with_hint(
                    "gat only supports text-based managed-block editing; convert or remove it \
                     manually.",
                ),
            ),
            InitializationErrorKind::GitConfigLocked => Self::with_source(
                Diagnostic::new(
                    ErrorCode::Conflict,
                    "Git's configuration lock is already present",
                )
                .with_hint(
                    "Wait for any Git process updating configuration to finish. If the lock \
                     remains, confirm that no process owns it before removing the stale lock.",
                ),
                err,
            ),
            InitializationErrorKind::GitConfig => Self::with_source(
                Diagnostic::new(
                    filesystem_or(source, ErrorCode::GitOperationFailed),
                    "Could not access the git repository's configuration",
                ),
                err,
            ),
            InitializationErrorKind::Read => Self::with_source(
                Diagnostic::new(
                    filesystem_or(source, ErrorCode::FilesystemUnavailable),
                    "Could not read Git integration files",
                ),
                err,
            ),
            InitializationErrorKind::Write => Self::with_source(
                Diagnostic::new(
                    filesystem_or(source, ErrorCode::FilesystemUnavailable),
                    "Could not update Git integration files",
                ),
                err,
            ),
            InitializationErrorKind::ConfigScaffold => Self::with_source(
                Diagnostic::new(
                    filesystem_or(source, ErrorCode::FilesystemUnavailable),
                    "Could not create gat.yaml",
                ),
                err,
            ),
            InitializationErrorKind::GatIgnoreScaffold => Self::with_source(
                Diagnostic::new(
                    filesystem_or(source, ErrorCode::FilesystemUnavailable),
                    "Could not create .gatignore",
                ),
                err,
            ),
        }
    }
}

/// The specific filesystem classification when there is one, else `fallback`.
/// `Unavailable` is deliberately treated like no classification at all: it is
/// the generic catch-all, so the stage's own `fallback` code says more.
fn filesystem_or(error: &gat_engine::InitializationError, fallback: ErrorCode) -> ErrorCode {
    match error.filesystem_failure() {
        Some(gat_engine::FilesystemFailureKind::Unavailable) | None => fallback,
        Some(kind) => super::super::filesystem_code(kind),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gat_engine::InitializationError;

    #[test]
    fn git_config_parser_source_is_retained_but_not_rendered() {
        const SENTINEL: &str = "SENTINEL_PRIVATE_GIT_CONFIG";
        let tmp = test_support::git_repo_with_initial_commit();
        let layout = gat_io::RepositoryLayout::at(tmp.path().to_path_buf());
        let integration = gat_io::GitIntegration::open(&layout).unwrap();
        std::fs::write(tmp.path().join(".git/config"), format!("[{SENTINEL}\n")).unwrap();
        let error = integration.install_merge_driver().unwrap_err();
        let failure: Failure = InitError::Engine(error.into()).into();
        assert_eq!(failure.diagnostic().code(), ErrorCode::GitOperationFailed);
        assert!(!format!("{:?}", failure.diagnostic()).contains(SENTINEL));
        assert!(failure.technical_source().is_some());
    }

    #[test]
    fn scaffold_failure_preserves_os_category_without_rendering_sources() {
        for (kind, code) in [
            (
                std::io::ErrorKind::PermissionDenied,
                ErrorCode::PermissionDenied,
            ),
            (std::io::ErrorKind::StorageFull, ErrorCode::StorageExhausted),
            (std::io::ErrorKind::Other, ErrorCode::FilesystemUnavailable),
        ] {
            let error = InitializationError::from(gat_io::ConfigWriteError::Write(
                gat_io::AtomicError::WriteFailed {
                    path: "SENTINEL_PRIVATE_PATH".into(),
                    source: std::io::Error::new(kind, "SENTINEL_OS_MESSAGE"),
                },
            ));
            let failure: Failure = InitError::Engine(error).into();
            assert_eq!(failure.diagnostic().code(), code);
            assert!(!format!("{:?}", failure.diagnostic()).contains("SENTINEL"));
            assert!(failure.technical_source().is_some());
        }
    }

    #[test]
    fn existing_git_config_lock_is_a_conflict_and_is_not_deleted() {
        let tmp = test_support::git_repo_with_initial_commit();
        let lock = tmp.path().join(".git/config.lock");
        std::fs::write(&lock, b"owned by another process").unwrap();
        let repo = ::test_support::repository(tmp.path());
        let error = repo
            .initialization()
            .unwrap()
            .install_merge_driver()
            .unwrap_err();
        let failure: Failure = InitError::Engine(error).into();
        assert_eq!(failure.diagnostic().code(), ErrorCode::Conflict);
        assert_eq!(std::fs::read(&lock).unwrap(), b"owned by another process");
        assert!(
            !failure
                .diagnostic()
                .hints()
                .join(" ")
                .contains("automatically")
        );
    }

    #[test]
    fn missing_repository_keeps_its_repository_classification() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = ::test_support::repository(&tmp.path().join("missing"));
        let Err(error) = repo.initialization() else {
            panic!("missing repository unexpectedly opened");
        };
        let failure: Failure = InitError::Engine(error).into();
        assert_eq!(
            failure.diagnostic().code(),
            ErrorCode::RepositoryUnavailable
        );
    }

    /// Unix only: Windows reports opening the directory that replaces the
    /// config file as access denied, a permission failure.
    #[test]
    #[cfg(unix)]
    fn unavailable_git_config_access_keeps_the_git_operation_code() {
        let tmp = test_support::git_repo_with_initial_commit();
        let config = tmp.path().join(".git/config");
        let layout = gat_io::RepositoryLayout::at(tmp.path().to_path_buf());
        let integration = gat_io::GitIntegration::open(&layout).unwrap();
        std::fs::remove_file(&config).unwrap();
        std::fs::create_dir(&config).unwrap();
        let error = InitializationError::from(integration.install_merge_driver().unwrap_err());
        assert!(matches!(
            error.kind(),
            gat_engine::InitializationErrorKind::GitConfig
        ));
        assert_eq!(
            error.filesystem_failure(),
            Some(gat_engine::FilesystemFailureKind::Unavailable)
        );
        let failure: Failure = InitError::Engine(error).into();
        assert_eq!(failure.diagnostic().code(), ErrorCode::GitOperationFailed);
    }

    #[cfg(unix)]
    #[test]
    fn denied_git_config_access_is_a_permission_failure() {
        use std::os::unix::fs::PermissionsExt;
        if !test_support_git::permission_denial_is_enforced() {
            return;
        }
        let tmp = test_support::git_repo_with_initial_commit();
        let git_dir = tmp.path().join(".git");
        let layout = gat_io::RepositoryLayout::at(tmp.path().to_path_buf());
        let integration = gat_io::GitIntegration::open(&layout).unwrap();
        let mode = |mode| {
            std::fs::set_permissions(&git_dir, std::fs::Permissions::from_mode(mode)).unwrap();
        };
        mode(0o555);
        let result = integration.install_merge_driver();
        mode(0o755);
        let error = InitializationError::from(result.unwrap_err());
        assert!(matches!(
            error.kind(),
            gat_engine::InitializationErrorKind::GitConfig
        ));
        let failure: Failure = InitError::Engine(error).into();
        assert_eq!(failure.diagnostic().code(), ErrorCode::PermissionDenied);
    }

    #[test]
    fn hook_write_failure_is_a_filesystem_failure() {
        let tmp = test_support::git_repo_with_initial_commit();
        let layout = gat_io::RepositoryLayout::at(tmp.path().to_path_buf());
        let integration = gat_io::GitIntegration::open(&layout).unwrap();
        let name = gat_core::git::ManagedHook::PostCheckout;
        let path = tmp.path().join(".git/hooks").join(name.as_str());
        std::fs::create_dir_all(&path).unwrap();
        let source = integration.write_hook(name, "payload").unwrap_err();
        assert_eq!(source.kind(), gat_io::GitIntegrationErrorKind::Write);
        let failure: Failure = InitError::Engine(source.into()).into();
        // Windows reports writing over a directory as access denied.
        let expected = if cfg!(windows) {
            ErrorCode::PermissionDenied
        } else {
            ErrorCode::FilesystemUnavailable
        };
        assert_eq!(failure.diagnostic().code(), expected);
    }
}
