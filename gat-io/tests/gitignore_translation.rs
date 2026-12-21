//! A Git rule translated from a Gat glob covers everything the glob selects.
//!
//! Translation promises coverage, not equality (see
//! `gat_core::git_ignore::GitIgnoreRule`), so the property is one-directional:
//! whenever the Gat glob matches a path, the translated rule ignores it, as
//! judged by the Git matcher Gat links and by Git itself.

use gat_core::git_ignore::GitIgnoreRule;
use gat_core::globs::GatGlobPattern;
use gat_core::lexical_path::GatPath;
use gat_io::GitIgnoreMatcher;

/// A small deterministic generator: failures reproduce from the seed alone.
struct Rng(usize);

impl Rng {
    const fn below(&mut self, bound: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % bound
    }

    fn text(&mut self, alphabet: &[&str], max_len: usize) -> String {
        (0..=self.below(max_len))
            .map(|_| alphabet[self.below(alphabet.len())])
            .collect()
    }
}

/// Everything the two grammars read differently, over an alphabet small
/// enough that random globs match random paths often. ASCII only: Git
/// matches bytes, so it is knowingly narrower for multi-byte characters.
const GLOB_ALPHABET: &[&str] = &[
    "a", "b", "a", "b", "/", "/", "*", "*", "**", "?", "[", "]", "!", "^", "-", ":", " ", "#",
    "\n", "\r",
];
const PATH_ALPHABET: &[&str] = &[
    "a", "b", "a", "b", "/", "[", "]", "!", "^", "-", ":", " ", "#", "*", "?", "\n", "\r",
];

fn ignores(rule: &GitIgnoreRule, path: &str) -> bool {
    GitIgnoreMatcher::new([rule.as_str()]).is_ignored(path)
}

#[test]
fn every_path_a_gat_glob_matches_is_ignored_by_its_git_rule() {
    let mut rng = Rng(0x9E37_79B9);
    let paths: Vec<GatPath> = (0..2_500)
        .filter_map(|_| GatPath::parse_canonical(&rng.text(PATH_ALPHABET, 5)).ok())
        .collect();
    let mut globs = 0;
    let mut matches = 0;
    for _ in 0..10_000 {
        let Ok(glob) = GatGlobPattern::parse(&rng.text(GLOB_ALPHABET, 7)) else {
            continue;
        };
        globs += 1;
        let rule = GitIgnoreRule::glob(&glob);
        let matcher = GitIgnoreMatcher::new([rule.as_str()]);
        for path in paths.iter().filter(|path| glob.matches(path.as_str())) {
            matches += 1;
            assert!(
                matcher.is_ignored(path.as_str()),
                "Gat glob {:?} matches {:?}, but its Git rule {:?} does not ignore it",
                glob.as_str(),
                path.as_str(),
                rule.as_str(),
            );
        }
    }
    // The property is vacuous unless globs compile and match.
    assert!(globs > 2_000, "only {globs} globs compiled");
    assert!(matches > 5_000, "only {matches} matches were checked");
}

#[test]
fn every_path_is_ignored_by_its_own_rule_and_no_sibling_is() {
    let mut rng = Rng(0x5192_ED03);
    let paths: Vec<GatPath> = (0..1_200)
        .filter_map(|_| GatPath::parse_canonical(&rng.text(PATH_ALPHABET, 6)).ok())
        .collect();
    for path in &paths {
        let rule = GitIgnoreRule::path(path.as_borrowed());
        assert!(ignores(&rule, path.as_str()), "{path:?} by {rule:?}");
        // Git cannot spell a line feed or a NUL in a literal rule.
        if path.as_str().contains(['\n', '\0']) {
            continue;
        }
        for other in &paths {
            let below = other
                .as_str()
                .strip_prefix(path.as_str())
                .is_some_and(|rest| rest.starts_with('/'));
            assert_eq!(
                ignores(&rule, other.as_str()),
                other == path || below,
                "{other:?} by {rule:?}"
            );
        }
    }
}

#[test]
fn a_lock_path_with_nul_does_not_truncate_its_git_rule() {
    let path = GatPath::parse_canonical("data/a\0b.bin").unwrap();
    let rule = GitIgnoreRule::path(path.as_borrowed());
    assert_eq!(rule.as_str(), "/data/a?b.bin");
    assert!(ignores(&rule, path.as_str()));
    assert!(ignores(&rule, "data/axb.bin"));
    assert!(!ignores(&rule, "data/a"));
}

/// NUL termination preserves newlines. An explicit relative path keeps
/// Git from reading a leading colon as pathspec magic or `x:` as a drive.
fn git_ignores(repo: &std::path::Path, path: &str) -> bool {
    use std::io::Write;
    let mut child =
        test_support_git::GitCommand::new(repo, &["check-ignore", "-z", "--stdin", "--no-index"])
            .into_command()
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(format!("./{path}\0").as_bytes())
        .unwrap();
    let status = child.wait().unwrap();
    match status.code() {
        Some(0) => true,
        Some(1) => false,
        _ => panic!("git check-ignore failed for {path:?} ({status})"),
    }
}

#[test]
fn git_itself_agrees_on_what_the_two_grammars_read_differently() {
    let cases = [
        ("data/*.bin", "data/a.bin"),
        ("[^a]", "^"),
        ("[^a]", "a"),
        ("[!^a]", "b"),
        ("x[[:alpha:]]", "x:]"),
        ("x[[:alpha:]]", "x[]"),
        ("[]]", "]"),
        ("[!]]", "a"),
        ("[a-]", "-"),
        ("*.x ", "a.x "),
        ("*  ", "a  "),
        ("#*", "#a"),
        ("!*", "!a"),
        ("a\r*", "a\rb"),
        ("a\nb*", "a\nbc"),
        ("**/a", "b/b/a"),
        ("a/**", "a/b/b"),
    ];
    let repo = test_support_git::empty_git_repo();
    let rules: Vec<_> = cases
        .iter()
        .map(|(glob, _)| GitIgnoreRule::glob(&GatGlobPattern::parse(glob).unwrap()))
        .collect();
    for ((glob, path), rule) in cases.iter().zip(&rules) {
        assert!(
            GatGlobPattern::parse(glob).unwrap().matches(path),
            "{glob:?} must match {path:?} for the case to mean anything"
        );
        std::fs::write(repo.path().join(".gitignore"), format!("{rule}\n")).unwrap();
        assert!(
            git_ignores(repo.path(), path),
            "git does not ignore {path:?} by {rule:?}"
        );
    }
}
