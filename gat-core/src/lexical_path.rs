//! Host-independent lexical parsing for Gat's canonical relative paths and
//! glob patterns.

use std::path::Path;

/// Syntax errors from host-independent path and glob normalization.
/// Validation does not access the filesystem.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum LexicalPathError {
    /// The input normalized to the repository root itself (`.`, `./`, or
    /// empty) where the caller requires a non-root, concrete path (e.g. a
    /// route's `path` must name something more specific than "everything").
    #[error("`{input}` must not be the repository root")]
    EmptyPath { input: String },
    /// The input's raw bytes are not valid UTF-8, so it cannot even be
    /// examined by Gat's lexical parser (which operates on `&str`).
    #[error("`{display}` contains non-UTF-8 characters")]
    NonUtf8 { display: String },
    /// A rooted or UNC-style spelling was supplied where Gat requires a
    /// relative path/pattern.
    #[error("`{input}` must be a relative path")]
    NotRelative { input: String },
    /// A `..` component would escape the repository root.
    #[error("`{input}` escapes the repository root (contains `..`)")]
    ParentTraversal { input: String },
    /// A path argument resolved against the invocation's current directory
    /// (see [`crate::pathspec::PathspecBase`]) names a location outside the
    /// working tree: `..` climbs above the root, or an absolute path lies
    /// elsewhere.
    #[error("`{input}` is outside the repository")]
    OutsideRepository { input: String },
    /// A relative path argument cannot be resolved because the invocation
    /// runs inside repository infrastructure (such as the Git directory),
    /// which is not part of the working tree.
    #[error("the current directory `{directory}` is not in the working tree")]
    WorkingDirectoryNotInWorkTree { directory: String },
}

pub type Result<T> = std::result::Result<T, LexicalPathError>;

/// A validated, canonical, root-relative, `/`-separated Gat tracked-path.
///
/// `GatPath` owns a canonical Gat path; [`GatPathRef`] borrows one. It is never
/// empty, never rooted, never contains `.`/`..` components, and never uses
/// `\` as a separator. It is deliberately *not* `AsRef<Path>` or otherwise
/// implicitly convertible to a host filesystem path -- Gat path identity is
/// host-independent, and converting a `GatPath` into a concrete
/// filesystem location must go through an explicit resolver (see
/// `gat_io::WorktreeClient`) rather than an implicit `Path`/`PathBuf`
/// conversion.
///
/// There are exactly two *kinds* of construction: lenient normalization of
/// user/CLI/config-supplied input, and strict validation of text already
/// claimed to be canonical (persisted `gat.lock` rows, config file values,
/// SQLite/JSON rows) -- which comes in two forms depending on whether the
/// caller holds a borrowed `&str` or an owned `String` it can reuse:
/// - [`GatPath::normalize`] for user/CLI/config-supplied [`Path`] input that
///   may need lexical normalization (`./`, `\`, redundant separators, etc.).
/// - [`GatPath::parse_canonical`] for borrowed text that is already claimed
///   to be canonical -- a strict parse that rejects anything not already
///   canonical rather than re-normalizing it, allocating exactly once.
/// - [`GatPath::from_canonical_string`] for an owned `String` that is
///   already claimed to be canonical (e.g. read back from SQLite/JSON) --
///   the same strict validation as `parse_canonical`, but retaining the
///   caller's existing allocation instead of copying it.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct GatPath(String);

/// A borrowed canonical path, certified once at its input boundary.
///
/// ```compile_fail
/// use gat_core::lexical_path::{GatPath, GatPathRef};
/// let base = GatPath::parse_canonical("data").unwrap();
/// base.join_rel("../outside");
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct GatPathRef<'a>(&'a str);

impl<'a> GatPathRef<'a> {
    pub fn parse_canonical(raw: &'a str) -> Result<Self> {
        validate_canonical_str(raw)?;
        Ok(Self(raw))
    }

    pub(crate) const fn from_validated(raw: &'a str) -> Self {
        Self(raw)
    }

