//! Confinement of repository-relative paths to the working tree.

use gat_core::lexical_path::GatPath;
use std::path::{Path, PathBuf};

#[derive(Debug, thiserror::Error)]
pub enum WorktreePathError {
    #[error("path `{path}` cannot be materialized on this host")]
    NotMaterializable { path: String },
    #[error(
        "path `{path}` traverses symlinked ancestor `{}`; refusing to {verb} outside the repository", ancestor.display()
    )]
    SymlinkAncestor {
        path: String,
        ancestor: PathBuf,
        verb: &'static str,
    },
    #[error("`{path}` is inside a nested Git repository")]
    NestedRepository { path: String },
    #[error("`{path}` is gat/git infrastructure and can never be tracked")]
    ForbiddenInfrastructurePath { path: String },
    #[error("`{path}` is a symlink; gat does not track symlinks")]
    UnsupportedLeafSymlink { path: String },
    /// Names the path inside the repository, never its place on this host.
    #[error("{operation} `{path}` failed")]
    Io {
        operation: &'static str,
        path: GatPath,
        #[source]
        source: std::io::Error,
    },
}

pub(super) type PathResult<T> = std::result::Result<T, WorktreePathError>;

pub(super) fn resolve_worktree_path(root: &Path, rel: &GatPath) -> PathResult<PathBuf> {
    // A lock or materialized row may predate the checks at selector entry.
    reject_infrastructure_path(rel.as_str())?;
    // GatPath has already excluded absolute paths, parent traversal and
    // noncanonical separators. Only Windows adds native drive-prefix syntax.
    if cfg!(windows)
        && Path::new(rel.as_str())
            .components()
            .any(|component| !matches!(component, std::path::Component::Normal(_)))
    {
        return Err(WorktreePathError::NotMaterializable {
            path: rel.to_string(),
        });
    }
    Ok(root.join(rel.as_str()))
}

pub(super) fn ensure_no_symlink_ancestors(root: &Path, path: &GatPath) -> PathResult<()> {
    check_ancestors(root, path, Access::Mutate).map(|_| ())
}

/// What the confinement walk observed between the repository root and a leaf.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Ancestry {
    /// Every ancestor exists and is a directory.
    Directories,
    /// Every existing ancestor is a directory and the rest are missing, so
    /// they can be created.
    Missing(PathBuf),
    /// An ancestor is a non-directory, so nothing can exist at the leaf.
    Obstructed(PathBuf),
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Access {
    Read,
    Mutate,
    /// Explicit add selectors must stop at nested repository boundaries.
    Select,
}

/// Reject `path` when a directory between `root` (exclusive) and the leaf
/// (exclusive) is a symlink. The root itself is where the repository lives,
/// however it was reached; the leaf is classified by each caller. The walk
/// stops at the first missing or non-directory ancestor, beneath which
/// nothing can exist.
pub(super) fn check_ancestors(root: &Path, path: &GatPath, access: Access) -> PathResult<Ancestry> {
    let mut ancestors = Path::new(path.as_str()).components();
    ancestors.next_back();
    let mut ancestor = root.to_path_buf();
    for component in ancestors {
        ancestor.push(component);
        match entry_kind(&ancestor, path)? {
            EntryKind::Missing => return Ok(Ancestry::Missing(ancestor)),
            EntryKind::File | EntryKind::Other => return Ok(Ancestry::Obstructed(ancestor)),
            EntryKind::Symlink => {
                return Err(WorktreePathError::SymlinkAncestor {
                    path: path.to_string(),
                    ancestor,
                    verb: match access {
                        Access::Read | Access::Select => "read",
                        Access::Mutate => "mutate",
                    },
                });
            }
            EntryKind::Directory => {}
        }
        if access == Access::Select {
            ancestor.push(".git");
            if entry_kind(&ancestor, path)? != EntryKind::Missing {
                return Err(WorktreePathError::NestedRepository {
                    path: path.to_string(),
                });
            }
            ancestor.pop();
        }
    }
    Ok(Ancestry::Directories)
}

pub(super) fn confine_mutation(root: &Path, path: &GatPath) -> PathResult<PathBuf> {
    let dest = resolve_worktree_path(root, path)?;
    ensure_no_symlink_ancestors(root, path)?;
    Ok(dest)
}

pub(super) fn confine_read(root: &Path, path: &GatPath) -> PathResult<PathBuf> {
    let dest = resolve_worktree_path(root, path)?;
    check_ancestors(root, path, Access::Read)?;
    Ok(dest)
}

pub(crate) fn is_infrastructure_path(rel: &str) -> bool {
    // A lock created on a case-sensitive filesystem must also be safe
    // to materialize on a case-insensitive one.
    let mut components = rel.split('/');
    let root = components.next().unwrap_or_default();
    crate::repository_layout::RESERVED_ROOT_NAMES
        .iter()
        .any(|name| root.eq_ignore_ascii_case(name))
        || components.any(|name| name.eq_ignore_ascii_case(".git"))
}

