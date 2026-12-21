//! [`GitIgnoreRule`]: one rule of the block Gat manages in `.gitignore`.
//!
//! Gat selects paths with its own globs ([`GatGlobPattern`]) and hides what
//! it tracks from Git with `.gitignore` rules. The two grammars differ, so a
//! rule is always *translated* here, never copied. Translation aims at
//! coverage, not equality: a rule ignores at least every path its source
//! selects, and sometimes more.
//!
//! | Gat                    | Git                  | Why                                        |
//! |------------------------|----------------------|--------------------------------------------|
//! | any pattern            | leading `/`          | Unanchored, Git matches at every depth.    |
//! | `\`                    | `\\`                 | An escape in Git. No Gat path holds one.   |
//! | `[^a]`                 | `[\^a]`              | Only `!` negates in Gat; Git also has `^`. |
//! | `[[:alpha:]]`          | `[\[:alpha:]]`       | Git would read a POSIX class.              |
//! | trailing space         | `\ `                 | Git strips unescaped trailing spaces.      |
//! | line feed or NUL       | `?`                  | Git cannot read one in a rule.             |
//! | `*`, `?`, `**`, `[!a]` | unchanged            | Same meaning in both.                      |
//! | `data/**`, `**`        | `/data`, `/*`        | The directory's own rule; see below.       |
//!
//! A glob for all there is below a directory is that directory by another
//! name, so it gets the directory's rule: Git then never opens it.
//!
//! Where Git is broader than Gat:
//! - `*` and `**` alone ignore every entry of the root directory, and with
//!   them everything below it ([`GitIgnoreScope::Root`]).
//! - A rule that matches a directory ignores everything below it; Gat's
//!   `data/*` selects only the files directly in `data`.
//! - With `core.ignorecase`, Git matches case-insensitively.
//!
//! Where it is narrower: Git matches bytes, so `?` and character classes
//! never match a multi-byte character. Reconciliation closes that gap by
//! giving any tracked path that no rule covers an exact rule of its own.

use std::borrow::Cow;

use crate::globs::{GatGlobPattern, GlobBound};
use crate::lexical_path::{GatPathRef, GatSubpath};

/// A root-anchored, non-negated `.gitignore` line: translated from what Gat
/// tracks, or read back from the block, whose text it then borrows.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct GitIgnoreRule<'a>(Cow<'a, str>);