    #[must_use]
    pub const fn as_str(self) -> &'a str {
        self.0
    }

    /// This path followed by its parents, up to but excluding the root.
    pub fn ancestors(self) -> impl Iterator<Item = Self> {
        std::iter::successors(Some(self), |path| {
            path.as_str()
                .rsplit_once('/')
                .map(|(parent, _)| GatPathRef(parent))
        })
    }

    /// Whether this path equals the prefix or lies below it.
    #[must_use]
    pub fn is_or_under(self, prefix: &GatPath) -> bool {
        relative_path(self.as_str(), prefix.as_str()).is_some()
    }

    /// Copies a certified path once, without validating it again.
    #[must_use]
    #[inline]
    pub fn to_owned(self) -> GatPath {
        GatPath(self.0.to_owned())
    }
}

impl<'a> From<&'a GatPath> for GatPathRef<'a> {
    fn from(path: &'a GatPath) -> Self {
        path.as_borrowed()
    }
}

impl From<GatPathRef<'_>> for GatPath {
    fn from(path: GatPathRef<'_>) -> Self {
        path.to_owned()
    }
}

impl AsRef<str> for GatPathRef<'_> {
    fn as_ref(&self) -> &str {
        self.0
    }
}

impl std::ops::Deref for GatPathRef<'_> {
    type Target = str;
    fn deref(&self) -> &str {
        self.0
    }
}

impl PartialEq<&str> for GatPathRef<'_> {
    fn eq(&self, other: &&str) -> bool {
        self.0 == *other
    }
}

/// A certified suffix relative to a selection, including an exact scope match.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GatSubpathRef<'a> {
    Root,
    Path(GatPathRef<'a>),
}

impl<'a> GatSubpathRef<'a> {
    /// A suffix cut at a component boundary of an already certified path.
    pub(crate) const fn from_relative(relative: &'a str) -> Self {
        if relative.is_empty() {
            Self::Root
        } else {
            Self::Path(GatPathRef::from_validated(relative))
        }
    }
}

impl GatPath {
    /// Normalize a user-supplied path into a canonical [`GatPath`], using
    /// Gat's own lexical parser rather than host-dependent `std::path`
    /// component classification. Returns [`LexicalPathError::EmptyPath`] if
    /// the input normalizes to the repository root itself (`.`, `./`, or
    /// empty); callers that need to allow the root (e.g. path-scope
    /// normalization) should use `normalize_relative_path` directly and
    /// handle `LexicalPath::Empty` themselves.
    pub fn normalize<P: AsRef<Path>>(path: P) -> Result<Self> {
        match normalize_relative_path(&path)? {
            LexicalPath::Path(path) => Ok(path),
            LexicalPath::Empty => {
                let display = path.as_ref().to_string_lossy().into_owned();
                Err(LexicalPathError::EmptyPath { input: display })
            }
        }
    }

    /// Strictly parse text that is already claimed to be canonical (e.g. a
    /// persisted `gat.lock` row, a config file value, or a `SQLite` row) into
    /// a [`GatPath`]. Unlike [`GatPath::normalize`], this does not
    /// re-normalize `./`, `\`, or redundant separators -- any such spelling
    /// is rejected, since persisted/internal text is expected to already be
    /// in exactly the canonical form `GatPath` produces. Validates without
    /// building a second temporary string (see `validate_canonical_str`),
    /// then performs exactly one allocation for the owned value.
    pub fn parse_canonical(raw: &str) -> Result<Self> {
        validate_canonical_str(raw)?;
        Ok(Self(raw.to_string()))
    }

    /// Strictly validate an owned, already-canonical `String` (e.g. read
    /// back from `SQLite`, JSON, or YAML) and retain that exact allocation as
    /// the resulting [`GatPath`] on success -- no replacement allocation.
    /// Rejects the same non-canonical spellings [`GatPath::parse_canonical`]
    /// does.
    pub fn from_canonical_string(raw: String) -> Result<Self> {
        validate_canonical_str(&raw)?;
        Ok(Self(raw))
    }

