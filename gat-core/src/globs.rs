//! Shared include/exclude glob-pattern matching, used everywhere a
//! `gat.lock`-style root-relative path needs to be selected by a set of
//! user-supplied globs: `gat mount add`'s `--include`/`--exclude`, and
//! the shared `selections.<name>.include`/`selections.<name>.exclude` defaults.

use crate::lexical_path::{GatPath, LexicalPathError};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::sync::{Arc, OnceLock};

/// A user-supplied `--include`/`--exclude` glob pattern is not usable,
/// either because it fails the same lexical checks as any other Gat path
/// (see [`LexicalPathError`]) or because the glob syntax itself (the part
/// after lexical normalization -- `*`, `?`, `[...]`, ...) is malformed.
///
/// Deliberately keeps the offending `pattern` alongside each variant (not
/// just the underlying parser error) so a caller/diagnostic can name
/// *which* of possibly several `--include`/`--exclude` values was
/// rejected, without re-deriving it from the technical source.
#[derive(Debug, thiserror::Error)]
pub enum GlobError {
    /// The pattern fails Gat's lexical path rules (rooted, contains `..`,
    /// names the root, ...), checked before glob syntax is even considered.
    #[error("`{pattern}` is not a valid path pattern")]
    InvalidLexicalSyntax {
        pattern: String,
        #[source]
        source: LexicalPathError,
    },
    /// The pattern is lexically fine but its glob syntax (metacharacters,
    /// character classes, ...) does not parse.
    #[error("`{pattern}` is not a valid glob pattern")]
    InvalidGlobSyntax {
        pattern: String,
        #[source]
        source: glob::PatternError,
    },
}

pub type Result<T> = std::result::Result<T, GlobError>;

/// Characters that make a Gat path a wildcard glob rather than a literal.
pub(crate) const GLOB_METACHARACTERS: [char; 3] = ['*', '?', '['];

/// Whether a normalized path argument contains glob metacharacters, making it
/// a wildcard selector rather than a literal path.
#[must_use]
pub(crate) fn has_glob_metacharacters(s: &str) -> bool {
    s.contains(GLOB_METACHARACTERS)
}

