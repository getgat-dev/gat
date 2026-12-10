//! Directory metadata durability, independently of mandatory file-content sync.

use std::{
    io,
    path::{Path, PathBuf},
    sync::{Arc, OnceLock},
};

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DirectorySyncWarning {
    pub directory: PathBuf,
    pub errno: Option<i32>,
}

/// Workers share the first failure for a warn-mode remote. Strict mode is allocation-free.
#[derive(Clone, Default)]
pub(crate) struct DirectorySyncPolicy {
    first_warning: Option<Arc<OnceLock<DirectorySyncWarning>>>,
}

impl DirectorySyncPolicy {
    pub(crate) fn new(warn: bool) -> Self {
        Self {
            first_warning: warn.then(Arc::default),
        }
    }

    pub(crate) fn warning(&self) -> Option<&DirectorySyncWarning> {
        self.first_warning.as_ref()?.get()
    }

    #[cfg(unix)]
    pub(crate) fn sync(&self, path: &Path) -> io::Result<()> {
        use std::os::unix::fs::OpenOptionsExt;
        let directory = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY)
            .open(path)?;
        directory
            .sync_all()
            .or_else(|error| self.handle_error(path, error))
    }

    #[cfg(not(unix))]
    #[allow(
        clippy::unused_self,
        clippy::unnecessary_wraps,
        reason = "Directory sync is unsupported here; callers share one cross-platform API"
    )]
    pub(crate) fn sync(&self, _path: &Path) -> io::Result<()> {
        Ok(())
    }

    // Only the fsync syscall reaches this policy. Directory open failures
    // always reach the caller, even when the OS returns the same errno.
    #[cfg(any(unix, test))]
    pub(crate) fn handle_error(&self, path: &Path, error: io::Error) -> io::Result<()> {
        if matches!(
            error.kind(),
            io::ErrorKind::InvalidInput | io::ErrorKind::Unsupported
        ) {
            return Ok(());
        }
        let Some(first) = &self.first_warning else {
            return Err(error);
        };
        first.get_or_init(|| DirectorySyncWarning {
            directory: path.to_owned(),
            errno: error.raw_os_error(),
        });
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_unsupported_sync_is_tolerated() {
        let strict = DirectorySyncPolicy::default();
        let path = Path::new("dir");
        for kind in [io::ErrorKind::InvalidInput, io::ErrorKind::Unsupported] {
            strict.handle_error(path, kind.into()).unwrap();
        }
        for kind in [
            io::ErrorKind::PermissionDenied,
            io::ErrorKind::StorageFull,
            io::ErrorKind::NotFound,
            io::ErrorKind::Other,
        ] {
            assert_eq!(
                strict.handle_error(path, kind.into()).unwrap_err().kind(),
                kind
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn io_errors_retain_the_original_errno() {
        let error = DirectorySyncPolicy::default()
            .handle_error(Path::new("dir"), io::Error::from_raw_os_error(5))
            .unwrap_err();
        assert_eq!(error.raw_os_error(), Some(5)); // EIO on Unix
    }

    #[cfg(unix)]
    #[test]
    fn rejects_missing_paths_and_regular_files() {
        let root = tempfile::tempdir().unwrap();
        let policy = DirectorySyncPolicy::new(true);
        assert_eq!(
            policy
                .sync(&root.path().join("missing"))
                .unwrap_err()
                .kind(),
            io::ErrorKind::NotFound
        );
        let file = root.path().join("file");
        std::fs::write(&file, b"data").unwrap();
        assert_eq!(
            policy.sync(&file).unwrap_err().kind(),
            io::ErrorKind::NotADirectory
        );
        assert!(policy.warning().is_none());
        assert!(policy.sync(root.path()).is_ok());
    }
}