    /// The canonical `/`-separated path text. There is no implicit
    /// conversion to a host [`Path`]/[`std::path::PathBuf`] -- see
    /// `gat_io::WorktreeClient` for the explicit resolver boundary.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    #[must_use]
    pub fn as_borrowed(&self) -> GatPathRef<'_> {
        GatPathRef(&self.0)
    }

    /// The path itself followed by its parent directories, most specific first.
    /// The repository root has no `GatPath` and is omitted.
    pub fn ancestors(&self) -> impl Iterator<Item = GatPathRef<'_>> {
        self.as_borrowed().ancestors()
    }

    /// Whether `self` is exactly `prefix` or a directory descendant of it
    /// (`prefix/...`). Sibling prefixes do not match: `data` does not
    /// include `data.bin`.
    #[must_use]
    pub fn is_or_under(&self, prefix: &Self) -> bool {
        self.as_borrowed().is_or_under(prefix)
    }

    /// Borrows the component-relative suffix, or `Root` for an exact match.
    /// Returns `None` for unrelated paths, including sibling prefixes.
    #[must_use]
    pub fn strip_prefix<'a>(&'a self, prefix: &Self) -> Option<GatSubpathRef<'a>> {
        relative_path(self.as_str(), prefix.as_str()).map(GatSubpathRef::from_relative)
    }

    /// Rewrites the leading `old_prefix` component of `self` to
    /// `new_prefix`. Only valid where the caller has already established
    /// `self.is_or_under(old_prefix)` (debug-asserted, and re-checked in
    /// release builds by requiring the stripped remainder to land exactly
    /// on a `self == old_prefix` or `/`-separated boundary, so a release
    /// build can never silently slice an unrelated path) -- e.g. `gat mv`
    /// remapping every desired/materialized row under a moved directory.
    /// This is a narrow semantic rebase primitive for state owners that have
    /// already established the prefix relationship, not a general-purpose
    /// path-editing API.
    #[must_use]
    pub fn with_replaced_prefix(&self, old_prefix: &Self, new_prefix: &Self) -> Self {
        let relative = self.strip_prefix(old_prefix);
        debug_assert!(
            relative.is_some(),
            "with_replaced_prefix requires self to be old_prefix or nested under it"
        );
        match relative {
            Some(GatSubpathRef::Root) => new_prefix.clone(),
            Some(GatSubpathRef::Path(relative)) => new_prefix.join_rel(relative),
            None => self.clone(),
        }
    }

    /// Joins `self` with an already-canonical, non-empty relative path
    /// suffix (e.g. the borrowed remainder `crate::selection::Selection::selected_relative`
    /// returns -- a substring of an already-validated [`GatPath`] taken
    /// after a `/` boundary, so it is structurally canonical without
    /// re-validation) into a single canonical `GatPath` (`self/rel`).
    /// Canonicality follows structurally from both operands already being
    /// canonical, so the result is built with a single pre-sized
    /// allocation and is never reparsed. This is a narrow semantic primitive
    /// for owners (e.g. mount-journal staging) that already hold a validated
    /// canonical suffix, not a general string-concatenation API.
    #[must_use]
    pub fn join_rel(&self, rel: GatPathRef<'_>) -> Self {
        let rel = rel.as_str();
        let mut joined = String::with_capacity(self.0.len() + 1 + rel.len());
        joined.push_str(&self.0);
        joined.push('/');
        joined.push_str(rel);
        Self(joined)
    }
}

/// Component-aware stripping shared with selection's unparsed row predicate.
pub(crate) fn relative_path<'a>(candidate: &'a str, prefix: &str) -> Option<&'a str> {
    let rest = candidate.strip_prefix(prefix)?;
    if rest.is_empty() {
        Some(rest)
    } else {
        rest.strip_prefix('/')
    }
}

/// A canonical Gat subpath: either the repository/mount-source root
/// (spelled `"."` wherever it is persisted or displayed), or a non-root
/// [`GatPath`] that names itself and everything nested beneath it,
/// component-aware so `data` covers `data/a.bin` but not `data.bin`.
///
/// This is the single vocabulary for path-shaped values that must be able to
/// name "everything under here" as well as a concrete nested path: CLI path
/// scope arguments (`.`, `./`, and the empty string mean the root), the scope
/// half of a [`crate::selection::Selection`], and persisted fields such as
/// `MountConfig.path`.
#[derive(Clone, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum GatSubpath {
    /// The root itself -- persisted/displayed as `"."`.
    #[default]
    Root,
    /// A canonical, non-root subpath.
    Path(GatPath),
}