/// Escapes `text` so [`GatGlobPattern`] matches it literally, character for
/// character. The escape belongs to the same engine that compiles patterns;
/// never hand-roll another.
pub(crate) fn escape_literal(text: &str) -> String {
    glob::Pattern::escape(text)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GlobBound<'a> {
    Any,
    Prefix(&'a str),
    Exact(&'a str),
}

impl<'a> GlobBound<'a> {
    /// The text every match starts with: all of an exact pattern, nothing
    /// of one that opens with a wildcard.
    #[must_use]
    pub const fn literal_prefix(self) -> &'a str {
        match self {
            Self::Any => "",
            Self::Prefix(prefix) | Self::Exact(prefix) => prefix,
        }
    }
}

/// A normalized, validated, and compiled Gat `--include`/`--exclude` glob
/// pattern: the same lexical checks any other Gat path goes through
/// (rooted, `..`, non-UTF-8, ...). Patterns with metacharacters are
/// compiled once. Literal patterns match the canonical text directly.
///
/// The heavier state (normalized text, first-meta index, compiled
/// matcher) lives behind an `Arc`, so [`Clone`] is a cheap refcount bump
/// -- config structs, `Selection`, and `GlobFilter` can all hold/clone
/// this type freely without recompiling or re-validating anything.
/// `PartialEq`/`Eq`/`PartialOrd`/`Ord`/`Hash` are implemented over the
/// normalized text alone, independent of compiled matcher state and lazy
/// directory-prefix caches.
///
/// Serialized as a scalar YAML string (the normalized text) wherever it's
/// persisted in `gat.yaml` (`selections.<name>.include`/`selections.<name>.exclude`,
/// `mounts.<name>.include`/`exclude`); deserializing re-validates and
/// recompiles, the same as [`Self::parse`].
#[derive(Clone, Debug)]
pub struct GatGlobPattern(Arc<GatGlobPatternInner>);

#[derive(Debug)]
struct GatGlobPatternInner {
    normalized: String,
    wildcard: Option<WildcardPattern>,
}

#[derive(Debug)]
struct WildcardPattern {
    first_meta: usize,
    suffix_start: usize,
    compiled: glob::Pattern,
    directory_prefixes: OnceLock<Vec<glob::Pattern>>,
}

impl GatGlobPattern {
    /// Normalize the pattern and compile its wildcard matcher when needed.
    pub fn parse(pattern: &str) -> Result<Self> {
        let normalized =
            GatPath::normalize(pattern).map_err(|source| GlobError::InvalidLexicalSyntax {
                pattern: pattern.to_string(),
                source,
            })?;
        Self::from_path(&normalized)
    }

    /// Compile glob syntax from a validated canonical path without repeating
    /// lexical normalization. Wildcards in `path` are interpreted as glob syntax.
    /// Invalid glob syntax still returns an error.
    pub(crate) fn from_path(path: &GatPath) -> Result<Self> {
        Self::from_normalized(path.to_string())
    }

    fn from_normalized(normalized: String) -> Result<Self> {
        let wildcard = if let Some(first_meta) = normalized.find(GLOB_METACHARACTERS) {
            let compiled =
                glob::Pattern::new(&normalized).map_err(|source| GlobError::InvalidGlobSyntax {
                    pattern: normalized.clone(),
                    source,
                })?;
            // A recursive wildcard can match zero directories, so keep
            // only the literal suffix of the final component. A closing
            // bracket ends a class or shortens the bound safely.
            let suffix_start = normalized.rfind(['/', '*', '?', ']']).map_or(0, |i| i + 1);
            Some(WildcardPattern {
                first_meta,
                suffix_start,
                compiled,
                directory_prefixes: OnceLock::new(),
            })
        } else {
            None
        };
        Ok(Self(Arc::new(GatGlobPatternInner {
            normalized,
            wildcard,
        })))
    }

    /// The normalized Gat pattern text.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0.normalized
    }

    /// Whether this pattern matches the already-canonical Gat path `path`.
    #[must_use]
    pub fn matches(&self, path: &str) -> bool {
        match &self.0.wildcard {
            Some(wildcard) => {
                let pattern = self.as_str();
                let prefix = &pattern[..wildcard.first_meta];
                let suffix = &pattern[wildcard.suffix_start..];
                (prefix.is_empty() || path.starts_with(prefix))
                    && (suffix.is_empty() || path.ends_with(suffix))
                    && wildcard.compiled.matches_with(path, match_options())
            }
            None => self.as_str() == path,
        }
    }

    /// Whether a descendant of this canonical directory could match the glob.
    /// Unlike the lexical candidate bound, this matches complete directory
    /// components, including recursive `**`, without inspecting their contents.
    #[must_use]
    pub fn can_match_descendant(&self, directory: &str) -> bool {
        if directory.is_empty() {
            return true;
        }
        let Some(wildcard) = &self.0.wildcard else {
            return self
                .as_str()
                .strip_prefix(directory)
                .is_some_and(|suffix| suffix.starts_with('/'));
        };
        let prefixes = wildcard.directory_prefixes.get_or_init(|| {
            self.as_str()
                .match_indices('/')
                // A separator inside a character class is not a component
                // boundary; its incomplete prefix will not compile.
                .filter_map(|(index, _)| glob::Pattern::new(&self.as_str()[..index]).ok())
                .collect()
        });
        prefixes
            .iter()
            .any(|prefix| prefix.matches_with(directory, match_options()))
            || (self.as_str().rsplit('/').next() == Some("**")
                && wildcard.compiled.matches_with(directory, match_options()))
    }

    /// The safe lexical candidate bound for this pattern:
    /// - `Any`: first character is a glob metacharacter;
    /// - `Prefix`: fixed text before the first metacharacter;
    /// - `Exact`: no metacharacter at all.
    #[must_use]
    pub fn bound(&self) -> GlobBound<'_> {
        match self.0.wildcard.as_ref().map(|wildcard| wildcard.first_meta) {
            None => GlobBound::Exact(self.0.normalized.as_str()),
            Some(0) => GlobBound::Any,
            Some(n) => GlobBound::Prefix(&self.0.normalized[..n]),
        }
    }
}

impl PartialEq for GatGlobPattern {
    fn eq(&self, other: &Self) -> bool {
        self.0.normalized == other.0.normalized
    }
}

impl Eq for GatGlobPattern {}

impl PartialOrd for GatGlobPattern {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for GatGlobPattern {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.0.normalized.cmp(&other.0.normalized)
    }
}

