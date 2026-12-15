//! [`UserLine`], the single approved type for single-line, user-visible
//! text. `error` and `output` both build their wording from it; this module
//! alone decides what counts as safe text.
//!
//! Safety invariant: every constructor escapes each character that
//! [`alters_terminal_layout`] (including `\n`, `ESC`, and bidirectional
//! controls), so a `UserLine` can never inject a line break, forge a
//! `hint:`/`error:` line, or emit a terminal control sequence. Only the
//! renderer introduces physical line breaks. Constructors that approve
//! dynamic values are crate-visible so code outside the root crate cannot
//! turn arbitrary text into a `UserLine`; within the crate, only `error::map`
//! and `output` call them by convention.
//!
//! Machine-readable records are not presentation: `output::records` writes
//! them from validated domain values through `Output::stdout_records`,
//! bypassing `UserLine` and the ANSI-stripping presentation stream.

use std::fmt;
use std::path::Path;

/// Whether `c` could change how a terminal lays out the text around it:
/// a control character, a line or paragraph separator, or a bidirectional
/// formatting character that can reorder what is displayed.
pub(crate) fn alters_terminal_layout(c: char) -> bool {
    c.is_control()
        || matches!(
            c,
            '\u{061c}'
                | '\u{200e}'
                | '\u{200f}'
                | '\u{2028}'..='\u{202e}'
                | '\u{2066}'..='\u{2069}'
        )
}

/// Make invisible separators distinguishable in human output. Preserve
/// combining marks and joiners that shape ordinary text and emoji.
fn needs_escape(c: char) -> bool {
    alters_terminal_layout(c) || matches!(c, '\u{ad}' | '\u{200b}' | '\u{2060}' | '\u{feff}')
}

/// Show controls and invisible separators as printable escape sequences.
pub(crate) fn sanitize_line(text: &str) -> std::borrow::Cow<'_, str> {
    let mut chars = text
        .char_indices()
        .filter(|&(_, c)| needs_escape(c))
        .peekable();
    if chars.peek().is_none() {
        return std::borrow::Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len());
    let mut start = 0;
    for (index, c) in chars {
        out.push_str(&text[start..index]);
        out.extend(c.escape_default());
        start = index + c.len_utf8();
    }
    out.push_str(&text[start..]);
    std::borrow::Cow::Owned(out)
}

/// Delimit identities that could be mistaken for padding or a quoted value.
/// Quote escaped controls too, so a newline differs from a literal \n.
/// Measurement and rendering must agree about the escaped width.
pub(crate) fn display_identity(text: &str) -> std::borrow::Cow<'_, str> {
    if text.is_empty()
        || text.starts_with('"')
        || text.trim() != text
        || text.chars().any(needs_escape)
    {
        quoted(text).into()
    } else {
        text.into()
    }
}

fn quoted(text: &str) -> String {
    let mut result = String::with_capacity(text.len() + 2);
    result.push('"');
    for c in text.chars() {
        if needs_escape(c) || matches!(c, '\\' | '"') {
            result.extend(c.escape_default());
        } else {
            result.push(c);
        }
    }
    result.push('"');
    result
}

/// Approved user-visible text with its wrapping metadata. There is no
/// `From<String>`, `From<dyn Error>`, or generic `Display` conversion, so
/// arbitrary text cannot become a `UserLine` by accident. Build one from:
/// - [`UserLine::authored`] -- static product prose;
/// - `UserLine::compose` -- already approved fragments;
/// - a domain-specific constructor (`UserLine::path`, `UserLine::identifier`,
///   `UserLine::redacted_url`, ...) documenting what kind of value it approves.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct UserLine(LineStorage);