/// What a [`GitIgnoreRule`] covers, as far as its text alone tells.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GitIgnoreScope<'a> {
    /// The root directory, and so every path there is: the rule ignores
    /// each of its entries.
    Root,
    /// Exactly this path and, were it a directory, everything below it.
    Path(Cow<'a, str>),
    /// Whatever Git's matcher decides, among the paths starting with
    /// `prefix`: the literal text before the rule's first wildcard.
    Pattern { prefix: Cow<'a, str> },
}

impl GitIgnoreRule<'static> {
    /// Git cannot ignore the root itself, so its rule ignores each of its
    /// entries instead.
    const ROOT: Self = Self(Cow::Borrowed("/*"));

    /// The rule ignoring everything below `directory`.
    #[must_use]
    pub fn directory(directory: &GatSubpath) -> Self {
        directory
            .as_path()
            .map_or(Self::ROOT, |path| Self::path(path.as_borrowed()))
    }

    /// The rule ignoring `path` and, where it is a directory, everything
    /// below it.
    #[must_use]
    pub fn path(path: GatPathRef<'_>) -> Self {
        Self::named(path.as_str())
    }

    /// Append the exact rule for `path` and return the appended slice.
    /// If Git requires a wildcard for LF or NUL, leave `out` untouched
    /// and return `None` so the caller can reconcile overlapping rules.
    pub fn append_exact_path<'a>(out: &'a mut String, path: GatPathRef<'_>) -> Option<&'a str> {
        if path.as_str().contains(['\n', '\0']) {
            return None;
        }
        let start = out.len();
        Self::append_named(out, path.as_str());
        Some(&out[start..])
    }

    /// The rule ignoring the entry `name`, each character taken literally.
    fn named(name: &str) -> Self {
        let mut rule = String::with_capacity(name.len() + 1);
        Self::append_named(&mut rule, name);
        Self(rule.into())
    }

    fn append_named(out: &mut String, name: &str) {
        out.push('/');
        // Only ASCII can need escaping. Copy the ordinary spans intact.
        let mut start = 0;
        for (i, byte) in name.bytes().enumerate() {
            if let Some(escape) = literal_escape(char::from(byte)) {
                out.push_str(&name[start..i]);
                out.push_str(escape);
                start = i + 1;
            }
        }
        out.push_str(&name[start..]);
        escape_trailing_spaces(out);
    }

    /// The rule ignoring every path `glob` selects. A glob for all there is
    /// below a directory, `data/**` or `**` alone, asks for what adding that
    /// directory does, and gets its rule.
    #[must_use]
    pub fn glob(glob: &GatGlobPattern) -> Self {
        let pattern = glob.as_str();
        // Gat takes `**` as a whole component only, so what precedes it is
        // nothing or a directory.
        if let Some(below) = pattern.strip_suffix("**")
            && below == glob.bound().literal_prefix()
        {
            return below.strip_suffix('/').map_or(Self::ROOT, Self::named);
        }
        let mut rule = String::with_capacity(pattern.len() + 1);
        rule.push('/');
        // Without wildcards Gat compares the text as it stands.
        let literal = matches!(glob.bound(), GlobBound::Exact(_));
        let mut rest = pattern;
        while let Some(c) = rest.chars().next() {
            rest = &rest[c.len_utf8()..];
            match c {
                '*' | '?' if !literal => rule.push(c),
                '[' if !literal => rest = push_class(&mut rule, rest),
                c => push_literal(&mut rule, c),
            }
        }
        escape_trailing_spaces(&mut rule);
        Self(rule.into())
    }
}

impl<'a> GitIgnoreRule<'a> {
    /// Reads one line of the managed block back. Only anchored rules with
    /// no terminator and no unescaped trailing spaces can be Gat's.
    #[must_use]
    pub fn parse(line: &'a str) -> Option<Self> {
        if line.len() <= 1
            || !line.starts_with('/')
            || line.contains(['\n', '\0'])
            || line.ends_with('\r')
        {
            return None;
        }
        // Git strips unescaped trailing spaces. Treating such a line as an
        // exact path could leave a tracked file ending in a space visible.
        if let Some(prefix) = line.strip_suffix(' ')
            && prefix
                .bytes()
                .rev()
                .take_while(|&b| b == b'\\')
                .count()
                .is_multiple_of(2)
        {
            return None;
        }
        Some(Self(Cow::Borrowed(line)))
    }

    /// This rule without a copy of its text.
    #[must_use]
    pub fn borrowed(&self) -> GitIgnoreRule<'_> {
        GitIgnoreRule(Cow::Borrowed(&self.0))
    }

    /// The line as it stands in `.gitignore`.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// What this rule covers. Deciding it from the text keeps Git's matcher
    /// out of the common case, a rule that names one path, and away from
    /// every path a wildcard rule cannot reach.
    #[must_use]
    pub fn scope(&self) -> GitIgnoreScope<'_> {
        if *self == GitIgnoreRule::ROOT {
            return GitIgnoreScope::Root;
        }
        let text = &self.0[1..];
        // Nearly every rule names a path that needed no escaping.
        let Some(special) = text.find(['*', '?', '[', '\\']) else {
            return if text.ends_with('/') {
                GitIgnoreScope::Pattern {
                    prefix: text.into(),
                }
            } else {
                GitIgnoreScope::Path(text.into())
            };
        };
        let mut literal = String::with_capacity(text.len());
        literal.push_str(&text[..special]);
        let mut chars = text[special..].chars();
        loop {
            match chars.next() {
                // `/data/` ignores what is below `data` but no file of that
                // name, which only Git's matcher tells apart.
                None if literal.ends_with('/') => break,
                None => return GitIgnoreScope::Path(literal.into()),
                Some('*' | '?' | '[') => break,
                Some('\\') => match chars.next() {
                    Some(escaped) => literal.push(escaped),
                    None => break,
                },
                Some(c) => literal.push(c),
            }
        }
        GitIgnoreScope::Pattern {
            prefix: literal.into(),
        }
    }
}

