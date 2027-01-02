//! Confinement of repository-relative paths to the working tree.

use gat_core::lexical_path::GatPath;
use std::borrow::Cow;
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
    /// Publication and rollback both failed. The staged entry is the
    /// original file or directory, named relative to the repository.
    #[error("could not restore the entry saved at `{path}` after a failed rename")]
    RenameRecovery {
        path: String,
        #[source]
        source: std::io::Error,
    },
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

/// Joining the leaf and walking the ancestors both extend the root. Reserve
/// the complete path once, including a possible separator after the root.
fn path_buffer(root: &Path, rel: &GatPath) -> PathBuf {
    let mut buffer = PathBuf::with_capacity(root.as_os_str().len() + 1 + rel.as_str().len());
    buffer.push(root);
    buffer
}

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
    let mut full = path_buffer(root, rel);
    full.push(rel.as_str());
    Ok(full)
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
    if ancestors.as_path().as_os_str().is_empty() {
        return Ok(Ancestry::Directories);
    }
    let mut ancestor = path_buffer(root, path);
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

/// Whether `rel` names something Gat or Git owns: a reserved name at the
/// root, or a Git directory at any depth.
pub(crate) fn is_infrastructure_path(rel: &str) -> bool {
    let mut parts = rel.split('/');
    let root = parts.next().unwrap_or_default();
    resolves_to_any(root, &crate::repository_layout::RESERVED_ROOT_NAMES)
        || parts.any(is_git_directory_name)
}

/// Whether any component of `rel` is a Git directory's name.
pub(crate) fn enters_git_directory(rel: &str) -> bool {
    rel.split('/').any(is_git_directory_name)
}

/// Whether some filesystem resolves `name` to `.git`.
pub(crate) fn is_git_directory_name(name: &str) -> bool {
    resolves_to_any(name, &[".git"])
}

/// Whether some filesystem resolves `name` to one of `reserved`. Case is
/// ignored almost everywhere; NTFS also accepts a stream suffix, trailing
/// dots and spaces, and a generated short name; HFS+ ignores some code
/// points, and Apple's filesystems equate the Kelvin sign with `k`. Every
/// host rejects all of them, because the lock and the volume can come from
/// elsewhere.
fn resolves_to_any(name: &str, reserved: &[&str]) -> bool {
    // Every reserved name starts with `.` or `g`, and its short name with
    // `g`. Locks are checked row by row, so other names must stay cheap.
    if !name.starts_with(|first: char| matches!(first, '.' | 'g' | 'G') || !first.is_ascii()) {
        return false;
    }
    // Stream suffixes and trailing punctuation only shorten the slice.
    // Only the Unicode aliases can require rewriting the name.
    let name = name.split_once(':').map_or(name, |(base, _)| base);
    let name = if name.is_ascii() {
        Cow::Borrowed(name)
    } else {
        Cow::Owned(
            name.chars()
                .filter(|c| {
                    !matches!(c, '\u{200c}'..='\u{200f}' | '\u{202a}'..='\u{202e}'
                        | '\u{206a}'..='\u{206f}' | '\u{feff}')
                })
                .map(|c| if c == '\u{212a}' { 'k' } else { c })
                .collect(),
        )
    };
    let name = name.trim_end_matches(['.', ' ']);
    let short = name.contains('~');
    reserved.iter().any(|reserved| {
        name.eq_ignore_ascii_case(reserved) || (short && is_short_name(name, reserved))
    })
}

/// Whether NTFS could generate `name` as the short name of `long`: six
/// characters of the stem, or two and a hash once those are taken, then `~`,
/// a digit, and three characters of the extension.
fn is_short_name(name: &str, long: &str) -> bool {
    let long = long.trim_start_matches('.');
    let (long_stem, long_extension) = long.split_once('.').unwrap_or((long, ""));
    let (stem, extension) = name.split_once('.').unwrap_or((name, ""));
    let Some((stem, number)) = stem.split_once('~') else {
        return false;
    };
    let hashed = stem.len() == 6
        && stem.is_char_boundary(2)
        && stem[..2].eq_ignore_ascii_case(&long_stem[..2])
        && stem[2..].bytes().all(|byte| byte.is_ascii_hexdigit());
    matches!(number.as_bytes(), [b'1'..=b'9'])
        && (hashed || stem.eq_ignore_ascii_case(&long_stem[..long_stem.len().min(6)]))
        && extension.eq_ignore_ascii_case(&long_extension[..long_extension.len().min(3)])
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

    #[test]
    fn every_filesystem_alias_of_a_git_directory_is_reserved() {
        for alias in [
            "git~1",
            "GIT~1",
            ".git.",
            ".git ",
            ".git. .",
            ".git::$INDEX_ALLOCATION",
            "git~1:stream",
            "GI1234~2. :stream",
            ".Gi\u{200c}T. :stream",
            ".g\u{200c}it",
            "\u{feff}.GIT",
        ] {
            for path in [
                format!("{alias}/hooks/post-merge"),
                format!("vendor/{alias}/config"),
                format!("vendor/{alias}"),
            ] {
                assert!(is_infrastructure_path(&path), "{path:?}");
            }
        }
        for ordinary in [
            "git",
            "git~",
            "git~10",
            "git~1.txt",
            "github~1",
            ".gitattributes",
            ".git-old/config",
            ".github/file",
            "g\u{200c}it",
            "data/CON",
            "a:b.txt",
        ] {
            assert!(!is_infrastructure_path(ordinary), "{ordinary:?}");
        }
    }

    #[test]
    fn every_filesystem_alias_of_a_reserved_root_name_is_reserved_at_the_root() {
        for name in crate::repository_layout::RESERVED_ROOT_NAMES {
            let (first, rest) = name.split_at(2);
            for alias in [
                name.to_uppercase(),
                format!("{name}."),
                format!("{name} . "),
                format!("{name}::$INDEX_ALLOCATION"),
                format!("{first}\u{200c}{rest}"),
                format!("\u{feff}{name}"),
            ] {
                assert!(is_infrastructure_path(&alias), "{alias:?}");
                assert!(is_infrastructure_path(&format!("{alias}/gat.yaml")));
            }
        }
        for alias in [
            "gat~1/gat.yaml",
            "GAT~2",
            "ga1f0e~1",
            "GAT~1.LOC",
            "gat~1.yam",
            "GITIGN~1",
            "gi7eba~1",
            "gatign~1",
            "gat.loc\u{212a}",
            "GAT.LOC\u{212a} :stream",
            "ga1f0e~9.LOC:stream",
        ] {
            assert!(is_infrastructure_path(alias), "{alias:?}");
        }
        for ordinary in [
            "gat",
            "gat~1.txt",
            "gat.lock.backup",
            "gat.yml",
            ".gatx",
            "genome/gat~1",
            "group-0001/.gitkeep",
            "group-0001/ga1f0e~9.LOC:stream",
            "data/.gat.",
            "g\u{e9}t~1",
            "g\u{20ac}ab~1",
        ] {
            assert!(!is_infrastructure_path(ordinary), "{ordinary:?}");
        }
    }

    #[test]
    fn an_alias_of_a_reserved_name_is_never_a_materialization_target() {
        let root = tempfile::tempdir().unwrap();
        for alias in ["git~1/hooks/post-merge", ".gat./gat.yaml", "gat~1.yam"] {
            assert!(matches!(
                confine_mutation(root.path(), &path(alias)),
                Err(WorktreePathError::ForbiddenInfrastructurePath { .. })
            ));
        }
    }
}
