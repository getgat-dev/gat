//! The one policy for which rules Gat's managed `.gitignore` block holds:
//!
//! 1. Every tracked path is covered by a rule. A path that none of the
//!    candidate rules covers gets an exact rule of its own.
//! 2. A candidate rule that no tracked path needs is dropped: one that
//!    covers no tracked path, or only paths a broader candidate covers.
//!
//! Candidates are the rules already in the block, one per configured mount
//! and the rules a command proposes for what it just tracked, such as the
//! glob a `gat add` was given. The configured `git.ignore_patterns` are
//! pinned: always written, so a path they cover needs no candidate at all.
//!
//! The root is a directory like any other, only the outermost: a candidate
//! for it covers all there is, so it alone remains.
//!
//! A rule that ignores a directory covers everything below it, which
//! [`Reconciliation::cover`] reports so that the walk over the tracked
//! paths can skip the rest of that directory unread.

use std::borrow::Cow;
use std::collections::HashMap;

use gat_core::git_ignore::{GitIgnorePattern, GitIgnoreRule, GitIgnoreScope};
use gat_core::lexical_path::GatPathRef;
use gat_io::{DesiredWalk, GitIgnoreMatcher};

use super::Result;

/// A candidate only Git's matcher can decide, for paths starting with
/// `prefix`.
struct Pattern<'a> {
    candidate: usize,
    prefix: Cow<'a, str>,
    matcher: GitIgnoreMatcher,
}

/// Candidate rules, and which of them the tracked paths seen so far need.
/// Nothing of a candidate is copied: a block of one rule per tracked file
/// is read where it stands.
pub(super) struct Reconciliation<'a> {
    /// `None` without pinned patterns, the usual case.
    pinned: Option<GitIgnoreMatcher>,
    candidates: &'a [GitIgnoreRule<'a>],
    /// Whether the candidate at the same index covers a tracked path.
    used: Vec<bool>,
    /// The candidate for the root directory, if there is one.
    root: Option<usize>,
    /// Candidates naming one path, by that path.
    named: HashMap<Cow<'a, str>, usize>,
    /// The directory of the last path below no named candidate. Its other
    /// files need no lookup.
    unnamed: String,
    patterns: Vec<Pattern<'a>>,
    /// Rules for the tracked paths no candidate covers.
    uncovered: Vec<GitIgnoreRule<'static>>,
    /// Whether a new rule can cover more than its source path.
    approximated: bool,
}

impl<'a> Reconciliation<'a> {
    fn new(pinned: &[GitIgnorePattern], candidates: &'a [GitIgnoreRule<'a>]) -> Self {
        let mut named = HashMap::with_capacity(candidates.len());
        let mut patterns = Vec::new();
        let mut root = None;
        for (candidate, rule) in candidates.iter().enumerate() {
            match rule.scope() {
                GitIgnoreScope::Root => {
                    root.get_or_insert(candidate);
                }
                GitIgnoreScope::Path(path) => {
                    named.insert(path, candidate);
                }
                GitIgnoreScope::Pattern { prefix } => patterns.push(Pattern {
                    candidate,
                    prefix,
                    matcher: GitIgnoreMatcher::new([rule.as_str()]),
                }),
            }
        }
        Self {
            pinned: (!pinned.is_empty())
                .then(|| GitIgnoreMatcher::new(pinned.iter().map(GitIgnorePattern::as_str))),
            used: vec![false; candidates.len()],
            candidates,
            root,
            named,
            unnamed: String::new(),
            patterns,
            uncovered: Vec::new(),
            approximated: false,
        }
    }

    /// Settle the rules in a single walk, except when an uncovered path
    /// needs a surrogate `?` for LF. Such a rule can make another
    /// file's exact rule redundant, even one visited earlier. Apply the
    /// same coverage policy now so the next sync sees a stable block.
    pub fn reconcile(
        pinned: &[GitIgnorePattern],
        candidates: &'a [GitIgnoreRule<'a>],
        walk: impl Fn(&mut dyn FnMut(GatPathRef<'_>) -> Result<DesiredWalk>) -> Result<()>,
    ) -> Result<Vec<GitIgnoreRule<'a>>> {
        let mut pass = Self::new(pinned, candidates);
        walk(&mut |path| Ok(pass.cover(path)))?;
        let approximated = pass.approximated;
        let mut rules = pass.finish();
        if approximated {
            let mut check = Reconciliation::new(pinned, &rules);
            walk(&mut |path| Ok(check.cover(path)))?;
            let mut used = check.used.into_iter();
            rules.retain(|_| used.next().expect("one use flag per rule"));
        }
        Ok(rules)
    }

    /// Account for the tracked `path` with the broadest rule that covers
    /// it, so that none is kept for what a broader one hides: a pinned
    /// pattern, else the outermost candidate naming a directory above it
    /// (the root first), else every candidate pattern matching it, else
    /// the candidate naming it, else a new rule of its own.
    fn cover(&mut self, path: GatPathRef<'_>) -> DesiredWalk {
        let text = path.as_str();
        let pinned = self.pinned.as_ref();
        if let Some(ignored) = pinned.and_then(|pinned| pinned.ignored_at(text)) {
            return skip_below(path, ignored);
        }
        if let Some(candidate) = self.root {
            self.used[candidate] = true;
            return skip_to(path.ancestors().skip(1).last());
        }
        // `ancestors` runs from the path itself outwards.
        if let Some(parent) = path.ancestors().nth(1)
            && parent.as_str() != self.unnamed
        {
            let above = parent
                .ancestors()
                .filter_map(|ancestor| Some((ancestor, *self.named.get(ancestor.as_str())?)))
                .last();
            if let Some((directory, candidate)) = above {
                self.used[candidate] = true;
                return skip_to(Some(directory));
            }
            parent.as_str().clone_into(&mut self.unnamed);
        }
        let mut outermost: Option<&str> = None;
        for pattern in &self.patterns {
            if !text.starts_with(pattern.prefix.as_ref()) {
                continue;
            }
            let Some(ignored) = pattern.matcher.ignored_at(text) else {
                continue;
            };
            self.used[pattern.candidate] = true;
            if outermost.is_none_or(|other| ignored.len() < other.len()) {
                outermost = Some(ignored);
            }
        }
        if let Some(ignored) = outermost {
            return skip_below(path, ignored);
        }
        if let Some(&candidate) = self.named.get(text) {
            self.used[candidate] = true;
        } else {
            self.approximated |= text.contains('\n');
            self.uncovered.push(GitIgnoreRule::path(path));
        }
        DesiredWalk::Next
    }

    /// The reconciled rules, sorted and unique. Every rule ignores, so
    /// their order means nothing to Git; a canonical one keeps the block
    /// stable and its merges in Git small.
    fn finish(self) -> Vec<GitIgnoreRule<'a>> {
        // Reuse the fallback allocation, especially when rebuilding a
        // missing block where every tracked path needed its own rule.
        let mut rules: Vec<GitIgnoreRule<'a>> = self.uncovered;
        rules.extend(
            self.candidates
                .iter()
                .zip(self.used)
                .filter(|&(_, used)| used)
                .map(|(rule, _)| rule.borrowed()),
        );
        // Two sorted runs, the new rules in walk order and the kept ones,
        // which the stable sort merges instead of sorting afresh.
        rules.sort();
        rules.dedup();
        rules
    }
}

