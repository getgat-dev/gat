//! Resolution of user-supplied path arguments against the invocation's
//! current directory, mirroring Git pathspecs without magic.
//!
//! A [`PathspecBase`] is the only place a command-line path argument becomes
//! a canonical, repository-root-relative [`GatPath`]/[`GatSubpath`]. Relative
//! arguments are joined to the current directory's position inside the work
//! tree and normalized lexically (`.` and `..` are resolved without touching
//! the filesystem); absolute arguments are accepted when they lie inside the
//! work tree. Everything downstream receives already-resolved root-relative
//! values.
//!
//! Resolution is lexical, so an absolute argument must spell the work tree
//! the way discovery found it. Discovery starts from the process working
//! directory, which Unix reports with symlinks resolved: an absolute argument
//! that reaches the work tree through a symlinked alias (for example
//! `/var/...` for `/private/var/...` on macOS) is rejected as outside the
//! repository. Relative arguments are unaffected.

use crate::globs::{GatGlobPattern, GlobError, escape_literal, has_glob_metacharacters};
use crate::lexical_path::{
    GatPath, GatSubpath, LexicalComponent, LexicalPathError, Result, lexical_components,
    reject_rooted,
};
use std::ffi::OsStr;
use std::path::{Component, Path, PathBuf, Prefix, PrefixComponent};

/// Where path arguments are anchored: the work-tree root on the host, and the
/// invocation's current directory relative to it.
///
/// Holds the host root only to interpret absolute arguments and never
/// exposes it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PathspecBase {
    root: PathBuf,
    /// Where relative arguments are anchored, or why they cannot be.
    working_directory: std::result::Result<GatSubpath, LexicalPathError>,
}

/// A resolved `add`/`rm` argument: the literal root-relative path, plus the
/// wildcard pattern it denotes when the argument itself contains glob
/// metacharacters.
///
/// The pattern is anchored at the current directory with that directory's
/// own metacharacters escaped, so only characters the user typed act as
/// glob syntax.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Pathspec {
    path: GatSubpath,
    /// The pattern's canonical text when the argument is a wildcard.
    wildcard: Option<GatPath>,
}

impl Pathspec {
    /// The literal root-relative path the argument names.
    #[must_use]
    pub const fn path(&self) -> &GatSubpath {
        &self.path
    }

    /// Whether the argument contains glob metacharacters of its own.
    #[must_use]
    pub const fn has_wildcard(&self) -> bool {
        self.wildcard.is_some()
    }

    /// The compiled wildcard pattern, or `None` when the argument is purely
    /// literal. Compiled on demand so a literal match never fails on glob
    /// syntax it does not use.
    pub fn wildcard(&self) -> std::result::Result<Option<GatGlobPattern>, GlobError> {
        self.wildcard
            .as_ref()
            .map(GatGlobPattern::from_path)
            .transpose()
    }
}

/// One component of a resolved argument.
enum Segment<'a> {
    /// Part of the current directory: always literal.
    WorkingDirectory(&'a str),
    /// Written by the user: may be glob syntax.
    Argument(&'a str),
}

impl<'a> Segment<'a> {
    const fn text(&self) -> &'a str {
        match self {
            Self::WorkingDirectory(text) | Self::Argument(text) => text,
        }
    }
}

impl PathspecBase {
    /// Arguments resolve as if invoked at the work-tree root.
    #[must_use]
    pub const fn at_root(root: PathBuf) -> Self {
        Self::in_directory(root, GatSubpath::Root)
    }

    /// Relative arguments resolve against `working_directory`, the
    /// invocation's current directory relative to `root`.
    #[must_use]
    pub const fn in_directory(root: PathBuf, working_directory: GatSubpath) -> Self {
        Self {
            root,
            working_directory: Ok(working_directory),
        }
    }

    /// The invocation's current directory names no work-tree location, so
    /// relative arguments fail with `reason`; absolute arguments still
    /// resolve.
    #[must_use]
    pub const fn unanchored(root: PathBuf, reason: LexicalPathError) -> Self {
        Self {
            root,
            working_directory: Err(reason),
        }
    }