impl std::hash::Hash for GatGlobPattern {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.0.normalized.hash(state);
    }
}

impl std::fmt::Display for GatGlobPattern {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0.normalized)
    }
}

impl AsRef<str> for GatGlobPattern {
    fn as_ref(&self) -> &str {
        &self.0.normalized
    }
}

impl Serialize for GatGlobPattern {
    fn serialize<S>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(&self.0.normalized)
    }
}

impl<'de> Deserialize<'de> for GatGlobPattern {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let raw = String::deserialize(deserializer)?;
        Self::parse(&raw).map_err(serde::de::Error::custom)
    }
}

/// Shared match options for every Gat glob engine: case-sensitive and
/// component-aware (`*`, `?`, and character classes never cross `/`, while
/// `**` still spans zero or more path components).
const fn match_options() -> glob::MatchOptions {
    glob::MatchOptions {
        case_sensitive: true,
        require_literal_separator: true,
        require_literal_leading_dot: false,
    }
}

/// Keep the original order for query planning. Index only large lists, and
/// only when a candidate actually reaches the residual filter.
#[derive(Clone, Debug, Default)]
struct PatternSet {
    patterns: Vec<GatGlobPattern>,
    index: OnceLock<Arc<PatternIndex>>,
}

#[derive(Debug)]
struct PatternIndex {
    literals: Vec<usize>,
    wildcards: Vec<usize>,
}

impl PatternSet {
    const fn new(patterns: Vec<GatGlobPattern>) -> Self {
        Self {
            patterns,
            index: OnceLock::new(),
        }
    }

    fn matches(&self, path: &str) -> bool {
        if self.patterns.len() <= 16 {
            return self.patterns.iter().any(|pattern| pattern.matches(path));
        }
        self.matches_indexed(path)
    }

    fn matches_indexed(&self, path: &str) -> bool {
        let patterns = &self.patterns;
        let index = self.index.get_or_init(|| {
            let (mut literals, wildcards): (Vec<_>, Vec<_>) = (0..patterns.len())
                .partition(|&i| matches!(patterns[i].bound(), GlobBound::Exact(_)));
            literals.sort_unstable_by_key(|&i| patterns[i].as_str());
            Arc::new(PatternIndex {
                literals,
                wildcards,
            })
        });
        index
            .literals
            .binary_search_by_key(&path, |&i| patterns[i].as_str())
            .is_ok()
            || index.wildcards.iter().any(|&i| patterns[i].matches(path))
    }
}

/// A compiled set of include/exclude patterns evaluated relative to a scope.
#[derive(Clone, Debug, Default)]
pub(crate) struct GlobFilter {
    include: PatternSet,
    exclude: PatternSet,
}

impl GlobFilter {
    pub(crate) const fn from_patterns(
        include: Vec<GatGlobPattern>,
        exclude: Vec<GatGlobPattern>,
    ) -> Self {
        Self {
            include: PatternSet::new(include),
            exclude: PatternSet::new(exclude),
        }
    }

    /// Whether `rel_path` is selected: everything matches when `include`
    /// is empty, otherwise only paths matching some `include` pattern;
    /// `exclude` always wins over `include`.
    pub fn matches(&self, rel_path: &str) -> bool {
        if !self.include.patterns.is_empty() && !self.include.matches(rel_path) {
            return false;
        }
        !self.exclude.matches(rel_path)
    }

    /// Whether this filter selects everything unconditionally (no
    /// `include`/`exclude` patterns at all) -- lets a caller skip building
    /// a [`GlobFilter`] (or calling [`Self::matches`] per path) entirely
    /// on the common, unrestricted path.
    pub const fn is_unrestricted(&self) -> bool {
        self.include.patterns.is_empty() && self.exclude.patterns.is_empty()
    }

    pub(crate) fn include_globs(&self) -> &[GatGlobPattern] {
        &self.include.patterns
    }