impl std::fmt::Display for GitIgnoreRule<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// Appends `c` so that Git matches it literally.
fn push_literal(rule: &mut String, c: char) {
    if let Some(escape) = literal_escape(c) {
        rule.push_str(escape);
    } else {
        rule.push(c);
    }
}

const fn literal_escape(c: char) -> Option<&'static str> {
    match c {
        // A line feed starts another rule and a NUL truncates the line.
        '\n' | '\0' => Some("?"),
        // Git would strip a carriage return that ends a line.
        '\r' => Some("[\r]"),
        '\\' => Some("\\\\"),
        '*' => Some("\\*"),
        '?' => Some("\\?"),
        '[' => Some("\\["),
        ']' => Some("\\]"),
        _ => None,
    }
}

/// Appends the Git spelling of the Gat character class whose members start
/// `rest`, the text after its `[`, and returns what follows its `]`.
///
/// Gat only compiles patterns whose classes are closed, so the closing `]`
/// is there. The first member is literal even when it is `]`.
fn push_class<'a>(rule: &mut String, rest: &'a str) -> &'a str {
    let (negated, rest) = match rest.strip_prefix('!') {
        Some(rest) => (true, rest),
        None => (false, rest),
    };
    let first = rest.chars().next().map_or(0, char::len_utf8);
    let close = first + rest[first..].find(']').unwrap_or(rest.len() - first);
    let members = &rest[..close];
    if members.contains(['\n', '\0']) {
        rule.push('?');
    } else {
        rule.push('[');
        if negated {
            rule.push('!');
        }
        for (index, member) in members.chars().enumerate() {
            // Git gives all of these a meaning inside a class; Gat none.
            // `^` negates only where it leads.
            if matches!(member, '\\' | '[' | ']') || (member == '^' && index == 0) {
                rule.push('\\');
            }
            rule.push(member);
        }
        rule.push(']');
    }
    rest.get(close + 1..).unwrap_or_default()
}