    /// The invocation's current directory relative to the root, or `None`
    /// when it is not in the work tree.
    #[must_use]
    pub fn working_directory(&self) -> Option<&GatSubpath> {
        self.working_directory.as_ref().ok()
    }

    /// Resolves an argument that may name the work-tree root itself.
    pub fn subpath(&self, argument: &Path) -> Result<GatSubpath> {
        literal(&self.segments(argument)?)
    }

    /// Resolves an argument that must name something beneath the root.
    pub fn path(&self, argument: &Path) -> Result<GatPath> {
        match self.subpath(argument)? {
            GatSubpath::Path(path) => Ok(path),
            GatSubpath::Root => Err(LexicalPathError::EmptyPath {
                input: display(argument),
            }),
        }
    }

    /// Resolves an `add`/`rm` argument that may be a glob.
    pub fn pathspec(&self, argument: &Path) -> Result<Pathspec> {
        let segments = self.segments(argument)?;
        let path = literal(&segments)?;
        let is_wildcard = segments.iter().any(
            |segment| matches!(segment, Segment::Argument(text) if has_glob_metacharacters(text)),
        );
        let wildcard = is_wildcard
            .then(|| {
                let pattern = segments
                    .iter()
                    .map(|segment| match segment {
                        Segment::WorkingDirectory(text) => escape_literal(text),
                        Segment::Argument(text) => (*text).to_owned(),
                    })
                    .collect::<Vec<_>>()
                    .join("/");
                GatPath::from_canonical_string(pattern)
            })
            .transpose()?;
        Ok(Pathspec { path, wildcard })
    }

    /// Splits `argument` into root-relative components, all borrowed from
    /// `argument` or the working directory.
    fn segments<'a>(&'a self, argument: &'a Path) -> Result<Vec<Segment<'a>>> {
        let raw = argument.to_str().ok_or_else(|| LexicalPathError::NonUtf8 {
            display: display(argument),
        })?;
        let outside = || LexicalPathError::OutsideRepository {
            input: raw.to_owned(),
        };
        let mut segments = Vec::new();
        if argument.is_absolute() {
            let absolute = normalize_absolute(argument);
            for name in strip_root(&absolute, &self.root).ok_or_else(outside)? {
                // Components of a UTF-8 path are UTF-8.
                let name = name.to_str().ok_or_else(outside)?;
                push_components(&mut segments, name, outside)?;
            }
            return Ok(segments);
        }
        reject_rooted(raw)?;
        let working_directory = self.working_directory.as_ref().map_err(Clone::clone)?;
        if let Some(directory) = working_directory.as_path() {
            segments.extend(directory.as_str().split('/').map(Segment::WorkingDirectory));
        }
        push_components(&mut segments, raw, outside)?;
        Ok(segments)
    }
}

/// Appends the components of `raw`; `..` removes the previous one and fails
/// with `outside` at the root.
fn push_components<'a>(
    segments: &mut Vec<Segment<'a>>,
    raw: &'a str,
    outside: impl Fn() -> LexicalPathError,
) -> Result<()> {
    for component in lexical_components(raw) {
        match component {
            LexicalComponent::Parent => {
                segments.pop().ok_or_else(&outside)?;
            }
            LexicalComponent::Normal(name) => segments.push(Segment::Argument(name)),
        }
    }
    Ok(())
}

fn literal(segments: &[Segment<'_>]) -> Result<GatSubpath> {
    if segments.is_empty() {
        return Ok(GatSubpath::Root);
    }
    let joined = segments
        .iter()
        .map(Segment::text)
        .collect::<Vec<_>>()
        .join("/");
    GatPath::from_canonical_string(joined).map(GatSubpath::Path)
}

fn display(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

/// Resolves `.` and `..` in an absolute host path without touching the
/// filesystem; `..` at the root stays at the root.
fn normalize_absolute(path: &Path) -> Vec<Component<'_>> {
    let mut components = Vec::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if matches!(components.last(), Some(Component::Normal(_))) {
                    components.pop();
                }
            }
            component => components.push(component),
        }
    }
    components
}