    pub(crate) fn excluded_subtrees(&self) -> impl Iterator<Item = &str> {
        self.exclude
            .patterns
            .iter()
            .filter_map(|pattern| match pattern.bound() {
                GlobBound::Prefix(prefix)
                    if pattern.as_str().strip_prefix(prefix) == Some("**") =>
                {
                    prefix.strip_suffix('/')
                }
                _ => None,
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn literal_bounds_preserve_compiled_glob_semantics() {
        for pattern in [
            "**/file",
            "x/**/file",
            "dir/**",
            "dir/file*",
            "f*e",
            "**/file*",
            "**/*.bin",
            "*.bin",
            "dir/*.é",
            "a[bc]d",
            "a[]b]d",
            "[[]?.bin",
            "[!]a]d",
            "a?]d",
            "**",
        ] {
            let glob = GatGlobPattern::parse(pattern).unwrap();
            let compiled = glob::Pattern::new(pattern).unwrap();
            for path in [
                "",
                "file",
                "x/file",
                "x/y/file",
                "dir",
                "dir/file",
                "dir/file.bin",
                "dir/sub/file.bin",
                "afile",
                "file.bin",
                ".bin",
                "x/file.bin",
                "dir/a.é",
                "abd",
                "a]d",
                "[x.bin",
                "bd",
                "ax]d",
                "x/y",
            ] {
                assert_eq!(
                    glob.matches(path),
                    compiled.matches_with(path, match_options()),
                    "{pattern} against {path}"
                );
            }
        }
    }

    #[test]
    fn large_mixed_filters_match_linear_evaluation_and_preserve_order() {
        let patterns = |extra: [&str; 3]| {
            (0..64)
                .rev()
                .map(|i| GatGlobPattern::parse(&format!("data/{i}")).unwrap())
                .chain(extra.map(|p| GatGlobPattern::parse(p).unwrap()))
                .collect::<Vec<_>>()
        };
        let include = patterns(["**/*.bin", "日本/α", "data/1"]);
        let exclude = patterns(["tmp/**", "data/x.bin", "other"]);
        let filter = GlobFilter::from_patterns(include.clone(), exclude.clone());
        for path in [
            "data/1",
            "data/64",
            "日本/α",
            "tmp/x.bin",
            "data/x.bin",
            "x.bin",
            "other",
        ] {
            let expected =
                include.iter().any(|p| p.matches(path)) && !exclude.iter().any(|p| p.matches(path));
            assert_eq!(filter.matches(path), expected, "{path}");
        }
        assert_eq!(filter.include_globs(), include);
    }

    #[test]
    fn has_glob_metacharacters_detects_wildcards() {
        assert!(has_glob_metacharacters("*.bin"));
        assert!(has_glob_metacharacters("file?.bin"));
        assert!(has_glob_metacharacters("file[1].bin"));
        assert!(!has_glob_metacharacters("data/plain.bin"));
    }

    #[test]
    fn empty_filter_selects_everything() {
        let filter = GlobFilter::from_patterns(Vec::new(), Vec::new());
        assert!(filter.is_unrestricted());
        assert!(filter.matches("anything/at/all.bin"));
    }

    #[test]
    fn include_restricts_to_matching_paths_only() {
        let filter = GlobFilter::from_patterns(
            vec![GatGlobPattern::parse("**/*.onnx").unwrap()],
            Vec::new(),
        );
        assert!(!filter.is_unrestricted());
        assert!(filter.matches("models/a.onnx"));
        assert!(!filter.matches("models/a.bin"));
    }

    #[test]
    fn exclude_always_wins_over_include() {
        let filter = GlobFilter::from_patterns(
            vec![GatGlobPattern::parse("**/*.onnx").unwrap()],
            vec![GatGlobPattern::parse("tests/**").unwrap()],
        );
        assert!(filter.matches("models/a.onnx"));
        assert!(!filter.matches("tests/a.onnx"));
    }

    #[test]
    fn exclude_with_no_include_excludes_from_everything() {
        let filter =
            GlobFilter::from_patterns(Vec::new(), vec![GatGlobPattern::parse("tests/**").unwrap()]);
        assert!(filter.matches("models/a.onnx"));
        assert!(!filter.matches("tests/a.onnx"));
    }

    #[test]
    fn rooted_or_parent_traversing_pattern_is_a_lexical_syntax_variant() {
        let rooted = GatGlobPattern::parse("/etc/passwd").unwrap_err();
        assert!(matches!(rooted, GlobError::InvalidLexicalSyntax { .. }));

        let traversal = GatGlobPattern::parse("../*.bin").unwrap_err();
        assert!(matches!(traversal, GlobError::InvalidLexicalSyntax { .. }));
    }

    #[test]
    fn a_pattern_naming_the_root_is_rejected_because_it_could_match_nothing() {
        for raw in ["", ".", "./", ".//."] {
            assert!(
                matches!(
                    GatGlobPattern::parse(raw),
                    Err(GlobError::InvalidLexicalSyntax {
                        source: LexicalPathError::EmptyPath { .. },
                        ..
                    })
                ),
                "{raw:?}"
            );
        }
    }

    // Failure-mapping tests ensure parser-library wording never leaks into
    // rendered failures. They live at the root-crate boundary because
    // `Failure` is not a `gat-core` concept.

    #[test]
    fn compile_from_path_matches_normalized_text() {
        let via_compile = GatGlobPattern::parse("data/**/*.bin").unwrap();
        let via_normalized = GatGlobPattern::from_path(
            &crate::lexical_path::GatPath::parse_canonical("data/**/*.bin").unwrap(),
        )
        .unwrap();
        assert_eq!(via_compile.as_str(), via_normalized.as_str());
        assert!(via_normalized.matches("data/deep/a.bin"));
        assert_eq!(via_compile.bound(), via_normalized.bound());
    }

    #[test]
    fn compile_from_path_still_rejects_invalid_glob_syntax() {
        let path = crate::lexical_path::GatPath::parse_canonical("data/[").unwrap();
        assert!(matches!(
            GatGlobPattern::from_path(&path),
            Err(GlobError::InvalidGlobSyntax { .. })
        ));
    }

    #[test]
    fn single_star_is_non_recursive_but_double_star_is_recursive() {
        let flat = GatGlobPattern::parse("*.bin").unwrap();
        let recursive = GatGlobPattern::parse("**/*.bin").unwrap();

        assert!(flat.matches("a.bin"));
        assert!(!flat.matches("data/a.bin"));
        assert!(recursive.matches("a.bin"));
        assert!(recursive.matches("data/a.bin"));
        assert!(recursive.matches("data/deep/a.bin"));
    }

    #[test]
    fn question_mark_and_character_classes_are_component_aware() {
        let question = GatGlobPattern::parse("data/file-?.bin").unwrap();
        let classes = GatGlobPattern::parse("data/file-[ab].bin").unwrap();

        assert!(question.matches("data/file-a.bin"));
        assert!(!question.matches("data/nested/file-a.bin"));
        assert!(classes.matches("data/file-a.bin"));
        assert!(classes.matches("data/file-b.bin"));
        assert!(!classes.matches("data/file-c.bin"));
        assert!(!classes.matches("data/nested/file-a.bin"));
    }

    #[test]
    fn literal_patterns_match_only_their_exact_canonical_path() {
        for literal in ["data/a.bin", "data/a]b.bin", "données/{a}.bin"] {
            let pattern = GatGlobPattern::parse(literal).unwrap();
            assert_eq!(pattern.bound(), GlobBound::Exact(literal));
            assert!(pattern.matches(literal), "{literal:?}");
            assert!(!pattern.matches(&format!("{literal}/child")), "{literal:?}");
            assert!(!pattern.matches(&literal.to_uppercase()), "{literal:?}");
            assert!(
                !pattern.matches(&literal[..literal.len() - 1]),
                "{literal:?}"
            );
        }
    }

    #[test]
    fn matching_is_case_sensitive() {
        let pattern = GatGlobPattern::parse("*.bin").unwrap();
        assert!(pattern.matches("model.bin"));
        assert!(!pattern.matches("MODEL.BIN"));
    }

    #[test]
    fn patterns_normalize_backslashes_and_mixed_separators_once() {
        let pattern = GatGlobPattern::parse(r".\data\**\*.bin").unwrap();
        assert_eq!(pattern.as_str(), "data/**/*.bin");
        assert!(pattern.matches("data/a.bin"));
        assert!(pattern.matches("data/nested/a.bin"));
    }

    #[test]
    fn descendant_matching_respects_complete_components_and_recursive_globs() {
        for (pattern, directory, expected) in [
            ("d?/*.bin", "data", false),
            ("d?/*.bin", "da", true),
            ("d?/*.bin", "da/nested", false),
            ("d[ab]/*.bin", "data", false),
            ("d[ab]/*.bin", "da", true),
            ("d[[]/*.bin", "d[", true),
            ("d*/models/*.bin", "data/other", false),
            ("d*/models/*.bin", "data", true),
            ("d*/models/*.bin", "data/models", true),
            ("*.bin", "data", false),
            ("**/*.bin", "data/nested", true),
            ("d?/**/*.bin", "data", false),
            ("d?/**/*.bin", "da/nested", true),
            ("da/**/models/*.bin", "da/other", true),
            ("da/**", "da", true),
            ("da/**", "da/nested", true),
            ("**", "data/nested", true),
            ("data", "data", false),
            ("données/models/a.bin", "données", true),
            ("données/models/a.bin", "données/models", true),
            ("données/models/a.bin", "données/model", false),
            ("données/models/a.bin", "Données", false),
            ("*.bin", "", true),
            ("D?/*.bin", "da", false),
            ("d?/*.bin", "dé", true),
        ] {
            let glob = GatGlobPattern::parse(pattern).unwrap();
            assert_eq!(
                glob.can_match_descendant(directory),
                expected,
                "{pattern:?} below {directory:?}"
            );
        }
    }

    #[test]
    fn glob_bound_uses_tight_lexical_prefixes() {
        assert_eq!(
            GatGlobPattern::parse(r".\données//./[ab]").unwrap().bound(),
            GlobBound::Prefix("données/")
        );
        assert_eq!(
            GatGlobPattern::parse("*.bin").unwrap().bound(),
            GlobBound::Any
        );
        assert_eq!(
            GatGlobPattern::parse("**/*.bin").unwrap().bound(),
            GlobBound::Any
        );
        assert_eq!(
            GatGlobPattern::parse("model-*.bin").unwrap().bound(),
            GlobBound::Prefix("model-")
        );
        assert_eq!(
            GatGlobPattern::parse("data/*.bin").unwrap().bound(),
            GlobBound::Prefix("data/")
        );
        assert_eq!(
            GatGlobPattern::parse("data/models/**/*.bin")
                .unwrap()
                .bound(),
            GlobBound::Prefix("data/models/")
        );
        assert_eq!(
            GatGlobPattern::parse("data/models/model-?.onnx")
                .unwrap()
                .bound(),
            GlobBound::Prefix("data/models/model-")
        );
        assert_eq!(
            GatGlobPattern::parse("data/a.bin").unwrap().bound(),
            GlobBound::Exact("data/a.bin")
        );
    }

    #[test]
    fn bound_prefix_is_borrowed_from_normalized_text() {
        let glob = GatGlobPattern::parse("data/models/model-?.onnx").unwrap();
        let GlobBound::Prefix(prefix) = glob.bound() else {
            panic!("expected prefix bound");
        };
        let offset = prefix.as_ptr() as usize - glob.as_str().as_ptr() as usize;
        assert_eq!(offset, 0);
        assert_eq!(prefix.len(), "data/models/model-".len());
    }

    #[test]
    fn gat_glob_pattern_parse_normalizes_and_validates() {
        let pattern = GatGlobPattern::parse(r".\data\**\*.bin").unwrap();
        assert_eq!(pattern.as_str(), "data/**/*.bin");
        assert_eq!(pattern.to_string(), "data/**/*.bin");

        let err = GatGlobPattern::parse("[").unwrap_err();
        assert!(matches!(err, GlobError::InvalidGlobSyntax { .. }));

        let err = GatGlobPattern::parse("../escape.bin").unwrap_err();
        assert!(matches!(err, GlobError::InvalidLexicalSyntax { .. }));
    }

    #[test]
    fn cloning_a_pattern_shares_the_compiled_matcher() {
        let pattern = GatGlobPattern::parse("**/*.bin").unwrap();
        let cloned = pattern.clone();
        assert!(Arc::ptr_eq(&pattern.0, &cloned.0));
        assert!(cloned.matches("data/a.bin"));
    }

    #[test]
    fn gat_glob_pattern_serde_round_trips_through_a_plain_yaml_string() {
        let pattern = GatGlobPattern::parse("**/*.bin").unwrap();
        let yaml = yaml_serde::to_string(&pattern).unwrap();
        assert_eq!(yaml.trim(), "'**/*.bin'");
        let back: GatGlobPattern = yaml_serde::from_str(&yaml).unwrap();
        assert_eq!(back, pattern);
    }

    #[test]
    fn gat_glob_pattern_deserialize_rejects_invalid_glob_syntax() {
        let err = yaml_serde::from_str::<GatGlobPattern>("\"[\"").unwrap_err();
        assert!(err.to_string().contains("not a valid glob pattern"));
    }
}