/// Git drops the unescaped spaces that end a line.
fn escape_trailing_spaces(rule: &mut String) {
    let kept = rule.trim_end_matches(' ').len();
    let spaces = rule.len() - kept;
    rule.truncate(kept);
    for _ in 0..spaces {
        rule.push_str("\\ ");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn path(raw: &str) -> GatPathRef<'_> {
        GatPathRef::parse_canonical(raw).unwrap()
    }

    fn glob(raw: &str) -> String {
        GitIgnoreRule::glob(&GatGlobPattern::parse(raw).unwrap())
            .as_str()
            .to_owned()
    }

    #[test]
    fn globs_translate_as_documented() {
        for (gat, git) in [
            ("data/*.bin", "/data/*.bin"),
            ("**/model?.onnx", "/**/model?.onnx"),
            ("a/**/*", "/a/**/*"),
            ("[a-c]x", "/[a-c]x"),
            ("[!a]x", "/[!a]x"),
            ("[^a]x", "/[\\^a]x"),
            ("[a^]x", "/[a^]x"),
            ("[!^a]x", "/[!\\^a]x"),
            ("[[:alpha:]]", "/[\\[:alpha:]\\]"),
            ("[]]x", "/[\\]]x"),
            ("[!]]x", "/[!\\]]x"),
            ("*.x ", "/*.x\\ "),
            ("*  ", "/*\\ \\ "),
            ("a\nb*", "/a?b*"),
            ("a\0b*", "/a?b*"),
            ("[a\nb]", "/?"),
            ("[a\0b]", "/?"),
            ("a\r*", "/a[\r]*"),
            ("#*", "/#*"),
            ("!*", "/!*"),
        ] {
            assert_eq!(glob(gat), git, "{gat:?}");
        }
    }

    #[test]
    fn a_glob_without_wildcards_is_literal() {
        assert_eq!(glob("data/a]b"), "/data/a\\]b");
    }

    #[test]
    fn literal_rules_escape_everything_git_would_interpret() {
        for (raw, rule) in [
            ("data/a.bin", "/data/a.bin"),
            ("a*b?c[d]e", "/a\\*b\\?c\\[d\\]e"),
            ("#x", "/#x"),
            ("x ", "/x\\ "),
            ("x  ", "/x\\ \\ "),
            ("a\nb", "/a?b"),
            ("a\0b", "/a?b"),
            ("a\r", "/a[\r]"),
        ] {
            assert_eq!(GitIgnoreRule::path(path(raw)).as_str(), rule, "{raw:?}");

            let mut out = String::from("/previous\n");
            let exact = GitIgnoreRule::append_exact_path(&mut out, path(raw));
            if raw.contains(['\n', '\0']) {
                assert_eq!(exact, None);
                assert_eq!(out, "/previous\n");
            } else {
                assert_eq!(exact, Some(rule));
                assert_eq!(out, format!("/previous\n{rule}"));
            }
        }
    }

    #[test]
    fn scope_reads_back_what_a_literal_rule_names() {
        for raw in ["data/a.bin", "a*b?c[d]e", "x ", " x", "é/ü"] {
            let rule = GitIgnoreRule::path(path(raw));
            assert_eq!(rule.scope(), GitIgnoreScope::Path(raw.into()), "{raw:?}");
        }
    }

    #[test]
    fn a_glob_for_all_below_a_directory_gets_the_directory_rule() {
        for (gat, git) in [
            ("**", "/*"),
            ("data/**", "/data"),
            ("data/raw x /**", "/data/raw x\\ "),
            ("da[t]a/**", "/da[t]a/**"),
            ("*/**", "/*/**"),
        ] {
            assert_eq!(glob(gat), git, "{gat}");
        }
    }

    #[test]
    fn the_root_is_a_directory_whose_rule_ignores_its_entries() {
        let root = GitIgnoreRule::directory(&GatSubpath::Root);
        assert_eq!(root.as_str(), "/*");
        assert_eq!(
            GitIgnoreRule::directory(&GatSubpath::Path(path("data/raw").to_owned())),
            GitIgnoreRule::path(path("data/raw"))
        );
        assert_eq!(root.scope(), GitIgnoreScope::Root);
        // Only the rule Gat writes: any other spelling is Git's to match.
        let other = GitIgnoreRule::parse("/**").unwrap();
        assert_eq!(other.scope(), GitIgnoreScope::Pattern { prefix: "".into() });
    }

    #[test]
    fn scope_leaves_wildcards_to_git_below_their_literal_prefix() {
        for (line, prefix) in [
            ("/data/*.bin", "data/"),
            ("/a?b", "a"),
            ("/a\\*b[\r]", "a*b"),
            ("/[ab]", ""),
            ("/**/*.bin", ""),
            ("/a\\", "a"),
            ("/data/", "data/"),
        ] {
            assert_eq!(
                GitIgnoreRule::parse(line).unwrap().scope(),
                GitIgnoreScope::Pattern {
                    prefix: prefix.into(),
                },
                "{line:?}"
            );
        }
    }

    #[test]
    fn only_single_anchored_lines_with_escaped_trailing_spaces_parse_as_rules() {
        for line in [
            "",
            "/",
            "# comment",
            "*.bin",
            "!/keep",
            " /x",
            "/x\n!/y",
            "/x\0y",
            "/x\r",
            "/x ",
            "/x\\\\ ",
        ] {
            assert_eq!(GitIgnoreRule::parse(line), None, "{line:?}");
        }
        for line in ["/x", "/x[\r]", "/x\\ ", "/x\\ \\ "] {
            assert_eq!(GitIgnoreRule::parse(line).unwrap().as_str(), line);
        }
    }
}
