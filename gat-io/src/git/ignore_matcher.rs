//! Git's ignore-pattern semantics, for any list of patterns: the managed
//! rules Gat reconciles and the `.gatignore` it reads alike.

/// An opaque Git-ignore pattern matcher backed by Gix semantics.
pub struct GitIgnoreMatcher(gix::ignore::Search);

impl GitIgnoreMatcher {
    /// Compile individual rules as they appear inside a managed block.
    pub fn new<'a>(patterns: impl IntoIterator<Item = &'a str>) -> Self {
        // A block starts after its header. A byte order mark in any rule,
        // including the first one, is part of the pattern. Parsing each
        // line as a separate file would strip it.
        let mut block = String::new();
        for line in patterns {
            block.push('\n');
            block.push_str(line);
        }
        Self::from_buffer(&block, ".gitignore")
    }

    pub(crate) fn from_buffer(text: &str, source: &str) -> Self {
        let mut search = gix::ignore::Search::default();
        search
            .add_patterns_buffer(
                text.as_bytes(),
                source,
                None,
                gix::ignore::search::Ignore::default(),
            )
            .expect("without a base directory there is no source path to resolve");
        Self(search)
    }

    /// Whether the root-relative file path `rel` is ignored.
    ///
    /// As in Git, a file below an ignored ancestor directory stays ignored
    /// even when a negated pattern matches the file itself.
    #[must_use]
    pub fn is_ignored(&self, rel: &str) -> bool {
        self.ignored_at(rel).is_some()
    }

    /// What the rules ignore on the way to the file `rel`: the outermost
    /// ignored directory above it, else `rel` itself.
    #[must_use]
    pub fn ignored_at<'a>(&self, rel: &'a str) -> Option<&'a str> {
        self.ignored_above(rel)
            .or_else(|| self.matches(rel, false).then_some(rel))
    }

    /// The outermost ignored directory above `rel`.
    pub(crate) fn ignored_above<'a>(&self, rel: &'a str) -> Option<&'a str> {
        rel.match_indices('/')
            .map(|(end, _)| &rel[..end])
            .find(|directory| self.matches(directory, true))
    }

    /// Whether the last pattern matching the entry `rel` itself ignores it.
    pub(crate) fn matches(&self, rel: &str, directory: bool) -> bool {
        self.0
            .pattern_matching_relative_path(
                gix::bstr::BStr::new(rel.as_bytes()),
                Some(directory),
                gix::glob::pattern::Case::Sensitive,
            )
            .is_some_and(|matched| !matched.pattern.is_negative())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ignore_matcher_follows_git_ancestor_and_negation_semantics() {
        let matcher = GitIgnoreMatcher::new(["build/", "!build/keep.bin", "*.tmp", "!keep.tmp"]);
        for (path, ignored) in [
            ("build/out.bin", true),
            // Git cannot re-include a file below an ignored directory.
            ("build/keep.bin", true),
            ("nested/build/out.bin", true),
            ("build", false),
            ("scratch.tmp", true),
            ("keep.tmp", false),
            ("dir/keep.tmp", false),
            ("src/main.rs", false),
        ] {
            assert_eq!(matcher.is_ignored(path), ignored, "{path}");
        }
    }

    #[test]
    fn negated_ancestor_match_does_not_hide_a_leaf_rule() {
        let matcher = GitIgnoreMatcher::new(["data/*", "!data/keep/", "*.bin"]);
        assert!(!matcher.is_ignored("data/keep/notes.txt"));
        assert!(matcher.is_ignored("data/keep/weights.bin"));
        assert!(matcher.is_ignored("data/other/notes.txt"));
    }

    #[test]
    fn a_byte_order_mark_inside_a_managed_block_is_literal() {
        let matcher = GitIgnoreMatcher::new(["\u{feff}*.bin"]);
        assert!(matcher.is_ignored("\u{feff}a.bin"));
        assert!(!matcher.is_ignored("a.bin"));
    }
}
