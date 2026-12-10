//! Directory metadata durability, independently of mandatory file-content sync.

use std::{io, path::Path};

/// Opens `path` as a directory and syncs its metadata, so that entries
/// created or renamed in it survive a crash or power loss.
///
/// # Errors
///
/// Returns any error opening `path` as a directory, or a sync failure other
/// than the filesystem not implementing directory sync (`EINVAL`/
/// unsupported). Always succeeds on platforms without directory sync.
pub(crate) fn sync_directory(path: &Path) -> io::Result<()> {
    tolerate_unsupported(sync_opened(&open_directory(path)?))
}

/// How a failed directory sync is treated. File remotes select it with their
/// `dir_sync` URL option. Both modes tolerate filesystems that do not
/// implement directory sync, and opening the directory must succeed in both.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum DirectorySync {
    /// A failed sync fails the write.
    Required,
    /// A failed sync is ignored: published entries may be lost on a crash or
    /// power loss.
    BestEffort,
}

impl DirectorySync {
    /// [`sync_directory`] under this mode.
    ///
    /// # Errors
    ///
    /// Returns any error opening `path` as a directory, and in
    /// [`Self::Required`] mode any error [`sync_directory`] returns.
    pub(crate) fn sync(self, path: &Path) -> io::Result<()> {
        self.apply(sync_opened(&open_directory(path)?))
    }

    /// Applies this mode to the result of syncing an opened directory.
    pub(crate) fn apply(self, synced: io::Result<()>) -> io::Result<()> {
        match self {
            Self::Required => tolerate_unsupported(synced),
            Self::BestEffort => Ok(()),
        }
    }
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
    fn required_propagates_and_best_effort_ignores_sync_failures() {
        for kind in UNSUPPORTED {
            DirectorySync::Required.apply(Err(kind.into())).unwrap();
            DirectorySync::BestEffort.apply(Err(kind.into())).unwrap();
        }
        for kind in FAILURES {
            assert_eq!(
                DirectorySync::Required
                    .apply(Err(kind.into()))
                    .unwrap_err()
                    .kind(),
                kind
            );
            DirectorySync::BestEffort.apply(Err(kind.into())).unwrap();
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
    fn every_entry_point_rejects_missing_paths_and_regular_files() {
        let root = tempfile::tempdir().unwrap();
        let file = root.path().join("file");
        std::fs::write(&file, b"data").unwrap();
        let missing = root.path().join("missing");
        let entry_points: [fn(&Path) -> io::Result<()>; 3] = [
            sync_directory,
            |path| DirectorySync::Required.sync(path),
            |path| DirectorySync::BestEffort.sync(path),
        ];
        for sync in entry_points {
            assert_eq!(sync(&missing).unwrap_err().kind(), io::ErrorKind::NotFound);
            assert_eq!(
                sync(&file).unwrap_err().kind(),
                io::ErrorKind::NotADirectory
            );
            sync(root.path()).unwrap();
        }
    }
}
