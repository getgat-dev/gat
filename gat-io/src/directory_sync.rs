//! Directory metadata durability, independently of mandatory file-content sync.
//! [`DirectorySync::sync`] is the crate's only way to sync a directory.

use std::{io, path::Path};

/// Whether directory metadata is synced. File remotes select it with their
/// `dir_sync` URL option; file contents are synced in both modes.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum DirectorySync {
    /// Directories are synced with [`sync_directory`]; a failure fails the
    /// write.
    Required,
    /// Directories are neither opened nor synced: entries created or renamed
    /// shortly before a crash or power loss may be lost.
    Disabled,
}

impl DirectorySync {
    /// Syncs `path` under this mode with [`sync_directory`].
    ///
    /// # Errors
    ///
    /// In [`Self::Required`] mode, any error of [`sync_directory`].
    pub(crate) fn sync(self, path: &Path) -> io::Result<()> {
        self.sync_with(path, sync_directory)
    }

    /// Runs `sync` on `path` in [`Self::Required`] mode and does nothing in
    /// [`Self::Disabled`] mode. `sync` is the directory-sync operation, which
    /// tests replace to inject failures.
    fn sync_with(self, path: &Path, sync: impl FnOnce(&Path) -> io::Result<()>) -> io::Result<()> {
        match self {
            Self::Required => sync(path),
            Self::Disabled => Ok(()),
        }
    }
}

/// Opens `path` as a directory and syncs its metadata, so that entries
/// created or renamed in it survive a crash or power loss. Treats filesystems
/// that do not implement directory sync as synced, and always succeeds on
/// platforms without directory sync.
///
/// # Errors
///
/// Returns any error opening `path` as a directory, and any sync failure
/// other than the filesystem not implementing directory sync
/// (`EINVAL`/unsupported).
fn sync_directory(path: &Path) -> io::Result<()> {
    tolerate_unsupported(sync_opened(&open_directory(path)?))
}

#[cfg(unix)]
type Directory = std::fs::File;

/// Directory sync is unsupported here, so there is nothing to open.
#[cfg(not(unix))]
type Directory = ();

#[cfg(unix)]
fn open_directory(path: &Path) -> io::Result<Directory> {
    use std::os::unix::fs::OpenOptionsExt;
    std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY)
        .open(path)
}

#[cfg(not(unix))]
#[allow(
    clippy::unnecessary_wraps,
    reason = "Directory sync is unsupported here; callers share one cross-platform API"
)]
const fn open_directory(_path: &Path) -> io::Result<Directory> {
    Ok(())
}

#[cfg(unix)]
fn sync_opened(directory: &Directory) -> io::Result<()> {
    directory.sync_all()
}

#[cfg(not(unix))]
#[allow(
    clippy::unnecessary_wraps,
    reason = "Directory sync is unsupported here; callers share one cross-platform API"
)]
const fn sync_opened(_directory: &Directory) -> io::Result<()> {
    Ok(())
}

/// Treats a filesystem that does not implement directory sync as synced.
fn tolerate_unsupported(synced: io::Result<()>) -> io::Result<()> {
    match synced {
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::InvalidInput | io::ErrorKind::Unsupported
            ) =>
        {
            Ok(())
        }
        result => result,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const UNSUPPORTED: [io::ErrorKind; 2] =
        [io::ErrorKind::InvalidInput, io::ErrorKind::Unsupported];
    const FAILURES: [io::ErrorKind; 4] = [
        io::ErrorKind::PermissionDenied,
        io::ErrorKind::StorageFull,
        io::ErrorKind::NotFound,
        io::ErrorKind::Other,
    ];

    #[test]
    fn only_unsupported_sync_is_tolerated() {
        for kind in UNSUPPORTED {
            tolerate_unsupported(Err(kind.into())).unwrap();
        }
        for kind in FAILURES {
            assert_eq!(
                tolerate_unsupported(Err(kind.into())).unwrap_err().kind(),
                kind
            );
        }
    }

    #[test]
    fn required_propagates_sync_failures_and_disabled_never_syncs() {
        for kind in FAILURES {
            let error = DirectorySync::Required
                .sync_with(Path::new("dir"), |path| {
                    assert_eq!(path, Path::new("dir"));
                    Err(kind.into())
                })
                .unwrap_err();
            assert_eq!(error.kind(), kind);
            DirectorySync::Disabled
                .sync_with(Path::new("dir"), |_| panic!("disabled mode must not sync"))
                .unwrap();
        }
    }

    #[cfg(unix)]
    #[test]
    fn io_errors_retain_the_original_errno() {
        let error = tolerate_unsupported(Err(io::Error::from_raw_os_error(5))).unwrap_err();
        assert_eq!(error.raw_os_error(), Some(5)); // EIO on Unix
    }

    #[cfg(unix)]
    #[test]
    fn required_rejects_missing_paths_and_regular_files_and_disabled_opens_nothing() {
        let root = tempfile::tempdir().unwrap();
        let file = root.path().join("file");
        std::fs::write(&file, b"data").unwrap();
        let missing = root.path().join("missing");
        assert_eq!(
            DirectorySync::Required.sync(&missing).unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
        assert_eq!(
            DirectorySync::Required.sync(&file).unwrap_err().kind(),
            io::ErrorKind::NotADirectory
        );
        DirectorySync::Required.sync(root.path()).unwrap();
        for path in [missing.as_path(), file.as_path(), root.path()] {
            DirectorySync::Disabled.sync(path).unwrap();
        }
    }
}