impl GatSubpath {
    /// Normalize user/CLI/config-supplied [`Path`] input into a
    /// [`GatSubpath`], mapping `.`, `./`, and the empty string to
    /// [`GatSubpath::Root`] and everything else through
    /// [`GatPath::normalize`]'s lexical rules.
    pub fn normalize<P: AsRef<Path>>(path: P) -> Result<Self> {
        match normalize_relative_path(path)? {
            LexicalPath::Empty => Ok(Self::Root),
            LexicalPath::Path(path) => Ok(Self::Path(path)),
        }
    }

    /// Strictly parse text that is already claimed to be canonical (e.g. a
    /// config file value): accepts exactly `"."` for root, and otherwise
    /// delegates to [`GatPath::parse_canonical`].
    pub fn parse_canonical(raw: &str) -> Result<Self> {
        if raw == "." {
            return Ok(Self::Root);
        }
        GatPath::parse_canonical(raw).map(GatSubpath::Path)
    }

    /// Strictly parse an owned, already-canonical `String`, retaining its
    /// allocation for the non-root case instead of copying it. Accepts
    /// exactly `"."` for root, and otherwise delegates to
    /// [`GatPath::from_canonical_string`].
    pub fn from_canonical_string(raw: String) -> Result<Self> {
        if raw == "." {
            return Ok(Self::Root);
        }
        GatPath::from_canonical_string(raw).map(GatSubpath::Path)
    }

    /// Borrows the non-root [`GatPath`], or `None` for [`GatSubpath::Root`].
    #[must_use]
    pub const fn as_path(&self) -> Option<&GatPath> {
        match self {
            Self::Root => None,
            Self::Path(path) => Some(path),
        }
    }

    /// Whether `self` is [`GatSubpath::Root`].
    #[must_use]
    pub const fn is_root(&self) -> bool {
        matches!(self, Self::Root)
    }
}

impl std::fmt::Display for GatSubpath {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Root => f.write_str("."),
            Self::Path(path) => f.write_str(path.as_str()),
        }
    }
}

/// Serializes [`GatSubpath::Root`] as `"."` and [`GatSubpath::Path`] as its
/// canonical path text required for `MountConfig.path`.
impl serde::Serialize for GatSubpath {
    fn serialize<S>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        match self {
            Self::Root => serializer.serialize_str("."),
            Self::Path(path) => serializer.serialize_str(path.as_str()),
        }
    }
}

/// Deserializes via [`GatSubpath::from_canonical_string`] (accepting exactly
/// `"."` for root), retaining the deserialized `String`'s own allocation for
/// the non-root case.
impl<'de> serde::Deserialize<'de> for GatSubpath {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let raw = String::deserialize(deserializer)?;
        Self::from_canonical_string(raw).map_err(serde::de::Error::custom)
    }
}

/// Non-allocating validation that `raw` is already in `GatPath`'s exact
/// canonical form: non-empty, not rooted, `/`-separated only (no `\`), no
/// `.`/`..` components, and no redundant/leading/trailing separators.
/// TAB/LF/CR are valid component characters. Used by [`GatPath::parse_canonical`] and
/// [`GatPath::from_canonical_string`] so validating already-canonical,
/// machine-owned text (a persisted `gat.lock` row, a SQLite/JSON value)
/// never has to build a second temporary string just to prove the
/// invariant it already satisfies.
pub(crate) fn validate_canonical_str(raw: &str) -> Result<()> {
    if raw.is_empty() {
        return Err(LexicalPathError::EmptyPath {
            input: raw.to_string(),
        });
    }
    if raw.starts_with('/') {
        return Err(LexicalPathError::NotRelative {
            input: raw.to_string(),
        });
    }
    for component in raw.split('/') {
        match component {
            "" => {
                return Err(LexicalPathError::NotRelative {
                    input: raw.to_string(),
                });
            }
            "." => {
                return Err(LexicalPathError::NotRelative {
                    input: raw.to_string(),
                });
            }
            ".." => {
                return Err(LexicalPathError::ParentTraversal {
                    input: raw.to_string(),
                });
            }
            _ => {}
        }
        if component.contains('\\') {
            return Err(LexicalPathError::NotRelative {
                input: raw.to_string(),
            });
        }
    }
    Ok(())
}