/// How the walk goes on once a rule ignores `ignored`, which is `path` or
/// a directory above it.
fn skip_below(path: GatPathRef<'_>, ignored: &str) -> DesiredWalk {
    skip_to(
        path.ancestors()
            .skip(1)
            .find(|ancestor| ancestor.as_str().len() == ignored.len()),
    )
}

/// Skip everything else below `directory`, where a rule ignores one.
fn skip_to(directory: Option<GatPathRef<'_>>) -> DesiredWalk {
    directory.map_or(DesiredWalk::Next, |directory| {
        DesiredWalk::SkipBelow(directory.to_owned())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use gat_core::lexical_path::GatPath;

    fn reconcile(candidates: &[&str], tracked: &[&str]) -> Vec<String> {
        reconcile_pinned(&[], candidates, tracked)
    }

    /// As a walk that can seek would: nothing below a skipped directory
    /// is offered again.
    fn reconcile_pinned(pinned: &[&str], candidates: &[&str], tracked: &[&str]) -> Vec<String> {
        let pinned: Vec<_> = pinned
            .iter()
            .map(|pattern| GitIgnorePattern::parse(*pattern).unwrap())
            .collect();
        let candidates: Vec<_> = candidates
            .iter()
            .map(|line| GitIgnoreRule::parse(line).unwrap())
            .collect();
        Reconciliation::reconcile(&pinned, &candidates, |visit| {
            let mut skipped: Vec<GatPath> = Vec::new();
            for path in tracked {
                let path = GatPath::parse_canonical(path).unwrap();
                if skipped.iter().any(|directory| path.is_or_under(directory)) {
                    continue;
                }
                if let DesiredWalk::SkipBelow(directory) = visit(path.as_borrowed())? {
                    skipped.push(directory);
                }
            }
            Ok(())
        })
        .unwrap()
        .iter()
        .map(|rule| rule.as_str().to_owned())
        .collect()
    }

    #[test]
    fn an_uncovered_path_gets_an_exact_rule() {
        assert_eq!(
            reconcile(&[], &["b.bin", "data/a[1].bin", "a.bin"]),
            ["/a.bin", "/b.bin", "/data/a\\[1\\].bin"]
        );
    }

    #[test]
    fn a_rule_covering_no_tracked_path_is_dropped() {
        assert_eq!(
            reconcile(
                &["/gone.bin", "/gone/", "/old/*.bin", "/kept.bin"],
                &["kept.bin"]
            ),
            ["/kept.bin"]
        );
        assert!(reconcile(&["/gone.bin"], &[]).is_empty());
    }

    #[test]
    fn a_candidate_covering_a_path_spares_it_an_exact_rule() {
        for candidate in ["/data", "/data/", "/data/**", "/data/*/*.bin", "/**/*.bin"] {
            assert_eq!(
                reconcile(&[candidate], &["data/sub/a.bin", "data/sub/b.bin"]),
                [candidate],
                "{candidate}"
            );
        }
    }

    #[test]
    fn a_rule_names_a_path_or_what_is_below_it_not_its_siblings() {
        assert_eq!(
            reconcile(&["/data", "/model/"], &["data.bin", "model", "datax/a"]),
            ["/data.bin", "/datax/a", "/model"]
        );
    }

    #[test]
    fn the_broadest_candidate_covering_a_path_makes_the_narrower_ones_stale() {
        let tracked = ["data/sub/a.bin"];
        for (candidates, kept) in [
            (
                &["/data", "/data/sub/", "/data/sub/a.bin"][..],
                &["/data"][..],
            ),
            (
                &["/data/sub", "/data/**/*.bin", "/data/sub/a.bin"],
                &["/data/sub"],
            ),
            (
                &["/data/**/*.bin", "/**/a.bin", "/data/sub/a.bin"],
                &["/**/a.bin", "/data/**/*.bin"],
            ),
            (&["/data/sub/a.bin"], &["/data/sub/a.bin"]),
        ] {
            assert_eq!(reconcile(candidates, &tracked), kept, "{candidates:?}");
        }
    }

    #[test]
    fn a_narrower_candidate_stays_for_what_the_broader_one_misses() {
        assert_eq!(
            reconcile(
                &["/data/*.bin", "/data/a.txt", "/data/a.bin"],
                &["data/a.bin", "data/a.txt"]
            ),
            ["/data/*.bin", "/data/a.txt"]
        );
    }

    #[test]
    fn a_wildcard_rule_covers_only_what_git_would_ignore() {
        assert_eq!(
            reconcile(&["/data/*.bin"], &["data/a.bin", "data/a.txt"]),
            ["/data/*.bin", "/data/a.txt"]
        );
    }

    #[test]
    fn a_candidate_for_the_root_directory_alone_remains() {
        assert_eq!(
            reconcile(
                &["/data", "/models/*.pt", "/*", "/a.bin"],
                &["a.bin", "data/x", "models/b.pt", "other/deep/c"]
            ),
            ["/*"]
        );
        assert!(reconcile(&["/*"], &[]).is_empty());
        let rules = [GitIgnoreRule::directory(
            &gat_core::lexical_path::GatSubpath::Root,
        )];
        let mut reconciliation = Reconciliation::new(&[], &rules);
        for (path, skipped) in [("a.bin", None), ("data/sub/b.bin", Some("data"))] {
            let path = GatPath::parse_canonical(path).unwrap();
            let expected = skipped.map_or(DesiredWalk::Next, |directory| {
                DesiredWalk::SkipBelow(GatPath::parse_canonical(directory).unwrap())
            });
            assert_eq!(reconciliation.cover(path.as_borrowed()), expected);
        }
    }

    #[test]
    fn reconciling_the_result_again_changes_nothing() {
        let tracked = ["a\nb", "data/a.bin", "data/sub/c.bin", "x ", "é/ü.bin"];
        let first = reconcile(&["/data/*.bin", "/stale"], &tracked);
        let lines: Vec<&str> = first.iter().map(String::as_str).collect();
        assert_eq!(reconcile(&lines, &tracked), first);
    }

    #[test]
    fn fallback_wildcards_absorb_redundant_rules_on_the_first_sync() {
        for tracked in [["a\nb", "axb"], ["axb", "a\nb"], ["a\nb", "axb/nested"]] {
            assert_eq!(reconcile(&[], &tracked), ["/a?b"]);
            assert_eq!(reconcile(&["/a?b"], &tracked), ["/a?b"]);
        }
    }

    #[test]
    fn a_pinned_pattern_spares_what_it_covers_any_candidate() {
        assert_eq!(
            reconcile_pinned(
                &["*.bin", "/raw/"],
                &["/data", "/raw/x.txt"],
                &[
                    "data/a.bin",
                    "data/b.txt",
                    "raw/x.txt",
                    "raw/y.txt",
                    "top.bin"
                ]
            ),
            ["/data"]
        );
        assert!(reconcile_pinned(&["*.bin"], &["/data"], &["data/a.bin"]).is_empty());
    }

    #[test]
    fn covering_a_directory_skips_the_rest_of_it() {
        let path = |raw| GatPath::parse_canonical(raw).unwrap();
        let rules =
            ["/named", "/glob/*", "/file.bin"].map(|line| GitIgnoreRule::parse(line).unwrap());
        let pinned = [GitIgnorePattern::parse("/pinned/").unwrap()];
        let mut reconciliation = Reconciliation::new(&pinned, &rules);
        for (tracked, skip) in [
            ("named/sub/a", Some("named")),
            ("glob/sub/a", Some("glob/sub")),
            ("pinned/sub/a", Some("pinned")),
            ("glob/a", None),
            ("file.bin", None),
            ("other/a", None),
        ] {
            let expected = skip.map_or(DesiredWalk::Next, |dir| DesiredWalk::SkipBelow(path(dir)));
            assert_eq!(
                reconciliation.cover(path(tracked).as_borrowed()),
                expected,
                "{tracked}"
            );
        }
    }
}
