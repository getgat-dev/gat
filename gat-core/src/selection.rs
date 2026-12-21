//! Resolved path matching shared by CLI and configured selections.
//!
//! Every selection-aware command (`status`, `ls-files`, `diff`, `push`,
//! `fetch`, `pull`, `sync`, and `mount add`) selects tracked paths the
//! same way:
//!
//! ```text
//! CLI or configuration input
//!         ↓ normalize/parse at its input boundary
//!         ↓ resolve defaults in command orchestration
//! Selection { scope, filter }
//!         ↓
//! selection.matches(path)
//! ```
//!
//! A [`Selection`] pairs a [`GatSubpath`] scope (the `--path` subtree, `.` meaning
//! the root selection) with an include/exclude `GlobFilter` evaluated
//! **relative to that scope**. Commands never re-implement path-scope + glob
//! matching: they receive one [`Selection`] and call [`Selection::matches`],
//! so `status`, `ls-files`, the transfer commands, `sync`, and mount import
//! cannot drift semantically.
//!
//! `git.ignore_patterns` deliberately stays separate (see
//! [`crate::config::GitConfig`]) because it uses Git-ignore
//! semantics rather than these Gat selection-glob semantics.

use crate::globs::{GatGlobPattern, GlobFilter};
use crate::lexical_path::GatSubpath;

