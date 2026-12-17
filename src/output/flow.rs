//! Lossless word placement for approved logical lines. Protected identities are
//! atomic, including internal spaces. Oversized words and fixed prefixes may
//! exceed the soft width. ANSI styling belongs to the caller, after placement.
use crate::presentation::UserLine;
use std::ops::Range;
use unicode_width::UnicodeWidthStr;

/// Placement retains the boundary between renderer-owned prefixes and approved
/// content. Styling must never rediscover that boundary by searching body text.
pub(super) struct PhysicalLine<'a> {
    pub prefix: &'a str,
    pub body: String,
    /// Only an indivisible word can exceed the available columns.
    pub body_width: usize,
    pub secondary: Vec<Range<usize>>,
}

impl std::fmt::Display for PhysicalLine<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}{}", self.prefix, self.body)
    }
}

/// Yield one physical line at a time. Prefixes are plain presentation text.
/// When a prefix consumes the available width, put it on its own line and
/// reduce continuation indentation rather than inventing a wider terminal.
pub(super) fn lines<'a>(
    first: &'a str,
    continuation: &'a str,
    text: &'a UserLine,
    width: usize,
) -> impl Iterator<Item = PhysicalLine<'a>> + 'a {
    lines_with(first, continuation, text, width, str::width)
}

/// Use the same word measurement as the caller's hard wrapping pass.
pub(super) fn lines_with<'a>(
    first: &'a str,
    continuation: &'a str,
    text: &'a UserLine,
    width: usize,
    measure: impl Fn(&str) -> usize + 'a,
) -> impl Iterator<Item = PhysicalLine<'a>> + 'a {
    let words = text.word_ranges().map(move |range| {
        let start = range.start;
        let word = &text.as_str()[range];
        (word, measure(word), start)
    });
    place(first, continuation, words, text.secondary_ranges(), width)
}

/// Clap provides already styled, escaped text. Let its adapter supply visible
/// widths so the same placement rules apply without counting escape sequences.
pub(super) fn measured_lines<'a>(
    first: &'a str,
    continuation: &'a str,
    words: impl Iterator<Item = (&'a str, usize)> + 'a,
    width: usize,
) -> impl Iterator<Item = PhysicalLine<'a>> + 'a {
    place(
        first,
        continuation,
        words.map(|(word, width)| (word, width, 0)),
        std::iter::empty(),
        width,
    )
}

/// Source offsets keep emphasis attached to the right occurrence of a word,
/// even when placement collapses spaces or moves the word to the next line.
fn place<'a>(
    first: &'a str,
    continuation: &'a str,
    words: impl Iterator<Item = (&'a str, usize, usize)> + 'a,
    secondary: impl Iterator<Item = Range<usize>> + 'a,
    width: usize,
) -> impl Iterator<Item = PhysicalLine<'a>> + 'a {
    let mut secondary = secondary.peekable();
    let width = width.max(1);
    let mut words = words.peekable();
    let continuation = if continuation.width() >= width {
        ""
    } else {
        continuation
    };
    let mut prefix = Some(first);
    std::iter::from_fn(move || {
        if prefix.is_none() && words.peek().is_none() {
            return None;
        }
        let first_line = prefix.is_some();
        let mut prefix = prefix.take().unwrap_or(continuation);
        // Sacrifice padding before letting an intact flag, name or path
        // force the terminal to wrap. All indentation is ASCII spaces.
        if prefix.bytes().all(|byte| byte == b' ')
            && let Some(&(_, word_width, _)) = words.peek()
            && word_width <= width
        {
            prefix = &prefix[..prefix.len().min(width - word_width)];
        }
        let mut body = String::new();
        let mut spans: Vec<Range<usize>> = Vec::new();
        let prefix_width = prefix.width();
        let mut columns = prefix_width;
        let mut has_word = false;
        while let Some(&(word, word_width, source)) = words.peek() {
            let needed = usize::from(has_word) + word_width;
            if columns + needed > width
                && (has_word
                    || (first_line
                        && !prefix.trim().is_empty()
                        && (columns >= width || word_width <= width)))
            {
                break;
            }
            if has_word {
                body.push(' ');
            }
            place_emphasis(&mut spans, &mut secondary, source, word.len(), body.len());
            body.push_str(word);
            columns += needed;
            has_word = true;
            words.next();
        }
        Some(PhysicalLine {
            prefix: if has_word { prefix } else { prefix.trim_end() },
            body,
            body_width: columns - prefix_width,
            secondary: spans,
        })
    })
}

/// Clip source spans to the current word and translate them into byte
/// offsets in its physical line. A span can continue onto the next line.
fn place_emphasis(
    spans: &mut Vec<Range<usize>>,
    secondary: &mut std::iter::Peekable<impl Iterator<Item = Range<usize>>>,
    source: usize,
    word_len: usize,
    offset: usize,
) {
    let end = source + word_len;
    while let Some(range) = secondary.peek().filter(|range| range.start < end) {
        if range.end > source {
            let start = offset + range.start.saturating_sub(source);
            let stop = offset + (range.end.min(end) - source);
            // Join words across the space inserted inside a single span.
            if range.start < source
                && let Some(previous) = spans.last_mut()
                && previous.end + 1 == start
            {
                previous.end = stop;
            } else {
                spans.push(start..stop);
            }
        }
        if range.end > end {
            break;
        }
        secondary.next();
    }
}

/// Collect physical lines in layout fixtures.
#[cfg(test)]
pub(super) fn wrap(first: &str, continuation: &str, text: &UserLine, width: usize) -> String {
    lines(first, continuation, text, width)
        .map(|line| line.to_string())
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn protected_values_move_intact_and_keep_internal_spaces() {
        let text = UserLine::compose([
            UserLine::authored("Could not read "),
            UserLine::identifier("a folder/file"),
        ]);
        assert_eq!(
            wrap("! ", "  ", &text, 18),
            "! Could not read\n  a folder/file"
        );
    }

    #[test]
    fn narrow_prefixes_do_not_force_continuation_indentation() {
        assert_eq!(
            wrap(
                "hint: ",
                "      ",
                &UserLine::authored("Use --purge-objects"),
                16
            ),
            "hint: Use\n --purge-objects"
        );
        assert_eq!(
            wrap("hint: ", "      ", &UserLine::authored("a b"), 3),
            "hint:\na b"
        );
        for width in [0, 1, 2, 3, 8, 39, 40, 80, 100] {
            let value = UserLine::identifier("日本語 with spaces\n\u{1b}");
            let rendered = wrap("", "", &value, width);
            assert_eq!(rendered, value.as_str());
        }
    }
}