impl PartialEq<str> for GatPath {
    fn eq(&self, other: &str) -> bool {
        self.0 == other
    }
}

impl PartialEq<&str> for GatPath {
    fn eq(&self, other: &&str) -> bool {
        self.0 == *other
    }
}

impl PartialEq<String> for GatPath {
    fn eq(&self, other: &String) -> bool {
        self.0 == *other
    }
}

impl PartialEq<&String> for GatPath {
    fn eq(&self, other: &&String) -> bool {
        self.0 == **other
    }
}

impl PartialEq<GatPath> for str {
    fn eq(&self, other: &GatPath) -> bool {
        self == other.0
    }
}

impl PartialEq<GatPath> for &str {
    fn eq(&self, other: &GatPath) -> bool {
        *self == other.0
    }
}

impl PartialEq<GatPath> for String {
    fn eq(&self, other: &GatPath) -> bool {
        *self == other.0
    }
}

impl PartialEq<GatPath> for &String {
    fn eq(&self, other: &GatPath) -> bool {
        **self == other.0
    }
}

impl std::fmt::Display for GatPath {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// Serializes as its canonical path text -- used by configuration types
/// (e.g. `RouteConfig.path`) that store a [`GatPath`] directly.
impl serde::Serialize for GatPath {
    fn serialize<S>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_str(&self.0)
    }
}

/// Deserializes via [`GatPath::from_canonical_string`] (the strict,
/// machine-owned-text constructor), retaining the deserialized `String`'s
/// own allocation rather than reparsing/renormalizing it -- generic
/// `GatPath` deserialization is for internal/persisted call sites that
/// already produce canonical text (e.g. the mount-transaction journal),
/// not hand-authored `gat.yaml`, which normalizes its lenient path
/// spellings explicitly (see `gat_io::ConfigStore`'s input conversion)
/// before a `GatPath` is ever constructed.
impl<'de> serde::Deserialize<'de> for GatPath {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let raw = String::deserialize(deserializer)?;
        Self::from_canonical_string(raw).map_err(serde::de::Error::custom)
    }
}

impl std::borrow::Borrow<str> for GatPath {
    fn borrow(&self) -> &str {
        &self.0
    }
}

/// Structural result of Gat's lexical relative-path normalization: either a
/// canonical [`GatPath`], or no components at all after collapsing `.` and
/// redundant separators (the repository root itself).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum LexicalPath {
    Empty,
    Path(GatPath),
}

/// Normalize a user-supplied path into Gat's canonical root-relative form,
/// using Gat's own lexical parser rather than host-dependent `std::path`
/// component classification.
pub(crate) fn normalize_relative_path<P: AsRef<Path>>(path: P) -> Result<LexicalPath> {
    let path = path.as_ref();
    let raw = path.to_str().ok_or_else(|| LexicalPathError::NonUtf8 {
        display: path.to_string_lossy().into_owned(),
    })?;
    let path = normalize_lexical(raw)?;
    Ok(if path.is_empty() {
        LexicalPath::Empty
    } else {
        LexicalPath::Path(GatPath(path))
    })
}

/// Normalize separators and components using Gat's host-independent path rules.
/// Returns an empty string when `raw` names the root itself.
pub(crate) fn normalize_lexical(raw: &str) -> Result<String> {
    reject_rooted(raw)?;
    let mut normalized = String::with_capacity(raw.len());
    for component in lexical_components(raw) {
        let LexicalComponent::Normal(component) = component else {
            return Err(LexicalPathError::ParentTraversal {
                input: raw.to_owned(),
            });
        };
        if !normalized.is_empty() {
            normalized.push('/');
        }
        normalized.push_str(component);
    }
    Ok(normalized)
}