/// Candidate paths for a desired-state scan. A subtree includes the named
/// path and its descendants. A lexical prefix may end inside a component.
/// The caller still applies its predicate to every candidate.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DesiredScope<'a> {
    Any,
    Subtree(&'a crate::lexical_path::GatPath),
    Prefix(&'a str),
    Exact(&'a str),
}

/// A validated path selection: a scope plus an include/exclude filter
/// matched relative to that scope. Input boundaries normalize paths and compile
/// patterns before construction. Configuration precedence belongs in command
/// orchestration; engine APIs receive only this resolved predicate.
#[derive(Clone, Debug, Default)]
pub struct Selection {
    scope: GatSubpath,
    filter: GlobFilter,
}

impl Selection {
    /// Build a selection from an already-normalized scope and already-
    /// compiled patterns. Ownership moves into the selection without
    /// recompilation or an intermediate vector clone.
    #[must_use]
    pub const fn from_scope_patterns(
        scope: GatSubpath,
        include: Vec<GatGlobPattern>,
        exclude: Vec<GatGlobPattern>,
    ) -> Self {
        Self {
            scope,
            filter: GlobFilter::from_patterns(include, exclude),
        }
    }

    /// Select the whole repository without consulting configured defaults.
    #[must_use]
    pub fn root() -> Self {
        Self::default()
    }

    /// The normalised scope path (`None` for the repository root), for
    /// callers that narrow by scope separately before applying the filter
    /// (e.g. `gat.lock` streaming with a `SQLite` lexical range, or
    /// content-addressed object selection). The include/exclude filter must
    /// still be applied via [`Selection::matches`].
    #[must_use]
    pub const fn scope_path(&self) -> Option<&crate::lexical_path::GatPath> {
        match &self.scope {
            GatSubpath::Root => None,
            GatSubpath::Path(s) => Some(s),
        }
    }

    /// Whether this selection restricts nothing at all: root scope and an
    /// unrestricted include/exclude filter. Lets a caller skip per-path
    /// matching entirely on the common, unrestricted path.
    #[must_use]
    pub const fn is_unrestricted(&self) -> bool {
        matches!(self.scope, GatSubpath::Root) && !self.has_globs()
    }

    /// Whether a row already known to be in scope still needs glob matching.
    #[must_use]
    pub(crate) const fn has_globs(&self) -> bool {
        !self.filter.is_unrestricted()
    }

    #[must_use]
    pub fn include_globs(&self) -> &[GatGlobPattern] {
        self.filter.include_globs()
    }

    /// Literal directories whose descendants are all excluded by a
    /// trailing recursive glob. Names are relative to this selection's
    /// scope. The directory itself may still be a selected file.
    pub fn excluded_subtrees(&self) -> impl Iterator<Item = &str> {
        self.filter.excluded_subtrees()
    }

    /// The scope path when no include/exclude glob narrows it, so the scope
    /// alone decides which rows are selected.
    #[must_use]
    pub const fn exact_scope_path(&self) -> Option<&crate::lexical_path::GatPath> {
        if self.has_globs() {
            None
        } else {
            self.scope_path()
        }
    }

    /// Whether `candidate` (a canonical, root-relative tracked path) is
    /// selected: it must fall under the scope, and its path *relative to
    /// that scope* must satisfy the include/exclude filter (empty include
    /// matches everything; exclude always wins).
    #[must_use]
    pub fn matches(&self, candidate: &crate::lexical_path::GatPath) -> bool {
        self.matches_str(candidate.as_str())
    }

    /// Match certified lock-row text before allocating an owned
    /// [`GatPath`](crate::lexical_path::GatPath) or [`crate::lock::Entry`],
    /// as in [`crate::lock::validated::ValidatedLockFile::rows`].
    #[must_use]
    pub fn matches_str(&self, candidate: &str) -> bool {
        self.selected_relative_str(candidate).is_some()
    }

    /// Return the selected path relative to the scope for reparenting.
    /// An exact file match maps to the destination root. Excluded and
    /// out-of-scope paths return `None`.
    #[must_use]
    pub fn selected_relative<'a>(
        &self,
        candidate: crate::lexical_path::GatPathRef<'a>,
    ) -> Option<crate::lexical_path::GatSubpathRef<'a>> {
        self.selected_relative_str(candidate.as_str())
            .map(crate::lexical_path::GatSubpathRef::from_relative)
    }

    /// The portion of `candidate` relative to the scope, if `candidate` is
    /// in scope. Root scope yields the whole path; an exact-file scope
    /// yields the empty string (matched by an empty include); a directory
    /// scope yields the path beneath it.
    fn selected_relative_str<'a>(&self, candidate: &'a str) -> Option<&'a str> {
        match &self.scope {
            GatSubpath::Root => Some(candidate),
            GatSubpath::Path(scope) => {
                crate::lexical_path::relative_path(candidate, scope.as_str())
            }
        }
        .filter(|relative| self.filter.matches(relative))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::globs::GatGlobPattern;
    use std::path::Path;

    fn gp(path: &str) -> crate::lexical_path::GatPath {
        crate::lexical_path::GatPath::parse_canonical(path).unwrap()
    }

    fn sel(path: Option<&str>, include: &[&str], exclude: &[&str]) -> Selection {
        let scope = path
            .map(Path::new)
            .map(GatSubpath::normalize)
            .transpose()
            .unwrap()
            .unwrap_or(GatSubpath::Root);
        let include = include
            .iter()
            .map(|pattern| GatGlobPattern::parse(pattern))
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        let exclude = exclude
            .iter()
            .map(|pattern| GatGlobPattern::parse(pattern))
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        Selection::from_scope_patterns(scope, include, exclude)
    }

    // Table-driven semantic coverage: root/nested path, include-only,
    // exclude-only, include+exclude, exclude-wins, and path-relative
    // matching all resolve through the one `Selection::matches` path.
    #[test]
    fn selection_semantics_table() {
        struct Case {
            name: &'static str,
            path: Option<&'static str>,
            include: &'static [&'static str],
            exclude: &'static [&'static str],
            matches: &'static [&'static str],
            rejects: &'static [&'static str],
        }
        let cases = [
            Case {
                name: "root selects everything",
                path: None,
                include: &[],
                exclude: &[],
                matches: &["a.bin", "data/b.bin", "deep/nested/c.bin"],
                rejects: &[],
            },
            Case {
                name: "dot is the root selection",
                path: Some("."),
                include: &[],
                exclude: &[],
                matches: &["a.bin", "data/b.bin"],
                rejects: &[],
            },
            Case {
                name: "nested path scope",
                path: Some("data"),
                include: &[],
                exclude: &[],
                matches: &["data", "data/b.bin", "data/nested/c.bin"],
                rejects: &["a.bin", "data.bin", "database/x.bin"],
            },
            Case {
                name: "include-only at root",
                path: None,
                include: &["**/*.onnx"],
                exclude: &[],
                matches: &["models/a.onnx", "a.onnx"],
                rejects: &["models/a.bin"],
            },
            Case {
                name: "exclude-only at root",
                path: None,
                include: &[],
                exclude: &["tests/**"],
                matches: &["models/a.onnx"],
                rejects: &["tests/a.onnx"],
            },
            Case {
                name: "include+exclude, exclude wins",
                path: None,
                include: &["**/*.onnx"],
                exclude: &["tests/**"],
                matches: &["models/a.onnx"],
                rejects: &["tests/a.onnx", "models/a.bin"],
            },
            Case {
                name: "globs are relative to the path scope",
                path: Some("data"),
                include: &["*.onnx"],
                exclude: &["skip/**"],
                // Matching is on the path *relative to* `data`, and Gat globs
                // are component-aware: `*.onnx` matches only the immediate
                // child `a.onnx`, not `nested/a.onnx`.
                matches: &["data/a.onnx"],
                rejects: &[
                    "data/a.bin",
                    "data/nested/a.onnx",
                    "data/skip/x.onnx",
                    "a.onnx",
                ],
            },
        ];
        for case in cases {
            let selection = sel(case.path, case.include, case.exclude);
            for m in case.matches {
                assert!(selection.selected_relative(gp(m).as_borrowed()).is_some());
                assert!(
                    selection.matches(&gp(m)),
                    "{}: expected match for {m}",
                    case.name
                );
            }
            for r in case.rejects {
                assert!(selection.selected_relative(gp(r).as_borrowed()).is_none());
                assert!(
                    !selection.matches(&gp(r)),
                    "{}: expected reject for {r}",
                    case.name
                );
            }
        }
    }

    #[test]
    fn root_selection_is_unrestricted() {
        assert!(Selection::root().is_unrestricted());
        assert!(sel(Some("."), &[], &[]).is_unrestricted());
        assert!(!sel(Some("data"), &[], &[]).is_unrestricted());
        assert!(!sel(None, &["*.bin"], &[]).is_unrestricted());
    }

    #[test]
    fn scope_path_is_none_for_root_and_some_for_nested() {
        assert_eq!(sel(Some("."), &[], &[]).scope_path(), None);
        assert_eq!(sel(None, &[], &[]).scope_path(), None);
        assert_eq!(
            sel(Some("data/models"), &[], &[]).scope_path(),
            Some(&gp("data/models"))
        );
    }

    #[test]
    fn recursive_globs_match_nested_paths_relative_to_scope() {
        let selection = sel(Some("data"), &["**/*.onnx"], &[]);
        assert!(selection.matches(&gp("data/a.onnx")));
        assert!(selection.matches(&gp("data/nested/a.onnx")));
        assert!(selection.matches(&gp("data/deep/nested/a.onnx")));
        assert!(!selection.matches(&gp("other/a.onnx")));
    }

    #[test]
    fn backslash_globs_are_normalized_relative_to_scope() {
        let selection = sel(Some(r".\data"), &[r"nested\*.onnx"], &[]);
        assert!(selection.matches(&gp("data/nested/a.onnx")));
        assert!(!selection.matches(&gp("data/nested/deep/a.onnx")));
    }
}