// Only mixed prose/identity compositions need a separate allocation for ranges.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum LineStorage {
    Prose(std::borrow::Cow<'static, str>),
    Identity(std::borrow::Cow<'static, str>),
    Mixed(Box<LineContent>),
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct LineContent {
    text: String,
    protected: Vec<std::ops::Range<usize>>,
}

impl UserLine {
    /// Sanitizes a dynamic value and protects it from prose wrapping.
    /// Authored prose is sanitized separately and allows whitespace breaks.
    fn raw<'a>(text: impl Into<std::borrow::Cow<'a, str>>) -> Self {
        let text = text.into();
        let text = match sanitize_line(&text) {
            std::borrow::Cow::Borrowed(_) => text.into_owned(),
            std::borrow::Cow::Owned(escaped) => escaped,
        };
        Self(LineStorage::Identity(text.into()))
    }

    /// Approved static product prose; borrows literals that need no sanitization.
    #[must_use]
    pub fn authored(text: &'static str) -> Self {
        Self(LineStorage::Prose(sanitize_line(text)))
    }

    /// Keep already-approved fragments together during prose wrapping, for
    /// example a command assembled from a static verb and a dynamic name.
    /// This changes layout metadata only; it cannot approve new text.
    #[must_use]
    pub(crate) fn unbroken(self) -> Self {
        Self(LineStorage::Identity(self.into_text()))
    }

    /// Delimit an approved subject within prose. A literal backtick would
    /// close a code span early. Keep already quoted identities as they are.
    pub(crate) fn inline(self) -> Self {
        let text = self.as_str();
        if text.starts_with('"') && text.ends_with('"') {
            return self.unbroken();
        }
        if text.contains('`') {
            return Self::quoted(text);
        }
        Self::compose([Self::authored("`"), self, Self::authored("`")]).unbroken()
    }

    /// Concatenates already-approved values; composition approves nothing new.
    pub(crate) fn compose(parts: impl IntoIterator<Item = Self>) -> Self {
        let mut out = String::new();
        let mut protected = Vec::new();
        for part in parts {
            let offset = out.len();
            protected.extend(
                part.protected_ranges()
                    .map(|range| range.start + offset..range.end + offset),
            );
            out.push_str(part.as_str());
        }
        match protected.as_slice() {
            [] => Self(LineStorage::Prose(out.into())),
            [range] if range.start == 0 && range.end == out.len() => {
                Self(LineStorage::Identity(out.into()))
            }
            _ => Self(LineStorage::Mixed(Box::new(LineContent {
                text: out,
                protected,
            }))),
        }
    }

    /// Static command-line text (a command or flag) in backticks, kept on one
    /// line by prose wrapping.
    pub(crate) fn command(command: &'static str) -> Self {
        Self::authored(command).inline()
    }

    /// Keep a command template and its explicit configuration scope together.
    pub(crate) fn scoped_command(
        command: &'static str,
        scope: gat_core::config::ConfigScope,
    ) -> Self {
        Self::compose([
            Self::authored("`"),
            Self::authored(command),
            Self::authored(" --"),
            Self::authored(scope.as_str()),
            Self::authored("`"),
        ])
        .unbroken()
    }

    /// "Run `command`" then `suffix`: a hint naming a command to run.
    pub(crate) fn run_hint(command: &'static str, suffix: &'static str) -> Self {
        Self::command_hint("Run ", command, suffix)
    }

    /// "Use `command`" then `suffix`: a hint naming a command or flag to use.
    pub(crate) fn use_hint(command: &'static str, suffix: &'static str) -> Self {
        Self::command_hint("Use ", command, suffix)
    }

    fn command_hint(verb: &'static str, command: &'static str, suffix: &'static str) -> Self {
        Self::compose([
            Self::authored(verb),
            Self::command(command),
            Self::authored(suffix),
        ])
    }

    /// Join approved values without erasing their individual wrapping boundaries.
    pub(crate) fn join(parts: impl IntoIterator<Item = Self>, separator: &'static str) -> Self {
        Self::compose(parts.into_iter().enumerate().flat_map(|(index, part)| {
            [
                Self::authored(if index == 0 { "" } else { separator }),
                part,
            ]
        }))
    }

    /// `prefix`, one approved identifier, then `suffix`.
    pub(crate) fn with_identifier(prefix: &'static str, value: &str, suffix: &'static str) -> Self {
        Self::compose([
            Self::authored(prefix),
            Self::identifier(value),
            Self::authored(suffix),
        ])
    }

    /// A filesystem path (repo-relative or absolute) that a diagnostic or
    /// output row is about.
    pub(crate) fn path(path: &Path) -> Self {
        Self::identifier(&path.to_string_lossy())
    }

    /// A path held as text (e.g. a `gat.lock` row path or an object storage
    /// key), kept distinct from a short domain identifier.
    pub(crate) fn path_text(path: &str) -> Self {
        Self::identifier(path)
    }

    /// A canonical, root-relative Gat tracked path.
    pub(crate) fn gat_path(path: &gat_core::lexical_path::GatPath) -> Self {
        Self::identifier(path.as_str())
    }

    /// A canonical Gat subpath; the root renders as `.`.
    pub(crate) fn gat_subpath(path: &gat_core::lexical_path::GatSubpath) -> Self {
        match path.as_path() {
            Some(path) => Self::identifier(path.as_str()),
            None => Self(LineStorage::Identity(".".into())),
        }
    }

    /// A remote/mount/route name, revision, or other short non-path domain
    /// identifier.
    pub(crate) fn identifier(value: &str) -> Self {
        Self(LineStorage::Identity(
            display_identity(value).into_owned().into(),
        ))
    }

    /// Show each list value explicitly, including empty strings and delimiters.
    pub(crate) fn quoted(value: &str) -> Self {
        Self(LineStorage::Identity(quoted(value).into()))
    }

    /// A config key that a diagnostic is about.
    pub(crate) fn config_key(value: &str) -> Self {
        Self::identifier(value)
    }

    /// An object id or object-id-shaped prefix.
    pub(crate) fn oid(value: &str) -> Self {
        Self::raw(value)
    }

    /// A native object id, rendered as hex.
    pub(crate) fn oid_value(oid: &gat_core::oid::Oid) -> Self {
        Self::raw(oid.to_hex())
    }

    /// A bounded numeric value rendered in decimal.
    pub(crate) fn number(value: i64) -> Self {
        Self::raw(value.to_string())
    }

    /// A count (items, lines, seconds, ...) rendered in decimal. Takes the
    /// count's own unsigned type, so call sites never saturate or wrap it
    /// through a signed conversion first.
    pub(crate) fn count(value: impl Count) -> Self {
        Self::raw(value.to_string())
    }

    /// A count followed by its noun in the matching grammatical number, e.g.
    /// `1 entry` / `3 entries`. Both forms are explicit authored text, so
    /// irregular plurals need no string surgery.
    pub(crate) fn counted(value: impl Count, singular: &'static str, plural: &'static str) -> Self {
        let noun = if value.is_one() { singular } else { plural };
        Self::compose([
            Self::count(value),
            Self::authored(" "),
            Self::authored(noun),
        ])
    }

    /// A remote URL; the `RedactedUrl` type proves secrets were already
    /// stripped.
    pub(crate) fn redacted_url(url: &crate::redaction::RedactedUrl) -> Self {
        Self::raw(url.as_str())
    }

    #[must_use]
    pub const fn as_str(&self) -> &str {
        match &self.0 {
            LineStorage::Prose(std::borrow::Cow::Borrowed(text))
            | LineStorage::Identity(std::borrow::Cow::Borrowed(text)) => text,
            LineStorage::Prose(std::borrow::Cow::Owned(text))
            | LineStorage::Identity(std::borrow::Cow::Owned(text)) => text.as_str(),
            LineStorage::Mixed(content) => content.text.as_str(),
        }
    }

    pub(crate) fn into_text(self) -> std::borrow::Cow<'static, str> {
        match self.0 {
            LineStorage::Prose(text) | LineStorage::Identity(text) => text,
            LineStorage::Mixed(content) => content.text.into(),
        }
    }

    fn protected_ranges(&self) -> impl Iterator<Item = std::ops::Range<usize>> {
        let (whole, ranges) = match &self.0 {
            LineStorage::Prose(_) => (None, &[][..]),
            LineStorage::Identity(text) => ((!text.is_empty()).then_some(0..text.len()), &[][..]),
            LineStorage::Mixed(content) => (None, content.protected.as_slice()),
        };
        whole.into_iter().chain(ranges.iter().cloned())
    }

    /// Prose words suitable for wrapping, keeping dynamic identities intact,
    /// including their internal spaces and adjacent punctuation.
    pub(crate) fn wrapping_words(&self) -> impl Iterator<Item = &str> {
        let mut start = 0;
        let mut chars = self.as_str().char_indices();
        let mut protected = self.protected_ranges().peekable();
        std::iter::from_fn(move || {
            for (index, ch) in chars.by_ref() {
                while protected.peek().is_some_and(|range| range.end <= index) {
                    protected.next();
                }
                if ch.is_whitespace()
                    && !protected.peek().is_some_and(|range| range.contains(&index))
                {
                    let word = &self.as_str()[start..index];
                    start = index + ch.len_utf8();
                    if !word.is_empty() {
                        return Some(word);
                    }
                }
            }
            let word = &self.as_str()[start..];
            start = self.as_str().len();
            (!word.is_empty()).then_some(word)
        })
    }
}

