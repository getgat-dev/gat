//! `file://` remote URLs, parsed without filesystem access.

use super::{FileRemote, InvalidFileRemoteReason, RemoteError};
use crate::directory_sync::DirectorySync;
use std::path::PathBuf;

/// The root directory is an explicit `root` option if given, otherwise the
/// URL path. `root` and `dir_sync` are the only options.
pub(super) fn parse(url: &str) -> Result<FileRemote, RemoteError> {
    parse_url(url).map_err(|reason| RemoteError::InvalidFileRemote { reason })
}

fn parse_url(url: &str) -> Result<FileRemote, InvalidFileRemoteReason> {
    // With two slashes the first path segment is a host, which gat would
    // otherwise have to ignore.
    if !url.starts_with("file:///") {
        return Err(InvalidFileRemoteReason::MissingAbsolutePath);
    }
    let url = url::Url::parse(url).map_err(|_| InvalidFileRemoteReason::MissingAbsolutePath)?;
    let mut directory_sync = None;
    let mut root = None;
    for (key, value) in url.query_pairs() {
        match key.as_ref() {
            "dir_sync" if directory_sync.is_some() => {
                return Err(InvalidFileRemoteReason::RepeatedDirectorySync);
            }
            "dir_sync" => {
                directory_sync = Some(match value.as_ref() {
                    "required" => DirectorySync::Required,
                    "disabled" => DirectorySync::Disabled,
                    _ => return Err(InvalidFileRemoteReason::InvalidDirectorySync),
                });
            }
            // As for network backends, the last value wins.
            "root" => root = Some(PathBuf::from(value.as_ref())),
            _ => return Err(InvalidFileRemoteReason::UnsupportedOption),
        }
    }
    let root = match root {
        Some(root) if root.is_absolute() => root,
        Some(_) => return Err(InvalidFileRemoteReason::RelativeRoot),
        // The filesystem root is never intended as object storage.
        None if url.path() == "/" => return Err(InvalidFileRemoteReason::MissingAbsolutePath),
        // Fails only on Windows, for a path without a drive letter.
        None => url
            .to_file_path()
            .map_err(|()| InvalidFileRemoteReason::InvalidDrivePath)?,
    };
    Ok(FileRemote {
        root: root.into(),
        directory_sync: directory_sync.unwrap_or(DirectorySync::Required),
    })
}

#[cfg(test)]
mod tests {
    // hygiene-ok: parser-only fixtures; no path in this module is opened.
    use super::*;
    use std::path::Path;

    /// `path` below an absolute base valid on this platform.
    fn absolute(path: &str) -> String {
        if cfg!(windows) {
            format!("C:/srv/{path}")
        } else {
            format!("/srv/{path}")
        }
    }

    fn url(path: &str) -> String {
        format!("file:///{}", absolute(path).trim_start_matches('/'))
    }

    #[test]
    fn url_paths_are_percent_decoded_once_and_exclude_query_and_fragment() {
        for (path, expected) in [
            ("gat", "gat"),
            ("a%20b+c%23d", "a b+c#d"),
            ("100%2525", "100%25"),
            ("gat#fragment", "gat"),
        ] {
            let remote = parse_url(&url(path)).unwrap();
            assert_eq!(&*remote.root, Path::new(&absolute(expected)), "{path}");
        }
    }

    #[test]
    fn dir_sync_selects_the_directory_policy() {
        for (query, expected) in [
            ("", DirectorySync::Required),
            ("?dir_sync=required", DirectorySync::Required),
            ("?dir_sync=disabled", DirectorySync::Disabled),
        ] {
            let remote = parse_url(&(url("gat") + query)).unwrap();
            assert_eq!(remote.directory_sync, expected);
            assert_eq!(&*remote.root, Path::new(&absolute("gat")));
        }
    }

    #[test]
    fn the_last_explicit_root_replaces_the_url_path() {
        let mut url = url::Url::parse(&url("ignored")).unwrap();
        url.query_pairs_mut()
            .append_pair("root", &absolute("first"))
            .append_pair("root", &absolute("a b+c#d"))
            .append_pair("dir_sync", "disabled");
        let remote = parse_url(url.as_str()).unwrap();
        assert_eq!(&*remote.root, Path::new(&absolute("a b+c#d")));
        assert_eq!(remote.directory_sync, DirectorySync::Disabled);
    }

    #[test]
    fn invalid_file_urls_name_the_violated_rule() {
        use InvalidFileRemoteReason as Reason;
        for (invalid, expected) in [
            ("file://remote".to_owned(), Reason::MissingAbsolutePath),
            ("file:relative".to_owned(), Reason::MissingAbsolutePath),
            ("file:///".to_owned(), Reason::MissingAbsolutePath),
            (
                "file:///?dir_sync=disabled".to_owned(),
                Reason::MissingAbsolutePath,
            ),
            ("file:///?root=relative".to_owned(), Reason::RelativeRoot),
            ("file:///?root=".to_owned(), Reason::RelativeRoot),
            (
                url("gat?dir_sync=disabled&dir_sync=disabled"),
                Reason::RepeatedDirectorySync,
            ),
            (url("gat?dir_sync=maybe"), Reason::InvalidDirectorySync),
            (
                url("gat?dir_sync=best-effort"),
                Reason::InvalidDirectorySync,
            ),
            (url("gat?dir_sync=Disabled"), Reason::InvalidDirectorySync),
            (url("gat?dir_sync="), Reason::InvalidDirectorySync),
            (url("gat?atomic_write_dir=x"), Reason::UnsupportedOption),
        ] {
            let Err(reason) = parse_url(&invalid) else {
                panic!("accepted {invalid}");
            };
            assert_eq!(reason, expected, "{invalid}");
        }
    }

    #[cfg(windows)]
    #[test]
    fn a_path_without_a_drive_is_rejected_on_windows() {
        assert!(matches!(
            parse_url("file:///srv/gat"),
            Err(InvalidFileRemoteReason::InvalidDrivePath)
        ));
    }
}