pub(super) fn reject_infrastructure_path(rel: &str) -> PathResult<()> {
    if is_infrastructure_path(rel) {
        return Err(WorktreePathError::ForbiddenInfrastructurePath {
            path: rel.to_string(),
        });
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EntryKind {
    Missing,
    File,
    Directory,
    Symlink,
    Other,
}

pub(super) fn inspect_literal_read_path(root: &Path, path: &GatPath) -> PathResult<EntryKind> {
    let full = resolve_worktree_path(root, path)?;
    if check_ancestors(root, path, Access::Select)? != Ancestry::Directories {
        return Ok(EntryKind::Missing);
    }
    entry_kind(&full, path)
}

/// Inspect the entry itself, including dangling symlinks. `path` names the
/// entry, or the one below it, in an error.
pub(super) fn entry_kind(full: &Path, path: &GatPath) -> PathResult<EntryKind> {
    match std::fs::symlink_metadata(full) {
        Ok(meta) if meta.is_symlink() => Ok(EntryKind::Symlink),
        Ok(meta) if meta.is_file() => Ok(EntryKind::File),
        Ok(meta) if meta.is_dir() => Ok(EntryKind::Directory),
        Ok(_) => Ok(EntryKind::Other),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(EntryKind::Missing),
        Err(source) => Err(WorktreePathError::Io {
            operation: "reading",
            path: path.clone(),
            source,
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::super::WorktreeClient;
    use super::super::test_fixture::path;
    use super::*;

    #[test]
    #[cfg(any(unix, windows))]
    fn mutation_validation_reports_the_first_invalid_path_in_input_order() {
        let temp = tempfile::tempdir().unwrap();
        let worktree = WorktreeClient::new(temp.path());
        #[cfg(windows)]
        let invalid = ["Z:/child/leaf", "A:/child/leaf"];
        #[cfg(unix)]
        let invalid = {
            for link in ["a", "z"] {
                std::os::unix::fs::symlink("missing", temp.path().join(link)).unwrap();
            }
            ["z/child/leaf", "a/child/leaf"]
        };

        worktree.validate_mutations(&[]).unwrap();
        for count in [16, 8192] {
            let mut paths: Vec<_> = (0..count).map(|i| path(&format!("file-{i}"))).collect();
            worktree.validate_mutations(&paths).unwrap();
            for [first, second] in [invalid, [invalid[1], invalid[0]]] {
                paths[count / 2 + 1] = path(first);
                paths[count - 1] = path(second);
                let error = worktree.validate_mutations(&paths).unwrap_err();
                #[cfg(windows)]
                assert!(
                    matches!(error, WorktreePathError::NotMaterializable { path } if path == first)
                );
                #[cfg(unix)]
                assert!(
                    matches!(error, WorktreePathError::SymlinkAncestor { path, .. } if path == first)
                );
            }
        }
    }

    #[test]
    fn resolves_normal_relative_path() {
        assert_eq!(
            resolve_worktree_path(Path::new("/repo"), &path("data/file.bin")).unwrap(),
            PathBuf::from("/repo/data/file.bin")
        );
    }

    #[cfg(unix)]
    #[test]
    fn selector_stops_at_a_nested_repository_before_inspecting_its_symlinks() {
        let root = tempfile::tempdir().unwrap();
        let nested = root.path().join("vendor");
        std::fs::create_dir(&nested).unwrap();
        std::fs::write(nested.join(".git"), "gitdir: ../modules/vendor").unwrap();
        std::os::unix::fs::symlink("..", nested.join("link")).unwrap();
        let client = WorktreeClient::new(root.path());
        assert!(matches!(
            client.inspect(&path("vendor/link/*.bin")),
            Err(WorktreePathError::NestedRepository { .. })
        ));
    }

    #[cfg(unix)]
    #[test]
    fn rejects_symlinked_read_ancestor() {
        use std::os::unix::fs::symlink;

        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        symlink(outside.path(), root.path().join("outside")).unwrap();

        assert!(matches!(
            confine_read(root.path(), &path("outside/file")),
            Err(WorktreePathError::SymlinkAncestor { verb: "read", .. })
        ));
    }

    #[cfg(unix)]
    #[test]
    fn a_symlinked_repository_root_is_not_an_escaping_ancestor() {
        use std::os::unix::fs::symlink;

        let links = tempfile::tempdir().unwrap();
        let repository = tempfile::tempdir().unwrap();
        std::fs::create_dir(repository.path().join("data")).unwrap();
        let root = links.path().join("repository");
        symlink(repository.path(), &root).unwrap();

        assert_eq!(
            confine_mutation(&root, &path("data/file")).unwrap(),
            root.join("data/file")
        );
        symlink(links.path(), repository.path().join("data/linked")).unwrap();
        assert!(matches!(
            confine_mutation(&root, &path("data/linked/file")),
            Err(WorktreePathError::SymlinkAncestor { verb: "mutate", .. })
        ));
    }

    #[test]
    fn missing_ancestors_are_not_symlinks() {
        let root = tempfile::tempdir().unwrap();
        assert!(confine_mutation(root.path(), &path("new/nested/file")).is_ok());
    }

    #[test]
    fn git_metadata_is_reserved_at_any_depth_and_gat_names_only_at_the_root() {
        assert!(is_infrastructure_path(".git/info/exclude"));
        assert!(is_infrastructure_path(".gat/state/state.sqlite3"));
        assert!(is_infrastructure_path(".GiT/config"));
        assert!(is_infrastructure_path("GAT.LOCK/46.tsv"));
        assert!(is_infrastructure_path("vendor/.git/config"));
        assert!(!is_infrastructure_path("vendor/.gitignore"));
        assert!(!is_infrastructure_path("gat.lock.backup"));
    }
}