/// Rejects a rooted spelling (`/...` or `\...`) of a user-supplied path.
pub(crate) fn reject_rooted(raw: &str) -> Result<()> {
    if raw.starts_with(['/', '\\']) {
        return Err(LexicalPathError::NotRelative {
            input: raw.to_owned(),
        });
    }
    Ok(())
}

/// A meaningful component of a user-supplied relative path.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LexicalComponent<'a> {
    /// `..`
    Parent,
    Normal(&'a str),
}

/// Splits user input into components under Gat's host-independent rules:
/// `/` and `\` both separate components, and empty and `.` components
/// vanish.
pub(crate) fn lexical_components(raw: &str) -> impl Iterator<Item = LexicalComponent<'_>> {
    raw.split(['/', '\\'])
        .filter_map(|component| match component {
            "" | "." => None,
            ".." => Some(LexicalComponent::Parent),
            component => Some(LexicalComponent::Normal(component)),
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn normalized(input: &str) -> String {
        match normalize_relative_path(input).unwrap() {
            LexicalPath::Path(path) => path.as_str().to_string(),
            LexicalPath::Empty => panic!("expected a canonical path"),
        }
    }

    #[test]
    fn ancestors_include_self_and_stop_before_root() {
        let path = GatPath::parse_canonical("a/日本/leaf.bin").unwrap();
        assert!(
            path.ancestors()
                .map(GatPathRef::as_str)
                .eq(["a/日本/leaf.bin", "a/日本", "a"])
        );
    }

    #[test]
    fn borrowed_paths_validate_before_joining_without_copying() {
        for invalid in [
            "",
            ".",
            "..",
            "../outside",
            "/root",
            "a/../b",
            "a//b",
            "a\\b",
        ] {
            assert!(GatPathRef::parse_canonical(invalid).is_err(), "{invalid}");
        }
        let raw = String::from("nested/file");
        let suffix = GatPathRef::parse_canonical(&raw).unwrap();
        assert_eq!(suffix.as_str().as_ptr(), raw.as_ptr());
        assert_eq!(
            GatPath::parse_canonical("base")
                .unwrap()
                .join_rel(suffix)
                .as_str(),
            "base/nested/file"
        );
        assert_eq!(
            std::mem::size_of::<GatPathRef<'_>>(),
            std::mem::size_of::<&str>()
        );
    }

    #[test]
    fn canonical_equivalent_spellings_normalize_identically() {
        for input in ["data/a.bin", "./data/a.bin", "data//a.bin", "data\\a.bin"] {
            assert_eq!(normalized(input), "data/a.bin");
        }
    }

    #[test]
    fn subpath_root_aliases_collapse_to_root() {
        assert_eq!(GatSubpath::normalize(".").unwrap(), GatSubpath::Root);
        assert_eq!(GatSubpath::normalize("./").unwrap(), GatSubpath::Root);
        assert_eq!(GatSubpath::normalize("././").unwrap(), GatSubpath::Root);
        assert_eq!(GatSubpath::normalize("").unwrap(), GatSubpath::Root);
        assert_eq!(GatSubpath::default(), GatSubpath::Root);
    }

    #[test]
    fn subpath_trailing_separator_and_dot_prefix_are_insignificant() {
        let data = GatSubpath::Path(GatPath::parse_canonical("data").unwrap());
        for input in ["data", "data/", "./data/"] {
            assert_eq!(GatSubpath::normalize(input).unwrap(), data);
        }
    }

    #[test]
    fn subpath_rejections_keep_their_typed_variants() {
        assert!(matches!(
            GatSubpath::normalize("..").unwrap_err(),
            LexicalPathError::ParentTraversal { .. }
        ));
        assert!(matches!(
            GatSubpath::normalize("/etc/passwd").unwrap_err(),
            LexicalPathError::NotRelative { .. }
        ));
    }

    #[test]
    fn repeated_root_forms_are_rejected_instead_of_collapsing_to_root() {
        for input in ["/", "//", "////"] {
            assert!(
                GatSubpath::normalize(input).is_err(),
                "{input:?} should be rejected"
            );
        }
    }

    #[test]
    fn rooted_and_unc_forms_are_rejected_on_every_host() {
        for input in ["//server/share", "\\\\server\\share", "\\foo", "/foo"] {
            assert!(
                normalize_relative_path(input).is_err(),
                "{input:?} should be rejected"
            );
        }
    }

    /// Gat path identity is host-independent; path *materializability* is
    /// host-dependent. A leading segment that merely looks
    /// like a Windows drive letter is not given special lexical meaning:
    /// `C:foo` and canonical `C:/foo` are ordinary, valid Gat paths, and a
    /// `C:\foo` spelling normalizes to `C:/foo` like any other backslash
    /// input.
    #[test]
    fn windows_drive_like_segments_are_ordinary_path_segments() {
        for (input, expected) in [
            ("C:foo", "C:foo"),
            ("C:/foo", "C:/foo"),
            // hygiene-ok: pure string literal exercising backslash normalization; no real Windows path is touched.
            ("C:\\foo", "C:/foo"),
            ("dir/C:foo", "dir/C:foo"),
            ("dir/a:b.txt", "dir/a:b.txt"),
            ("dir\\C:foo", "dir/C:foo"),
        ] {
            assert_eq!(normalized(input), expected);
        }
    }

    #[test]
    fn parent_traversal_is_rejected_with_any_separator_spelling() {
        for input in [
            "../secret",
            "data/../../secret",
            "data\\..\\..\\secret",
            "data/..\\secret",
        ] {
            assert!(
                normalize_relative_path(input).is_err(),
                "{input:?} should be rejected"
            );
        }
    }

    #[test]
    fn normalization_is_idempotent_for_canonical_paths() {
        for input in ["a.bin", "data/a.bin", "deep/nested/file.onnx"] {
            assert_eq!(normalized(input), input);
        }
    }

    #[test]
    fn subpath_paths_are_always_canonical_and_non_empty() {
        for (input, expected) in [
            ("data", "data"),
            ("data/", "data"),
            ("./data/a.bin", "data/a.bin"),
            ("data\\nested\\model.onnx", "data/nested/model.onnx"),
        ] {
            match GatSubpath::normalize(input).unwrap() {
                GatSubpath::Path(path) => {
                    let path = path.as_str();
                    assert_eq!(path, expected);
                    assert!(!path.is_empty());
                    assert!(!path.starts_with('/'));
                    assert!(!path.ends_with('/'));
                    assert!(!path.contains('\\'));
                }
                GatSubpath::Root => panic!("expected a canonical path for {input:?}"),
            }
        }
    }

    #[test]
    fn normalize_lexical_canonicalizes_separators_and_dot_segments() {
        assert_eq!(
            normalize_lexical("./data\\**\\*.bin").unwrap(),
            "data/**/*.bin"
        );
    }

    #[test]
    fn normalize_lexical_rejects_rooted_and_parent_patterns() {
        for input in ["/**/*.bin", "\\**\\*.bin", "../*.bin"] {
            assert!(
                normalize_lexical(input).is_err(),
                "{input:?} should be rejected"
            );
        }
    }

    #[test]
    fn normalize_lexical_accepts_a_windows_drive_like_leading_segment() {
        assert_eq!(normalize_lexical("C:*.bin").unwrap(), "C:*.bin");
    }

    // Variant-level assertions.

    #[test]
    fn errors_are_distinguishable_by_variant() {
        assert!(matches!(
            normalize_relative_path("/etc/passwd").unwrap_err(),
            LexicalPathError::NotRelative { .. }
        ));
        assert!(matches!(
            normalize_relative_path("../secret").unwrap_err(),
            LexicalPathError::ParentTraversal { .. }
        ));
    }

    // A Failure-mapping test for `LexicalPathError::EmptyPath` lives in
    // `src/error/map/lexical_path.rs` instead of here, since `Failure` is
    // a root-crate-only concept that this pure gat-core module
    // intentionally does not depend on.
}