impl fmt::Display for UserLine {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Lets APIs taking `impl Into<UserLine>` accept authored literals; a runtime
/// `String` still does not convert.
impl From<&'static str> for UserLine {
    fn from(text: &'static str) -> Self {
        Self::authored(text)
    }
}

/// A canonical tracked path is a validated domain value.
impl From<&gat_core::lexical_path::GatPath> for UserLine {
    fn from(path: &gat_core::lexical_path::GatPath) -> Self {
        Self::gat_path(path)
    }
}

/// A native object id is a validated, fixed-size domain value.
impl From<&gat_core::oid::Oid> for UserLine {
    fn from(oid: &gat_core::oid::Oid) -> Self {
        Self::oid_value(oid)
    }
}

/// The unsigned integer types [`UserLine::count`] renders.
pub(crate) trait Count: std::fmt::Display + Copy {
    /// Whether the count takes the singular noun form.
    fn is_one(self) -> bool;
}

impl Count for usize {
    fn is_one(self) -> bool {
        self == 1
    }
}

impl Count for u64 {
    fn is_one(self) -> bool {
        self == 1
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unbroken_compositions_preserve_approval_and_identity_whitespace() {
        assert!(matches!(
            UserLine::authored("gat sync").unbroken().0,
            LineStorage::Identity(std::borrow::Cow::Borrowed(_))
        ));
        let command = UserLine::compose([
            UserLine::authored("gat route remove "),
            UserLine::identifier("  name with spaces\n\u{1b}  "),
        ]);
        let approved = command.as_str().to_owned();
        let command = command.unbroken();
        assert_eq!(command.as_str(), approved);
        assert_eq!(
            command.wrapping_words().collect::<Vec<_>>(),
            vec![approved.as_str()]
        );
        assert!(!command.as_str().contains('\n'));
        assert!(!command.as_str().contains('\u{1b}'));
    }

    #[test]
    fn command_hints_keep_their_verb_and_an_unbroken_command() {
        let hint = UserLine::run_hint("gat sync --repair", " to retry.");
        assert_eq!(hint.as_str(), "Run `gat sync --repair` to retry.");
        assert_eq!(
            hint.wrapping_words().collect::<Vec<_>>(),
            ["Run", "`gat sync --repair`", "to", "retry."]
        );
        let hint = UserLine::use_hint("--force", ".");
        assert_eq!(hint.as_str(), "Use `--force`.");
        assert_eq!(
            hint.wrapping_words().collect::<Vec<_>>(),
            ["Use", "`--force`."]
        );
    }

    #[test]
    fn plain_prose_borrows_and_identities_remain_indivisible() {
        let prose = "file names with spaces";
        let line = UserLine::authored(prose);
        assert_eq!(line.as_str().as_ptr(), prose.as_ptr());
        assert_eq!(
            line.wrapping_words().collect::<Vec<_>>(),
            ["file", "names", "with", "spaces"]
        );
        let identity = UserLine::path_text(prose);
        assert_eq!(identity.wrapping_words().collect::<Vec<_>>(), [prose]);
        let composed =
            UserLine::compose([UserLine::authored(""), identity, UserLine::authored("")]);
        assert_eq!(composed.wrapping_words().collect::<Vec<_>>(), [prose]);
    }

    #[test]
    fn wrapping_words_preserve_nested_identities_and_skip_prose_whitespace() {
        let text = UserLine::compose([
            UserLine::authored("  paths  "),
            UserLine::compose([
                UserLine::path_text("日本語  files/a.bin"),
                UserLine::authored(" and "),
                UserLine::identifier("my mount"),
            ]),
            UserLine::authored("  done  "),
        ]);
        let mut words = text.wrapping_words();
        assert_eq!(
            words.by_ref().collect::<Vec<_>>(),
            ["paths", "日本語  files/a.bin", "and", "my mount", "done"]
        );
        assert_eq!(words.next(), None);
        assert_eq!(words.next(), None);
        assert_eq!(UserLine::authored("   ").wrapping_words().next(), None);
    }

    #[test]
    fn escaped_controls_differ_from_literal_escape_sequences_and_quotes() {
        let newline = UserLine::identifier("dir/a\nb");
        assert_eq!(newline.as_str(), r#""dir/a\nb""#);
        assert_ne!(newline, UserLine::identifier(r"dir/a\nb"));
        assert_ne!(newline, UserLine::identifier(newline.as_str()));
        assert_eq!(UserLine::identifier(r"C:\new").as_str(), r"C:\new");
        assert_eq!(
            UserLine::config_key(r#""a"b""#).inline().as_str(),
            r#""\"a\"b\"""#
        );
    }

    #[test]
    fn invisible_separators_are_visible_without_breaking_joined_characters() {
        assert_eq!(
            UserLine::identifier("a\u{200b}\u{ad}\u{2060}\u{feff}b").as_str(),
            r#""a\u{200b}\u{ad}\u{2060}\u{feff}b""#
        );
        let composed = "cafe\u{301} 👩\u{200d}💻";
        assert_eq!(UserLine::identifier(composed).as_str(), composed);
    }

    /// Every constructor shape sanitizes once: no control character, including
    /// a line break, survives, and each is replaced by its printable escape.
    #[test]
    fn construction_escapes_every_control_character() {
        let cases = [
            (
                UserLine::compose([
                    UserLine::authored("repository "),
                    UserLine::identifier("evil\x1b[31m\ninjected"),
                ]),
                r#"repository "evil\u{1b}[31m\ninjected""#,
            ),
            (
                UserLine::identifier("first\nsecond\nthird"),
                r#""first\nsecond\nthird""#,
            ),
            (
                UserLine::identifier("esc\x1bcr\rtab\tbel\x07del\x7f"),
                r#""esc\u{1b}cr\rtab\tbel\u{7}del\u{7f}""#,
            ),
            (UserLine::authored("a\nb"), "a\\nb"),
            (
                UserLine::identifier("txt.\u{202e}exe\u{2028}next\u{200f}\u{2066}"),
                r#""txt.\u{202e}exe\u{2028}next\u{200f}\u{2066}""#,
            ),
            (UserLine::identifier("café ✓ \\ ' \""), "café ✓ \\ ' \""),
        ];
        for (line, expected) in cases {
            assert!(
                !line.as_str().chars().any(alters_terminal_layout),
                "{line:?}"
            );
            assert_eq!(line.as_str(), expected);
        }
    }

    #[test]
    fn counted_chooses_the_noun_form_by_count() {
        assert_eq!(
            UserLine::counted(0_usize, "entry", "entries").as_str(),
            "0 entries"
        );
        assert_eq!(
            UserLine::counted(1_usize, "entry", "entries").as_str(),
            "1 entry"
        );
        assert_eq!(
            UserLine::counted(2_u64, "entry", "entries").as_str(),
            "2 entries"
        );
    }

    #[test]
    fn user_line_compose_embeds_dynamic_identifiers_and_numbers_explicitly() {
        let message = UserLine::compose([
            UserLine::authored("mount "),
            UserLine::identifier("cache"),
            UserLine::authored(" already has "),
            UserLine::number(3),
            UserLine::authored(" conflicting routes"),
        ]);
        assert_eq!(
            message.as_str(),
            "mount cache already has 3 conflicting routes"
        );
    }
}