/// The names in `path` after `root`, or `None` when `path` is not `root` or
/// beneath it.
fn strip_root<'a>(path: &[Component<'a>], root: &Path) -> Option<Vec<&'a OsStr>> {
    let mut path = path.iter();
    for root_component in normalize_absolute(root) {
        if !same_component(root_component, *path.next()?) {
            return None;
        }
    }
    path.map(|component| match component {
        Component::Normal(name) => Some(*name),
        _ => None,
    })
    .collect()
}

/// Component equality as the host file system sees it: Windows drive and
/// share prefixes match across verbatim and plain spellings, and Windows
/// names match ASCII case-insensitively.
fn same_component(root: Component<'_>, other: Component<'_>) -> bool {
    match (root, other) {
        (Component::Prefix(root), Component::Prefix(other)) => {
            prefix_identity(root) == prefix_identity(other)
        }
        (Component::Normal(root), Component::Normal(other)) if cfg!(windows) => {
            root.eq_ignore_ascii_case(other)
        }
        (root, other) => root == other,
    }
}

#[derive(PartialEq, Eq)]
enum PrefixIdentity<'a> {
    Disk(u8),
    Share(String, String),
    Other(&'a OsStr),
}

fn prefix_identity(prefix: PrefixComponent<'_>) -> PrefixIdentity<'_> {
    let lower = |text: &OsStr| text.to_string_lossy().to_ascii_lowercase();
    match prefix.kind() {
        Prefix::Disk(drive) | Prefix::VerbatimDisk(drive) => {
            PrefixIdentity::Disk(drive.to_ascii_uppercase())
        }
        Prefix::UNC(server, share) | Prefix::VerbatimUNC(server, share) => {
            PrefixIdentity::Share(lower(server), lower(share))
        }
        _ => PrefixIdentity::Other(prefix.as_os_str()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A host-absolute root: a drive root on Windows, `/` elsewhere.
    fn host_root() -> PathBuf {
        if cfg!(windows) {
            PathBuf::from(r"C:\")
        } else {
            PathBuf::from("/")
        }
    }

    fn root() -> PathBuf {
        host_root().join("work").join("repo")
    }

    fn base(current: &[&str]) -> PathspecBase {
        let directory = GatSubpath::normalize(current.join("/")).unwrap();
        PathspecBase::in_directory(root(), directory)
    }

    fn subpath(base: &PathspecBase, argument: &str) -> String {
        base.subpath(Path::new(argument)).unwrap().to_string()
    }

    fn pattern(base: &PathspecBase, argument: &str) -> Option<String> {
        base.pathspec(Path::new(argument))
            .unwrap()
            .wildcard()
            .unwrap()
            .map(|pattern| pattern.as_str().to_owned())
    }

    #[test]
    fn root_invocation_resolves_exactly_like_root_relative_normalization() {
        let base = base(&[]);
        assert_eq!(base, PathspecBase::at_root(root()));
        for argument in [
            ".",
            "./",
            "",
            "data",
            "data/",
            "./data//a.bin",
            "data\\a.bin",
        ] {
            assert_eq!(
                base.subpath(Path::new(argument)).unwrap(),
                GatSubpath::normalize(argument).unwrap(),
                "{argument:?}"
            );
        }
    }

    #[test]
    fn nested_invocation_joins_the_current_directory() {
        let base = base(&["data", "sub"]);
        assert_eq!(subpath(&base, "b.bin"), "data/sub/b.bin");
        assert_eq!(subpath(&base, "./b.bin"), "data/sub/b.bin");
        assert_eq!(subpath(&base, "deeper/"), "data/sub/deeper");
        assert_eq!(subpath(&base, "."), "data/sub");
        assert_eq!(subpath(&base, ""), "data/sub");
        assert_eq!(subpath(&base, "nested\\c.bin"), "data/sub/nested/c.bin");
    }

    #[test]
    fn parent_components_resolve_within_the_work_tree() {
        let base = base(&["data", "sub"]);
        assert_eq!(subpath(&base, ".."), "data");
        assert_eq!(subpath(&base, "../a.bin"), "data/a.bin");
        assert_eq!(subpath(&base, "../../models/m.onnx"), "models/m.onnx");
        assert_eq!(subpath(&base, "../.."), ".");
        assert_eq!(subpath(&base, "x/../../sub/y"), "data/sub/y");
    }

    #[test]
    fn escaping_the_work_tree_is_a_typed_error() {
        let base = base(&["data"]);
        for argument in ["../..", "../../outside.bin", "a/../../../b"] {
            assert_eq!(
                base.subpath(Path::new(argument)).unwrap_err(),
                LexicalPathError::OutsideRepository {
                    input: argument.to_owned()
                }
            );
        }
        assert!(matches!(
            PathspecBase::at_root(root())
                .subpath(Path::new(".."))
                .unwrap_err(),
            LexicalPathError::OutsideRepository { .. }
        ));
    }

    #[test]
    fn rooted_relative_spellings_are_rejected() {
        for argument in [r"\data", "/data"] {
            let argument = Path::new(argument);
            if argument.is_absolute() {
                continue;
            }
            assert!(matches!(
                base(&["data"]).subpath(argument).unwrap_err(),
                LexicalPathError::NotRelative { .. }
            ));
        }
    }

    #[test]
    fn absolute_arguments_inside_the_work_tree_are_accepted() {
        let base = base(&["data"]);
        let inside = root().join("models").join("m.onnx");
        assert_eq!(base.subpath(&inside).unwrap().to_string(), "models/m.onnx");
        assert_eq!(base.subpath(&root()).unwrap(), GatSubpath::Root);
        let dotted = root().join("data").join("..").join(".").join("x.bin");
        assert_eq!(base.subpath(&dotted).unwrap().to_string(), "x.bin");
    }

    #[test]
    fn absolute_arguments_outside_the_work_tree_are_rejected() {
        let base = base(&["data"]);
        let outside = [
            host_root().join("work").join("other"),
            host_root().join("work").join("repository"),
            host_root().join("work"),
            root().join("..").join("other"),
        ];
        for argument in outside {
            assert!(
                matches!(
                    base.subpath(&argument).unwrap_err(),
                    LexicalPathError::OutsideRepository { .. }
                ),
                "{}",
                argument.display()
            );
        }
    }

    #[test]
    fn an_unanchored_invocation_rejects_relative_arguments_only() {
        let reason = LexicalPathError::WorkingDirectoryNotInWorkTree {
            directory: ".git/refs".to_owned(),
        };
        let base = PathspecBase::unanchored(root(), reason.clone());
        assert_eq!(base.working_directory(), None);
        for argument in [".", "a.bin", "../a.bin"] {
            assert_eq!(base.subpath(Path::new(argument)).unwrap_err(), reason);
            assert_eq!(base.pathspec(Path::new(argument)).unwrap_err(), reason);
        }
        let absolute = root().join("data").join("a.bin");
        assert_eq!(base.subpath(&absolute).unwrap().to_string(), "data/a.bin");
    }

    #[test]
    fn path_requires_a_non_root_result() {
        let base = base(&["data"]);
        assert_eq!(
            base.path(Path::new("a.bin")).unwrap().as_str(),
            "data/a.bin"
        );
        assert_eq!(
            base.path(Path::new("..")).unwrap_err(),
            LexicalPathError::EmptyPath {
                input: "..".to_owned()
            }
        );
    }

    #[test]
    fn globs_are_anchored_at_the_current_directory() {
        let base = base(&["data"]);
        assert_eq!(pattern(&base, "*.bin").as_deref(), Some("data/*.bin"));
        assert_eq!(pattern(&base, "../*.bin").as_deref(), Some("*.bin"));
        assert_eq!(
            pattern(&base, "sub/**/*.bin").as_deref(),
            Some("data/sub/**/*.bin")
        );
        assert_eq!(pattern(&base, "a.bin"), None);
        let spec = base.pathspec(Path::new("*.bin")).unwrap();
        assert_eq!(spec.path().to_string(), "data/*.bin");
        let glob = spec.wildcard().unwrap().unwrap();
        assert!(glob.matches("data/a.bin"));
        assert!(!glob.matches("a.bin"));
        assert!(!glob.matches("data/sub/a.bin"));
    }

    #[test]
    fn metacharacters_in_the_current_directory_stay_literal() {
        let base = base(&["d[1]", "w*"]);
        let spec = base.pathspec(Path::new("a.bin")).unwrap();
        assert_eq!(spec.path().to_string(), "d[1]/w*/a.bin");
        assert_eq!(spec.wildcard().unwrap(), None);

        let spec = base.pathspec(Path::new("*.bin")).unwrap();
        assert_eq!(spec.path().to_string(), "d[1]/w*/*.bin");
        let glob = spec.wildcard().unwrap().unwrap();
        assert!(glob.matches("d[1]/w*/a.bin"));
        assert!(!glob.matches("d1/w*/a.bin"));
        assert!(!glob.matches("d[1]/wx/a.bin"));
    }

    /// Every directory name over an alphabet of metacharacters, escapes, and
    /// brace/negation syntax, up to three characters long.
    fn metacharacter_names() -> Vec<String> {
        const ALPHABET: [char; 10] = ['*', '?', '[', ']', '{', '}', '!', '\\', '-', 'a'];
        let mut names: Vec<String> = vec![String::new()];
        let mut all = Vec::new();
        for _ in 0..3 {
            names = names
                .iter()
                .flat_map(|name| {
                    ALPHABET.iter().map(move |character| {
                        let mut name = name.clone();
                        name.push(*character);
                        name
                    })
                })
                .collect();
            all.extend(names.iter().cloned());
        }
        all
    }

    /// Property: whatever the current directory is called, `*.bin` typed
    /// there selects exactly the `.bin` files directly inside it.
    #[test]
    fn a_wildcard_matches_only_inside_its_current_directory_for_any_name() {
        let names = metacharacter_names();
        let directories: Vec<GatPath> = names
            .iter()
            .filter_map(|name| GatPath::normalize(name).ok())
            .collect();
        assert!(directories.len() > 900, "{}", directories.len());
        let neighbors: Vec<&GatPath> = directories
            .iter()
            .filter(|directory| directory.as_str().len() <= 2)
            .collect();
        for directory in &directories {
            let base = PathspecBase::in_directory(root(), GatSubpath::Path(directory.clone()));
            let glob = base
                .pathspec(Path::new("*.bin"))
                .unwrap()
                .wildcard()
                .unwrap()
                .unwrap();
            let inside = format!("{directory}/x.bin");
            assert!(glob.matches(&inside), "{directory} vs {glob}");
            assert!(!glob.matches(&format!("{directory}/sub/x.bin")), "{glob}");
            assert!(!glob.matches("x.bin"), "{glob}");
            for neighbor in &neighbors {
                if *neighbor != directory {
                    assert!(!glob.matches(&format!("{neighbor}/x.bin")), "{glob}");
                }
            }
        }
    }

    #[test]
    fn invalid_glob_syntax_is_reported_only_when_the_pattern_is_needed() {
        let spec = base(&["data"]).pathspec(Path::new("a[.bin")).unwrap();
        assert_eq!(spec.path().to_string(), "data/a[.bin");
        assert!(spec.wildcard().is_err());
    }

    #[cfg(windows)]
    #[test]
    fn windows_prefix_spellings_and_case_identify_the_same_root() {
        let base = PathspecBase::in_directory(
            PathBuf::from(r"C:\Work\Repo"),
            GatSubpath::normalize("Data").unwrap(),
        );
        assert_eq!(subpath(&base, "a.bin"), "Data/a.bin");
        for argument in [
            r"c:\WORK\repo\models\m.onnx",
            r"\\?\C:\Work\Repo\models\m.onnx",
        ] {
            assert_eq!(
                base.subpath(Path::new(argument)).unwrap().to_string(),
                "models/m.onnx"
            );
        }
        assert!(matches!(
            base.subpath(Path::new(r"D:\Work\Repo\a.bin")).unwrap_err(),
            LexicalPathError::OutsideRepository { .. }
        ));
        // Drive-relative spellings keep their established lexical meaning.
        assert_eq!(subpath(&base, "C:foo"), "Data/C:foo");
    }

    #[cfg(unix)]
    #[test]
    fn non_utf8_arguments_are_rejected_without_lossy_conversion() {
        use std::os::unix::ffi::OsStrExt;
        let argument = Path::new(OsStr::from_bytes(b"data/\xff"));
        assert!(matches!(
            base(&[]).subpath(argument).unwrap_err(),
            LexicalPathError::NonUtf8 { .. }
        ));
    }
}
