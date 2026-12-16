//! Small terminal UX helpers: colors, symbols, wrapped prose, headings, list
//! rows and fields -- the one place gat's command output styling lives, so
//! every command reads the same way instead of each inventing its own. Transient
//! progress (spinners/bars) lives separately, under `output::progress`;
//! commands never construct indicatif types directly.
//!
//! The process adapter supplies `anstream`'s auto-detecting streams, so colors are
//! stripped automatically when stdout/stderr isn't a tty, when `NO_COLOR` is
//! set, or on dumb terminals -- no manual tty checks needed here. Only
//! named ANSI colors are used (never raw RGB/gray), so contrast stays sane
//! on light and dark themes alike. Every colored line also carries a plain
//! symbol/word that reads fine with color stripped -- never rely on color
//! alone.
//!
//! Bold emphasizes headings, labels and diagnostic arguments. Standalone
//! help uses cyan, success uses green, warnings use yellow and errors use red.
//! Only optional context is muted.
//! Symbols: → action/changed, ✓ success, ! warning, ✗ error.

use super::flow;
pub use crate::output::rows::ListStatus as Status;
use crate::output::{Output, Stream, WriteFailure};
use anstyle::{AnsiColor, Style};
use std::borrow::Cow;
use std::fmt::{self, Write as _};
use std::ops::Range;
use unicode_normalization::UnicodeNormalization;
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use crate::presentation::UserLine;

const BOLD: Style = Style::new().bold();
const CYAN: Style = AnsiColor::Cyan.on_default();
const GREEN: Style = AnsiColor::Green.on_default();
const YELLOW: Style = AnsiColor::Yellow.on_default();
const RED: Style = AnsiColor::Red.on_default();
const BOLD_RED: Style = AnsiColor::Red.on_default().bold();
pub(super) const DIM: Style = Style::new().dimmed();

/// Apply emphasis only after placement. Each physical line closes its own
/// styles, including when a long identity splits across several rows.
fn styled<'a>(
    text: &'a str,
    secondary: impl Iterator<Item = Range<usize>> + Clone + 'a,
) -> impl fmt::Display + 'a {
    fmt::from_fn(move |f| {
        let mut start = 0;
        for span in secondary.clone() {
            f.write_str(&text[start..span.start])?;
            write!(f, "{DIM}{}{DIM:#}", &text[span.clone()])?;
            start = span.end;
        }
        f.write_str(&text[start..])
    })
}

fn styled_body<'a>(line: &'a flow::PhysicalLine<'_>) -> impl fmt::Display + 'a {
    styled(&line.body, line.secondary.iter().cloned())
}

fn placed(
    output: &mut Output<'_>,
    stream: Stream,
    line: &flow::PhysicalLine<'_>,
) -> Result<(), WriteFailure> {
    output.line(stream, format_args!("{}{}", line.prefix, styled_body(line)))
}

/// Clap uses `valid` for both the tip label and the suggested replacement.
pub(super) const fn diagnostic_styles() -> clap::builder::Styles {
    clap::builder::Styles::plain()
        .header(BOLD)
        .usage(BOLD)
        .error(BOLD_RED)
        .literal(BOLD)
        .placeholder(BOLD)
        .valid(BOLD)
        .invalid(BOLD)
}

/// Clap renders standalone help during parsing, before it returns control.
#[must_use]
pub(crate) const fn help_styles() -> clap::builder::Styles {
    diagnostic_styles().literal(CYAN).placeholder(CYAN)
}

/// Reflow a Clap synopsis without breaking individual placeholders.
pub(super) fn usage(
    output: &mut Output<'_>,
    stream: Stream,
    synopsis: &UserLine,
    styles: &clap::builder::Styles,
) -> Result<(), WriteFailure> {
    let label = styles.get_usage();
    let command = styles.get_literal();
    for (index, line) in
        flow::lines("Usage: ", "       ", synopsis, output.prose_width(stream)).enumerate()
    {
        if index == 0 {
            output.line(
                stream,
                format_args!(
                    "{label}Usage:{label:#}{}{command}{}{command:#}",
                    body_gap(&line),
                    line.body
                ),
            )?;
        } else {
            output.line(stream, format_args!("{command}{line}{command:#}"))?;
        }
    }
    Ok(())
}

/// Shared first paragraph for parser and application errors. The caller
/// supplies visible widths so styled Clap values wrap like plain ones.
pub(super) fn error_summary<'a>(
    output: &mut Output<'_>,
    words: impl Iterator<Item = (&'a str, usize)> + 'a,
) -> Result<(), WriteFailure> {
    let lines = flow::measured_lines(
        "✗ error: ",
        "         ",
        words,
        output.prose_width(Stream::Stderr),
    );
    for (index, line) in lines.enumerate() {
        if index == 0 {
            output.stderr(format_args!(
                "{RED}{ERROR}{RED:#} {BOLD_RED}error:{BOLD_RED:#}{}{}",
                body_gap(&line),
                line.body
            ))?;
        } else {
            output.stderr(format_args!("{line}"))?;
        }
    }
    Ok(())
}

/// → action/changed-item symbol.
pub const ACTION: &str = "→";
/// ✓ success symbol.
pub const SUCCESS: &str = "✓";
/// ! warning symbol.
pub const WARNING: &str = "!";
/// ✗ error symbol.
pub const ERROR: &str = "✗";

/// Wrap optional context in a dim style.
#[cfg(test)]
pub fn dim(word: &str) -> String {
    format!("{DIM}{word}{DIM:#}")
}

/// Print a → action line to stderr: something happening or about to
/// happen that isn't yet a final result. Takes an already-approved
/// [`UserLine`] rather than a generic `impl Display`/format template, so
/// callers must classify dynamic text at the call site; there is no raw
/// formatting entry
/// point left here.
pub fn action(output: &mut Output<'_>, line: &UserLine) -> Result<(), WriteFailure> {
    message(output, Status::Pending, line)
}

/// Print a ✓ success line to stderr: a routine confirmation, not the
/// command's actual stdout result.
pub fn success(output: &mut Output<'_>, line: &UserLine) -> Result<(), WriteFailure> {
    message(output, Status::Success, line)
}

/// Print a ! warning line to stderr for a problem or partial result needing attention.
pub fn caution(output: &mut Output<'_>, line: &UserLine) -> Result<(), WriteFailure> {
    message(output, Status::Warning, line)
}

impl Status {
    /// The bare, uncolored symbol -- what a reader sees with `NO_COLOR`/ANSI
    /// stripped, so it must stay unambiguous on its own.
    pub const fn symbol(self) -> &'static str {
        match self {
            Self::Pending => ACTION,
            Self::Success => SUCCESS,
            Self::Warning => WARNING,
            Self::Error => ERROR,
            Self::Added => "A",
            Self::Modified => "M",
            Self::Deleted => "D",
            Self::Conflict => "!",
            Self::Neutral => " ",
        }
    }

    /// The symbol colored according to its semantic meaning.
    const fn styled(self) -> StyledStatus {
        StyledStatus(self)
    }

    const fn style(self) -> Style {
        match self {
            Self::Success => GREEN,
            Self::Warning => YELLOW,
            Self::Error | Self::Conflict => RED,
            Self::Pending | Self::Added | Self::Modified | Self::Deleted | Self::Neutral => {
                Style::new()
            }
        }
    }
}

struct StyledStatus(Status);

impl std::fmt::Display for StyledStatus {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let style = self.0.style();
        write!(out, "{style}{}{style:#}", self.0.symbol())
    }
}

#[cfg(test)]
pub fn success_heading_text(label: &UserLine, summary: &UserLine, width: usize) -> String {
    let mut bytes = Vec::new();
    let mut stderr = Vec::new();
    let mut output = Output::new(&mut bytes, &mut stderr);
    output.set_layouts(
        super::OutputLayout::bounded(width),
        super::OutputLayout::default(),
    );
    success_heading(&mut output, Stream::Stdout, label, summary).unwrap();
    String::from_utf8(bytes)
        .unwrap()
        .trim_end_matches('\n')
        .to_owned()
}

/// Hints form one optional block, independent of the number of visible rows.
pub fn hints(
    output: &mut Output<'_>,
    stream: Stream,
    hints: &[UserLine],
) -> Result<(), WriteFailure> {
    if !hints.is_empty() {
        output.section(stream);
    }
    for hint in hints {
        list_hint(output, stream, hint)?;
    }
    Ok(())
}

fn indentation(columns: usize, width: usize) -> String {
    " ".repeat(if columns < width { columns } else { 0 })
}

/// Write a paragraph incrementally; no subsequent line is laid out after a
/// write failure. Dim is reserved for optional context, never recovery steps.
pub fn paragraph(
    output: &mut Output<'_>,
    stream: Stream,
    text: &UserLine,
    indent: usize,
) -> Result<(), WriteFailure> {
    let width = output.prose_width(stream);
    let prefix = indentation(indent, width);
    for line in flow::lines(&prefix, &prefix, text, width) {
        placed(output, stream, &line)?;
    }
    Ok(())
}

/// The flow engine omits padding for prefix-only lines. Body whitespace belongs
/// to approved text and must survive even when it begins with spaces.
const fn body_gap(line: &flow::PhysicalLine<'_>) -> &'static str {
    if line.body.is_empty() { "" } else { " " }
}

/// One status line on stderr, continued under its text.
fn message(output: &mut Output<'_>, status: Status, text: &UserLine) -> Result<(), WriteFailure> {
    let prefix = format!("{} ", status.symbol());
    for (index, line) in
        flow::lines(&prefix, "  ", text, output.prose_width(Stream::Stderr)).enumerate()
    {
        if index == 0 {
            output.line(
                Stream::Stderr,
                format_args!(
                    "{}{}{}",
                    status.styled(),
                    body_gap(&line),
                    styled_body(&line)
                ),
            )?;
        } else {
            placed(output, Stream::Stderr, &line)?;
        }
    }
    Ok(())
}

/// Semantic output methods resolve width from the destination, never the environment.
pub fn status_heading(
    output: &mut Output<'_>,
    stream: Stream,
    status: Status,
    label: &UserLine,
    summary: &UserLine,
) -> Result<(), WriteFailure> {
    let width = output.prose_width(stream);
    // Neutral headings have no status marker. Only list rows reserve a
    // blank column so their labels align with marked neighbors.
    let marker = if status == Status::Neutral {
        String::new()
    } else {
        format!("{} ", status.symbol())
    };
    let prefix = format!("{marker}{}: ", label.as_str());
    if prefix.width() >= width {
        let title = UserLine::compose([label.clone(), UserLine::authored(":")]);
        if status == Status::Neutral {
            group_title(output, stream, &title)?;
        } else {
            status_group(output, stream, status, &title)?;
        }
        if summary.wrapping_words().next().is_some() {
            paragraph(output, stream, summary, 2)?;
        }
        return Ok(());
    }
    for (index, line) in flow::lines(&prefix, "  ", summary, width).enumerate() {
        if index == 0 {
            let style = status.style();
            output.line(
                stream,
                format_args!(
                    "{style}{marker}{style:#}{BOLD}{}{BOLD:#}:{}{}",
                    label.as_str(),
                    body_gap(&line),
                    styled_body(&line)
                ),
            )?;
        } else {
            placed(output, stream, &line)?;
        }
    }
    Ok(())
}
pub fn action_heading(
    output: &mut Output<'_>,
    stream: Stream,
    label: &UserLine,
    summary: &UserLine,
) -> Result<(), WriteFailure> {
    status_heading(output, stream, Status::Pending, label, summary)
}
pub fn success_heading(
    output: &mut Output<'_>,
    stream: Stream,
    label: &UserLine,
    summary: &UserLine,
) -> Result<(), WriteFailure> {
    status_heading(output, stream, Status::Success, label, summary)
}
pub fn caution_heading(
    output: &mut Output<'_>,
    stream: Stream,
    label: &UserLine,
    summary: &UserLine,
) -> Result<(), WriteFailure> {
    status_heading(output, stream, Status::Warning, label, summary)
}
pub fn group_title(
    output: &mut Output<'_>,
    stream: Stream,
    title: &UserLine,
) -> Result<(), WriteFailure> {
    for line in flow::lines("", "", title, output.prose_width(stream)) {
        output.line(stream, format_args!("{BOLD}{line}{BOLD:#}"))?;
    }
    Ok(())
}

pub fn status_group(
    output: &mut Output<'_>,
    stream: Stream,
    status: Status,
    title: &UserLine,
) -> Result<(), WriteFailure> {
    let prefix = format!("{} ", status.symbol());
    for (index, line) in flow::lines(&prefix, "  ", title, output.prose_width(stream)).enumerate() {
        if index == 0 {
            output.line(
                stream,
                format_args!(
                    "{}{}{BOLD}{}{BOLD:#}",
                    status.styled(),
                    body_gap(&line),
                    line.body
                ),
            )?;
        } else {
            output.line(stream, format_args!("{BOLD}{line}{BOLD:#}"))?;
        }
    }
    Ok(())
}
pub fn list_hint(
    output: &mut Output<'_>,
    stream: Stream,
    text: &UserLine,
) -> Result<(), WriteFailure> {
    for line in flow::lines("hint: ", "      ", text, output.prose_width(stream)) {
        output.line(stream, format_args!("{line}"))?;
    }
    Ok(())
}
/// One row of a rendered list: a status symbol, the primary
/// identity and optional detail. Detail stacks when it cannot fit. Both `path` and
/// `metadata` are already-approved [`UserLine`]s, not raw strings --
/// the approved-line guarantee survives from the row model all the way
/// to this final renderer.
#[derive(Clone)]
pub struct ListItem<'a> {
    pub status: Status,
    pub path: &'a UserLine,
    pub metadata: Option<&'a UserLine>,
}

impl<'a> ListItem<'a> {
    pub const fn new(status: Status, path: &'a UserLine) -> Self {
        ListItem {
            status,
            path,
            metadata: None,
        }
    }

    pub const fn with_metadata(status: Status, path: &'a UserLine, metadata: &'a UserLine) -> Self {
        Self {
            status,
            path,
            metadata: Some(metadata),
        }
    }
}

/// Computed once per visible group. Only the bounded preview needs to keep
/// track of labels that would become indistinguishable after shortening.
struct RowColumns {
    total: Option<usize>,
    label: usize,
    collisions: std::collections::BTreeSet<String>,
}

const STATUS_PREFIX_COLUMNS: usize = 3;
const COLUMN_SEPARATOR: &str = "  ";
const COLUMN_GAP: usize = COLUMN_SEPARATOR.len();

/// Whether the label can stand on its own without any shortening.
pub(super) fn label_fits(columns: Option<usize>, label: &UserLine) -> bool {
    columns.is_none_or(|width| STATUS_PREFIX_COLUMNS + label_width(label) <= width)
}

/// Filesystems can supply composed or decomposed names. Compare their visible
/// forms only for collision detection, keeping the original spelling for output.
fn collision_key(label: Cow<'_, str>) -> Cow<'_, str> {
    if label.is_ascii() {
        label
    } else {
        Cow::Owned(label.nfc().collect())
    }
}

fn detail_reserve(available: usize) -> usize {
    (available / 3).min(super::layout::RESERVED_METADATA_COLUMNS)
}

// Some consoles advance by one cell per UTF-16 unit even for a joined
// emoji or a ligature. Keep normal Unicode alignment, but measure fit and
// wrapping in the same units, including ligatures spanning graphemes.
fn row_width(text: &str) -> usize {
    if text.is_ascii() {
        return text.len();
    }
    text.graphemes(true).map(grapheme_width).sum()
}

fn grapheme_width(grapheme: &str) -> usize {
    grapheme.width().max(grapheme.encode_utf16().count())
}

/// Stack a detail before shortening a name. When the name must already be
/// shortened, only let short details compete with it for the same line.
fn inline_candidate(available: usize, name: usize, detail: usize) -> bool {
    if name > available {
        detail <= detail_reserve(available.saturating_sub(COLUMN_GAP))
    } else {
        name + COLUMN_GAP + detail <= available
    }
}

pub(super) struct RenderedRow {
    pub text: String,
    pub shortened: bool,
}

impl RowColumns {
    fn measure<'a>(
        items: impl Iterator<Item = ListItem<'a>> + Clone,
        total: Option<usize>,
    ) -> Self {
        let mut label = 0;
        let mut detail = 0;
        let mut longest = 0;
        for item in items.clone() {
            let name = label_width(item.path);
            longest = longest.max(name);
            if let Some(text) = item.metadata.filter(|text| !text.as_str().is_empty()) {
                let size = label_width(text);
                // Stacked details must not push the other columns apart.
                if total.is_some_and(|width| {
                    !inline_candidate(width.saturating_sub(STATUS_PREFIX_COLUMNS), name, size)
                }) {
                    continue;
                }
                label = label.max(name);
                detail = detail.max(size);
            }
        }
        let mut layout = Self {
            total,
            label,
            collisions: Default::default(),
        };
        if let Some(width) = total {
            let available = width.saturating_sub(STATUS_PREFIX_COLUMNS + COLUMN_GAP);
            // Retain space for short decisions. Longer details get their own line.
            layout.label = label.min(available - detail.min(detail_reserve(available)));
            // Only a label too wide even on its own can be shortened.
            if longest <= width.saturating_sub(STATUS_PREFIX_COLUMNS) {
                return layout;
            }
            let mut seen = std::collections::BTreeMap::new();
            for item in items {
                let name = item.path.as_str();
                let (shown, _) = layout.place(&item);
                let entry = seen.entry(collision_key(shown));
                if let std::collections::btree_map::Entry::Occupied(previous) = &entry
                    && *previous.get() != name
                {
                    layout.collisions.insert(previous.key().to_string());
                }
                entry.or_insert(name);
            }
        }
        layout
    }

    fn gap(&self, label: &str) -> usize {
        self.label.saturating_sub(text_width(label)) + COLUMN_GAP
    }

    /// Return the visible label and whether the detail fits beside it.
    fn place<'a>(&self, item: &ListItem<'a>) -> (Cow<'a, str>, bool) {
        let name = item.path.as_str();
        let Some(width) = self.total else {
            return (Cow::Borrowed(name), true);
        };
        let available = width.saturating_sub(STATUS_PREFIX_COLUMNS);
        if let Some(detail) = item
            .metadata
            .map(UserLine::as_str)
            .filter(|s| !s.is_empty())
        {
            let size = text_width(name);
            let detail_width = text_width(detail);
            let used = self.label + COLUMN_GAP + detail_width;
            if used <= available
                && (size <= self.label
                    || (size > available && inline_candidate(available, size, detail_width)))
            {
                let shown = middle_elide(name, self.label);
                if row_width(&shown) + self.gap(&shown) + row_width(detail) <= available {
                    return (shown, true);
                }
            }
        }
        (middle_elide(name, available), false)
    }

    fn render(&self, item: &ListItem<'_>) -> RenderedRow {
        if let Some(width) = self.total
            && width <= STATUS_PREFIX_COLUMNS
        {
            return RenderedRow {
                text: ".".repeat(width),
                shortened: true,
            };
        }
        let status = item.status.styled();
        let (label, inline) = self.place(item);
        let collides = !self.collisions.is_empty()
            && self
                .collisions
                .contains(collision_key(Cow::Borrowed(&label)).as_ref());
        // Even a shortened, standalone label can overflow a narrow console.
        // Wrap its original spelling just as we do for ambiguous previews.
        let expand = collides
            || self
                .total
                .is_some_and(|width| !inline && STATUS_PREFIX_COLUMNS + row_width(&label) > width);
        let mut line = if let Some(width) = self.total
            && expand
        {
            // Reserve room for a double-width grapheme even at four columns.
            let indent = STATUS_PREFIX_COLUMNS.min(width - 2);
            let mut line = format!("{status}{}", " ".repeat(indent - 1));
            append_wrapped(&mut line, item.path, width, indent);
            line
        } else {
            format!("{status}  {label}")
        };
        if let Some(detail) = item.metadata.filter(|text| !text.as_str().is_empty()) {
            if let Some(width) = self.total
                && (expand || !inline)
            {
                let indent = (STATUS_PREFIX_COLUMNS + COLUMN_GAP).min(width - 2);
                line.push('\n');
                line.extend(std::iter::repeat_n(' ', indent));
                append_wrapped(&mut line, detail, width, indent);
            } else {
                line.extend(std::iter::repeat_n(' ', self.gap(&label)));
                write!(
                    line,
                    "{}",
                    styled(detail.as_str(), detail.secondary_ranges())
                )
                .expect("writing to a String cannot fail");
            }
        }
        RenderedRow {
            text: line,
            shortened: !expand && matches!(label, Cow::Owned(_)),
        }
    }
}

/// Reuse prose placement so an identity keeps its internal whitespace and
/// a word that exactly fills a line leaves no stray separator. Only split
/// oversized words, and only between graphemes.
fn append_wrapped(line: &mut String, text: &UserLine, width: usize, indent: usize) {
    let available = width - indent;
    let continuation = format!("\n{}", " ".repeat(indent));
    for (index, placed) in flow::lines_with("", "", text, available, row_width).enumerate() {
        if index != 0 {
            line.push_str(&continuation);
        }
        if placed.body_width <= available {
            write!(line, "{}", styled_body(&placed)).expect("writing to a String cannot fail");
            continue;
        }
        let mut used = 0;
        let mut start = 0;
        for (offset, grapheme) in placed.body.grapheme_indices(true) {
            let size = grapheme_width(grapheme);
            if used > 0 && used + size > available {
                append_fragment(line, &placed, start..offset);
                line.push_str(&continuation);
                start = offset;
                used = 0;
            }
            used += size;
        }
        append_fragment(line, &placed, start..placed.body.len());
    }
}

fn append_fragment(out: &mut String, line: &flow::PhysicalLine<'_>, part: Range<usize>) {
    let spans = line.secondary.iter().filter_map(|span| {
        let start = span.start.max(part.start);
        let end = span.end.min(part.end);
        (start < end).then(|| start - part.start..end - part.start)
    });
    write!(out, "{}", styled(&line.body[part.clone()], spans))
        .expect("writing to a String cannot fail");
}

/// Keep both the start of the path and the filename ending. Walk the two
/// ends independently so neither combining marks nor joined emoji are split.
fn middle_elide(text: &str, columns: usize) -> Cow<'_, str> {
    if text_width(text) <= columns {
        return Cow::Borrowed(text);
    }
    if columns <= 3 {
        return Cow::Owned(".".repeat(columns));
    }
    let mut available = columns - 3;
    let prefix = available / 2;
    if text.is_ascii() {
        let suffix = text.len() - (available - prefix);
        return Cow::Owned(format!("{}...{}", &text[..prefix], &text[suffix..]));
    }
    let mut start = text.len();
    let mut end = 0;
    for g in text.graphemes(true).rev() {
        let width = g.width();
        if width > available - prefix {
            break;
        }
        start -= g.len();
        available -= width;
    }
    for g in text.graphemes(true) {
        let width = g.width();
        if width > available {
            break;
        }
        end += g.len();
        available -= width;
    }
    Cow::Owned(format!("{}...{}", &text[..end], &text[start..]))
}

/// Measure only visible items. Formatting stays lazy so write failures stop work.
pub(super) fn list_items<'a>(
    items: impl Iterator<Item = ListItem<'a>> + Clone,
    columns: Option<usize>,
) -> impl Iterator<Item = RenderedRow> {
    let layout = RowColumns::measure(items.clone(), columns);
    items.map(move |item| layout.render(&item))
}

/// Full rows need only a shared label width. Write directly to the
/// destination without constructing a new padded string for every row.
#[derive(Default)]
pub(super) struct FullColumns {
    padding: String,
}

// Approved labels have no controls. Both passes can count printable ASCII by
// byte, reserving Unicode measurement for non-ASCII labels.
fn text_width(label: &str) -> usize {
    if label.is_ascii() {
        label.len()
    } else {
        label.width()
    }
}

/// The width [`FullColumns`] gives a path label, without building the label.
pub(super) fn path_width(path: &gat_core::lexical_path::GatPath) -> usize {
    text_width(&crate::presentation::display_identity(path.as_str()))
}

/// The alignment width for any approved label.
pub(super) fn label_width(label: &UserLine) -> usize {
    text_width(label.as_str())
}

impl FullColumns {
    pub(super) fn measure(label_widths: impl Iterator<Item = usize>) -> Self {
        Self {
            padding: " ".repeat(label_widths.max().unwrap_or(0)),
        }
    }

    pub(super) fn row(
        &self,
        output: &mut Output<'_>,
        stream: Stream,
        row: &super::rows::ListRow,
    ) -> Result<(), WriteFailure> {
        self.write(
            output,
            stream,
            row.status(),
            row.path().as_str(),
            row.metadata(super::layout::DetailMode::Full),
        )
    }

    /// Borrow ordinary path labels. Only identities requiring quoting allocate.
    pub(super) fn path(
        &self,
        output: &mut Output<'_>,
        stream: Stream,
        status: Status,
        path: &gat_core::lexical_path::GatPath,
        detail: Option<&UserLine>,
    ) -> Result<(), WriteFailure> {
        let label = crate::presentation::display_identity(path.as_str());
        self.write(output, stream, status, &label, detail)
    }

    fn write(
        &self,
        output: &mut Output<'_>,
        stream: Stream,
        status: Status,
        label: &str,
        detail: Option<&UserLine>,
    ) -> Result<(), WriteFailure> {
        let marker = status.styled();
        if let Some(detail) = detail.filter(|text| !text.as_str().is_empty()) {
            let padding = self.padding.get(text_width(label)..).unwrap_or_default();
            let detail = styled(detail.as_str(), detail.secondary_ranges());
            output.line(
                stream,
                format_args!(
                    "{marker}{COLUMN_SEPARATOR}{label}{padding}{COLUMN_SEPARATOR}{detail}"
                ),
            )
        } else {
            output.line(stream, format_args!("{marker}{COLUMN_SEPARATOR}{label}"))
        }
    }
}

/// Align field values within a block; stack labels on narrow terminals.
/// Protected values remain copyable even when wider than the soft limit.
pub fn fields(
    output: &mut Output<'_>,
    stream: Stream,
    fields: &[(UserLine, UserLine)],
) -> Result<(), WriteFailure> {
    let width = output.prose_width(stream);
    let widest = fields
        .iter()
        .map(|(label, _)| label_width(label))
        .max()
        .unwrap_or(0);
    let stacked = width < super::layout::MIN_TWO_COLUMN_WIDTH || widest + 4 > width / 2;
    let indent = indentation(if stacked { 2 } else { widest + 4 }, width);
    for (label, value) in fields {
        if stacked {
            let label = UserLine::compose([label.clone(), UserLine::authored(":")]);
            for line in flow::lines(&indent, &indent, &label, width) {
                output.line(stream, format_args!("{BOLD}{line}{BOLD:#}"))?;
            }
            paragraph(output, stream, value, 4)?;
        } else {
            let padding = widest - label_width(label);
            let prefix = format!("  {label}: {:padding$}", "");
            for (index, line) in flow::lines(&prefix, &indent, value, width).enumerate() {
                if index == 0 {
                    let gap = if line.body.is_empty() { 0 } else { padding + 1 };
                    output.line(
                        stream,
                        format_args!(
                            "  {BOLD}{}{BOLD:#}:{:gap$}{}",
                            label.as_str(),
                            "",
                            styled_body(&line)
                        ),
                    )?;
                } else {
                    placed(output, stream, &line)?;
                }
            }
        }
    }
    Ok(())
}

/// Hints and recovery instructions use normal contrast.
#[cfg(test)]
pub fn list_hint_text(text: &UserLine, width: usize) -> String {
    flow::lines("hint: ", "      ", text, width)
        .map(|line| line.to_string())
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
fn hint_text(text: &UserLine, width: usize) -> String {
    wrap_user_line("hint: ", text, width)
}

#[cfg(test)]
pub fn wrap_user_line(prefix: &str, text: &UserLine, width: usize) -> String {
    flow::wrap(prefix, &" ".repeat(prefix.width()), text, width)
}

#[cfg(test)]
fn wrap_with_hanging_indent(prefix: &str, text: &'static str, width: usize) -> String {
    wrap_user_line(prefix, &UserLine::authored(text), width)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::output::strip_ansi as plain;

    fn capture(width: usize, full: bool, render: impl FnOnce(&mut Output<'_>)) -> String {
        let mut bytes = Vec::new();
        let mut stderr = Vec::new();
        let mut output = Output::new(&mut bytes, &mut stderr);
        output.set_layouts(
            super::super::OutputLayout::bounded(width),
            super::super::OutputLayout::default(),
        );
        output.set_full_output(full);
        render(&mut output);
        plain(&String::from_utf8(bytes).unwrap())
    }

    #[test]
    fn secondary_spans_follow_words_across_reflow_and_grapheme_splits() {
        let text = UserLine::compose([
            UserLine::authored("same   "),
            UserLine::authored("same  same").secondary(),
            UserLine::authored(", retry"),
        ]);
        let mut bytes = Vec::new();
        let mut stderr = Vec::new();
        let mut output = Output::new(&mut bytes, &mut stderr);
        output.set_layouts(super::super::OutputLayout::bounded(10), Default::default());
        paragraph(&mut output, Stream::Stdout, &text, 0).unwrap();
        assert_eq!(
            String::from_utf8(bytes).unwrap(),
            format!("same {}\n{},\nretry\n", dim("same"), dim("same")),
        );

        let detail = UserLine::compose([
            UserLine::identifier("日  本語").secondary(),
            UserLine::authored("!"),
        ])
        .unbroken();
        let mut row = String::new();
        append_wrapped(&mut row, &detail, 6, 2);
        assert_eq!(row, format!("{}\n  {}\n  !", dim("日  "), dim("本語")));
    }

    #[test]
    fn neutral_headings_start_at_the_margin_even_when_stacked() {
        for width in [10, 40] {
            let text = capture(width, false, |output| {
                status_heading(
                    output,
                    Stream::Stdout,
                    Status::Neutral,
                    &UserLine::authored("Results"),
                    &UserLine::authored("none selected"),
                )
                .unwrap();
            });
            assert!(text.starts_with("Results:"), "{text}");
        }
    }

    #[test]
    fn an_empty_heading_summary_does_not_create_an_extra_block_when_stacked() {
        for width in [1, 8, 40, 100] {
            let rendered = capture(width, false, |output| {
                success_heading(
                    output,
                    Stream::Stdout,
                    &UserLine::authored("Summary"),
                    &UserLine::authored(""),
                )
                .unwrap();
            });
            assert!(!rendered.ends_with("\n\n"));
            assert!(rendered.contains("Summary:"));
        }
    }

    #[test]
    fn durable_elements_share_width_and_keep_prose_in_full_mode() {
        let body = UserLine::authored("A few files need care before the next sync can start.");
        for width in [20, 39, 40, 80, 100, 140] {
            let render = |output: &mut Output<'_>| {
                super::success_heading(output, Stream::Stdout, &UserLine::authored("Sync"), &body)
                    .unwrap();
                super::list_hint(output, Stream::Stdout, &body).unwrap();
                super::paragraph(output, Stream::Stdout, &body.clone().secondary(), 0).unwrap();
                super::fields(
                    output,
                    Stream::Stdout,
                    &[(UserLine::authored("Note"), body.clone())],
                )
                .unwrap();
            };
            let compact = capture(width, false, render);
            assert_eq!(compact, capture(width, true, render));
            for line in compact.lines() {
                assert!(line.width() <= width.min(100), "{width}: {line:?}");
            }
        }
    }

    #[test]
    fn fields_stack_below_minimum_and_align_continuation_values() {
        let entries = [(
            UserLine::authored("Note"),
            UserLine::authored("A few files need care before the next sync can start."),
        )];
        let narrow = capture(39, false, |output| {
            super::fields(output, Stream::Stdout, &entries).unwrap();
        });
        assert!(narrow.starts_with("  Note:\n    A few"));
        assert!(narrow.lines().skip(1).all(|line| line.starts_with("    ")));
        let wide = capture(40, false, |output| {
            super::fields(output, Stream::Stdout, &entries).unwrap();
        });
        assert!(wide.starts_with("  Note: A few"));
        assert!(
            wide.lines()
                .skip(1)
                .all(|line| line.starts_with("        "))
        );
    }

    #[test]
    fn stream_widths_are_independent_and_zero_is_normalized() {
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let mut output = Output::new(&mut stdout, &mut stderr);
        output.set_layouts(
            super::super::OutputLayout::bounded(20),
            super::super::OutputLayout::bounded(80),
        );
        let text = UserLine::authored("A few files need care before the next sync can start.");
        super::list_hint(&mut output, Stream::Stdout, &text).unwrap();
        super::list_hint(&mut output, Stream::Stderr, &text).unwrap();
        assert!(plain(&String::from_utf8(stdout).unwrap()).lines().count() > 1);
        assert_eq!(
            plain(&String::from_utf8(stderr).unwrap()).lines().count(),
            1
        );
        assert_eq!(super::super::OutputLayout::bounded(0).prose_width(), 1);
    }

    #[test]
    fn field_values_preserve_spaces_and_escaped_controls() {
        let value = UserLine::identifier("  日本語 file  \n\u{1b}");
        for width in [1, 8, 39, 40, 100] {
            let rendered = capture(width, false, |output| {
                super::fields(
                    output,
                    Stream::Stdout,
                    &[(UserLine::authored("Path"), value.clone())],
                )
                .unwrap();
            });
            assert!(rendered.contains(value.as_str()));
            assert!(!rendered.contains('\u{1b}'));
        }
    }

    #[test]
    fn group_headings_preserve_protected_spaces_and_do_not_pad_empty_prefixes() {
        for width in [1, 2, 8, 40, 100] {
            let title = UserLine::identifier("  release  ");
            let rendered = capture(width, false, |output| {
                status_group(output, Stream::Stdout, Status::Success, &title).unwrap();
            });
            assert!(rendered.contains(title.as_str()));
            if width <= 2 {
                assert_eq!(rendered.lines().next(), Some("✓"));
            }
        }
    }

    #[test]
    fn indentation_collapses_consistently_when_it_consumes_the_width() {
        for width in [1, 2] {
            let rendered = capture(width, false, |output| {
                paragraph(output, Stream::Stdout, &UserLine::authored("a b"), 2).unwrap();
            });
            assert_eq!(rendered, "a\nb\n");
        }
    }

    #[test]
    fn field_styling_keeps_whitespace_labels_explicit() {
        let mut bytes = Vec::new();
        super::fields(
            &mut Output::new(&mut bytes, &mut Vec::new()),
            Stream::Stdout,
            &[(UserLine::identifier(" "), UserLine::authored("value"))],
        )
        .unwrap();
        let rendered = String::from_utf8(bytes).unwrap();
        assert_eq!(rendered, format!("  {BOLD}\" \"{BOLD:#}: value\n"));
    }

    fn fields(entries: &[(UserLine, UserLine)]) -> Vec<String> {
        let mut bytes = Vec::new();
        super::fields(
            &mut Output::new(&mut bytes, &mut Vec::new()),
            Stream::Stdout,
            entries,
        )
        .unwrap();
        String::from_utf8(bytes)
            .unwrap()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    fn row_text<'a>(
        items: impl Iterator<Item = ListItem<'a>> + Clone,
        columns: Option<usize>,
    ) -> impl Iterator<Item = String> {
        super::list_items(items, columns).map(|row| row.text)
    }

    fn list_items(items: &[ListItem<'_>]) -> Vec<String> {
        row_text(items.iter().cloned(), None).collect()
    }

    #[test]
    fn uncut_text_is_borrowed_and_collisions_are_shown_in_full() {
        assert!(matches!(middle_elide("日本語", 6), Cow::Borrowed(_)));
        let labels = [
            "shared/very-long-prefix-one/common-suffix.bin",
            "shared/very-long-prefix-two/common-suffix.bin",
        ]
        .map(UserLine::identifier);
        let lines = row_text(
            labels
                .iter()
                .map(|label| ListItem::new(Status::Neutral, label)),
            Some(24),
        );
        for (line, label) in lines.zip(&labels) {
            assert_eq!(
                plain(&line)
                    .lines()
                    .map(str::trim_start)
                    .collect::<String>(),
                label.as_str()
            );
        }
    }

    #[test]
    fn canonically_equivalent_previews_expand_in_their_original_spelling() {
        let names = [
            "é-long-prefix-A-same.bin",
            "e\u{301}-long-prefix-B-same.bin",
        ]
        .map(UserLine::identifier);
        let items = names
            .iter()
            .map(|name| ListItem::new(Status::Neutral, name));
        for (row, name) in row_text(items, Some(12)).zip(&names) {
            let text = plain(&row);
            assert_eq!(text.split_whitespace().collect::<String>(), name.as_str());
        }
    }

    #[test]
    fn colliding_wide_names_wrap_even_next_to_the_status_marker() {
        let names = ["日本語", "日本画"].map(UserLine::identifier);
        for width in 4..=9 {
            let items = names.iter().map(|name| ListItem::new(Status::Added, name));
            for (row, name) in row_text(items, Some(width)).zip(&names) {
                let text = plain(&row);
                assert!(text.lines().all(|line| line.width() <= width), "{text}");
                assert_eq!(
                    text[1..].split_whitespace().collect::<String>(),
                    name.as_str()
                );
            }
        }
    }

    #[test]
    fn every_status_symbol_has_the_width_reserved_by_row_layout() {
        for status in [
            Status::Pending,
            Status::Success,
            Status::Warning,
            Status::Error,
            Status::Added,
            Status::Modified,
            Status::Deleted,
            Status::Conflict,
            Status::Neutral,
        ] {
            assert_eq!(status.symbol().width() + COLUMN_GAP, STATUS_PREFIX_COLUMNS);
        }
    }

    #[test]
    fn bounded_rows_fit_unicode_and_ansi_at_every_width() {
        let path = UserLine::identifier("日本語/e\u{301}/👩‍💻/long-file-name.bin\n\t\u{1b}[31m");
        let meta = UserLine::authored("new, cached (mount extremely-long-name)");
        for width in 0..=150 {
            let row = row_text(
                std::iter::once(ListItem::with_metadata(Status::Added, &path, &meta)),
                Some(width),
            )
            .next()
            .unwrap();
            let plain = plain(&row);
            assert!(
                plain.lines().all(|line| line.width() <= width),
                "width {width}: {plain:?}"
            );
            assert!(!plain.contains(['\r', '\t', '\u{1b}']));
        }
        assert_eq!(middle_elide("e\u{301}abcdef", 5), "e\u{301}...f");
        assert_eq!(middle_elide("👩‍💻abcdef", 7), "👩‍💻...ef");
        assert_eq!(middle_elide("abcdefgh", 6), "a...gh");
        assert_eq!(middle_elide("abcdefgh", 7), "ab...gh");
    }

    #[test]
    fn joined_emoji_and_flags_fit_both_stacked_and_inline_rows() {
        let detail = UserLine::authored("new, cached");
        let long = UserLine::identifier("a-long-path-that-needs-shortening-at-this-width.bin");
        for emoji in ["👩‍👩‍👧‍👦", "👩‍💻", "🇨🇦"] {
            let name = UserLine::identifier(&format!("東京/two words {emoji}.bin"));
            let items = [
                ListItem::with_metadata(Status::Added, &name, &detail),
                ListItem::with_metadata(Status::Added, &long, &detail),
            ];
            for width in 20..=40 {
                let row = row_text(items.iter().cloned(), Some(width)).next().unwrap();
                for line in plain(&row).lines() {
                    // This fixture contains two double-width BMP characters.
                    let cells = line.encode_utf16().count() + line.matches(['東', '京']).count();
                    assert!(cells <= width, "{width}: {line:?}");
                }
            }
            let narrow = row_text(items.iter().cloned(), Some(39)).next().unwrap();
            assert_eq!(
                plain(&narrow),
                format!("A  {}\n     new, cached", name.as_str())
            );
            let wide = row_text(items.into_iter(), Some(80)).next().unwrap();
            assert!(!wide.contains('\n'));
        }
    }

    #[test]
    fn ligatures_spanning_graphemes_fit_on_consoles_without_shaping() {
        let name = UserLine::identifier(&"لا".repeat(10));
        let detail = UserLine::authored("ready");
        for metadata in [None, Some(&detail)] {
            let item = ListItem {
                status: Status::Added,
                path: &name,
                metadata,
            };
            let rendered = row_text(std::iter::once(item), Some(20)).next().unwrap();
            let text = plain(&rendered);
            assert!(
                text.lines().all(|line| line.encode_utf16().count() <= 20),
                "{text}"
            );
            assert!(
                text.split_whitespace()
                    .collect::<String>()
                    .contains(name.as_str()),
                "{text}"
            );
        }
    }

    #[test]
    fn long_details_stack_without_losing_content() {
        let label = UserLine::authored("origin");
        let detail = UserLine::identifier(&"x".repeat(180));
        for width in 40..=200 {
            let line = row_text(
                std::iter::once(ListItem::with_metadata(Status::Success, &label, &detail)),
                Some(width),
            )
            .next()
            .unwrap();
            let text = plain(&line);
            assert!(text.lines().all(|line| line.width() <= width));
            assert_eq!(text.matches('x').count(), 180);
            assert_eq!(text.contains('\n'), width < 191);
        }
    }

    #[test]
    fn oversized_rows_with_stacked_details_do_not_pad_short_neighbors() {
        let label = UserLine::identifier(&"path".repeat(12));
        let detail = UserLine::authored("a long explanation that cannot fit next to its label");
        let short = UserLine::authored("b.bin");
        let ready = UserLine::authored("ready");
        let items = [
            ListItem::with_metadata(Status::Success, &short, &ready),
            ListItem::with_metadata(Status::Warning, &label, &detail),
        ];
        let mut lines = row_text(items.into_iter(), Some(39));
        assert_eq!(plain(&lines.next().unwrap()), "✓  b.bin  ready");
        let long = plain(&lines.next().unwrap());
        assert!(
            long.contains("...") && long.contains("\n     a long"),
            "{long}"
        );
    }

    #[test]
    fn stack_before_shortening_a_label_that_fits_on_its_own() {
        let path = UserLine::identifier("training/run-012/model.bin");
        let label = UserLine::identifier("b.bin");
        let detail = UserLine::authored("uncached");
        let items = [
            ListItem::with_metadata(Status::Warning, &path, &detail),
            ListItem::with_metadata(Status::Warning, &label, &detail),
        ];
        let lines: Vec<_> = row_text(items.into_iter(), Some(32))
            .map(|line| plain(&line))
            .collect();
        assert_eq!(lines[0], "!  training/run-012/model.bin\n     uncached");
        assert_eq!(lines[1], "!  b.bin  uncached");
    }

    #[test]
    fn stacked_details_keep_exact_fits_and_significant_spaces() {
        let mut text = String::new();
        append_wrapped(&mut text, &UserLine::authored("12345678 next word"), 10, 2);
        assert_eq!(text, "12345678\n  next\n  word");
        text.clear();
        append_wrapped(&mut text, &UserLine::identifier("abc  de  fg"), 10, 2);
        assert_eq!(text.replace("\n  ", ""), "abc  de  fg");
        text.clear();
        append_wrapped(&mut text, &UserLine::authored("one 👩‍💻"), 8, 2);
        assert_eq!(text, "one\n  👩‍💻");
    }

    #[test]
    fn rows_without_details_do_not_take_space_from_other_rows_metadata() {
        let short = UserLine::authored("origin");
        let long = UserLine::identifier(&"label".repeat(30));
        let detail = UserLine::identifier(&"detail".repeat(10));
        let empty = UserLine::authored("");
        for metadata in [None, Some(&empty)] {
            let items = [
                ListItem::with_metadata(Status::Success, &short, &detail),
                ListItem {
                    status: Status::Success,
                    path: &long,
                    metadata,
                },
            ];
            for width in [40, 80, 200] {
                let together: Vec<_> = row_text(items.iter().cloned(), Some(width)).collect();
                for (item, line) in items.iter().zip(together) {
                    let alone = row_text(std::iter::once(item.clone()), Some(width))
                        .next()
                        .unwrap();
                    assert_eq!(line, alone);
                }
            }
        }
    }

    #[test]
    fn short_decisions_survive_the_field_stacking_threshold() {
        let path = UserLine::authored("data.bin");
        let detail = UserLine::authored("cached");
        for (width, expected) in [(39, "✓  data.bin  cached"), (40, "✓  data.bin  cached")] {
            let line = row_text(
                std::iter::once(ListItem::with_metadata(Status::Success, &path, &detail)),
                Some(width),
            )
            .next()
            .unwrap();
            assert_eq!(plain(&line), expected);
        }
    }

    #[test]
    fn bounded_metadata_aligns_and_hidden_rows_do_not_affect_columns() {
        let short = UserLine::authored("short");
        let long = UserLine::authored("a-very-long-label-that-needs-truncation");
        let new = UserLine::authored("new");
        let cached = UserLine::authored("cached");
        let items = [
            ListItem::with_metadata(Status::Added, &short, &new),
            ListItem::with_metadata(Status::Success, &long, &cached),
        ];
        let lines: Vec<_> = row_text(items.iter().cloned(), Some(40))
            .map(|line| plain(&line))
            .collect();
        assert_eq!(
            lines[0][..lines[0].find("new").unwrap()].width(),
            lines[1][..lines[1].find("cached").unwrap()].width()
        );
        let only = row_text(items.iter().take(1).cloned(), Some(40))
            .next()
            .unwrap();
        assert_eq!(plain(&only), "A  short  new");
    }

    #[test]
    fn list_formatting_stops_when_the_consumer_stops() {
        let path = UserLine::authored("path");
        let visits = std::cell::Cell::new(0);
        let items = (0..10).map(|_| {
            visits.set(visits.get() + 1);
            ListItem::new(Status::Success, &path)
        });
        let mut lines = row_text(items, None);
        assert_eq!(visits.get(), 10); // Width pass only.
        assert!(lines.next().is_some());
        drop(lines); // A failed writer does not request another row.
        assert_eq!(visits.get(), 11);
    }

    #[test]
    fn result_hints_align_continuations_and_preserve_identities() {
        let hint = UserLine::compose([
            UserLine::authored("Paths owned by mount '"),
            UserLine::identifier("my mount"),
            UserLine::authored("' at target '"),
            UserLine::path_text("data  files/日本語.bin"),
            UserLine::authored("' were skipped."),
        ]);
        let wrapped = hint_text(&hint, 28);
        assert!(wrapped.contains("'my mount'"));
        assert!(wrapped.contains("'data  files/日本語.bin'"));
        assert!(wrapped.lines().count() > 1);
        assert!(wrapped.lines().all(|line| line.width() <= 28), "{wrapped}");
        assert!(
            wrapped
                .lines()
                .skip(1)
                .filter(|line| !line.contains("日本語"))
                .all(|line| line.starts_with("      "))
        );
        assert_eq!(
            hint_text(&UserLine::authored("Nothing skipped."), 100),
            "hint: Nothing skipped."
        );
    }

    #[test]
    fn wrap_breaks_at_width_without_splitting_words() {
        let text = "the quick brown fox jumps over the lazy dog";
        let wrapped = wrap_with_hanging_indent("", text, 15);
        for line in wrapped.lines() {
            assert!(line.len() <= 15, "line too long: {line:?}");
        }
        // No words lost or mangled by the wrap.
        assert_eq!(
            wrapped.split_whitespace().collect::<Vec<_>>(),
            text.split_whitespace().collect::<Vec<_>>()
        );
    }

    #[test]
    fn wrap_leaves_short_text_on_one_line() {
        assert_eq!(
            wrap_with_hanging_indent("", "short message", 100),
            "short message"
        );
    }

    #[test]
    fn wrap_with_hanging_indent_aligns_continuation_lines_under_the_body_not_the_prefix() {
        let text = "resolve the conflict in the working tree then run gat sync again to finish";
        let wrapped = wrap_with_hanging_indent("hint: ", text, 30);
        let lines: Vec<&str> = wrapped.lines().collect();
        assert!(
            lines.len() > 1,
            "expected the hint to wrap onto more than one line"
        );
        assert!(lines[0].starts_with("hint: "));
        for line in &lines[1..] {
            // Continuation lines align under the first line's text, not
            // under "hint: " itself, and don't repeat the prefix.
            assert!(line.starts_with("      "));
            assert!(!line.trim_start().starts_with("hint:"));
        }
        // No words lost or mangled by the wrap.
        assert_eq!(
            wrapped.split_whitespace().skip(1).collect::<Vec<_>>(),
            text.split_whitespace().collect::<Vec<_>>()
        );
    }

    #[test]
    fn actions_and_file_changes_keep_the_terminal_foreground() {
        for status in [
            Status::Pending,
            Status::Added,
            Status::Modified,
            Status::Deleted,
        ] {
            assert_eq!(status.styled().to_string(), status.symbol());
        }
    }

    #[test]
    fn status_symbols_only_share_the_attention_marker() {
        let all = [
            Status::Pending,
            Status::Success,
            Status::Warning,
            Status::Error,
            Status::Added,
            Status::Modified,
            Status::Deleted,
            Status::Conflict,
            Status::Neutral,
        ];
        let symbols: Vec<&str> = all.iter().map(|s| s.symbol()).collect();
        let unique: std::collections::HashSet<&&str> = symbols.iter().collect();
        assert_eq!(unique.len(), symbols.len() - 1);
        assert_eq!(Status::Warning.symbol(), "!");
        assert_eq!(Status::Conflict.symbol(), "!");
    }

    #[test]
    fn list_heading_keeps_symbol_and_label_when_ansi_stripped() {
        let heading = success_heading_text(
            &UserLine::identifier("Tracked files"),
            &UserLine::number(24),
            100,
        );
        assert_eq!(plain(&heading), "✓ Tracked files: 24");
    }

    #[test]
    fn list_items_align_metadata_by_longest_path() {
        let path_a = UserLine::identifier("data/report.csv");
        let path_b = UserLine::identifier("assets/image.png");
        let metadata = UserLine::identifier("local ↔ remote");
        let items = vec![
            ListItem::with_metadata(Status::Conflict, &path_a, &metadata),
            ListItem::with_metadata(Status::Conflict, &path_b, &metadata),
        ];
        let lines = list_items(&items);
        let plain_lines: Vec<String> = lines.iter().map(|l| plain(l)).collect();
        // Both metadata columns start at the same offset.
        let offset = |line: &str| line.find("local").unwrap();
        assert_eq!(offset(&plain_lines[0]), offset(&plain_lines[1]));
    }

    #[test]
    fn list_item_without_metadata_has_no_trailing_gap() {
        let path = UserLine::identifier("Cargo.toml");
        let item = ListItem::new(Status::Success, &path);
        let line = plain(&list_items(&[item])[0]);
        assert_eq!(line, "✓  Cargo.toml");
    }

    #[test]
    fn list_alignment_and_wrapping_use_terminal_columns() {
        let a = UserLine::identifier("界.bin");
        let b = UserLine::identifier("e\u{301}.bin");
        let detail = UserLine::authored("value");
        let lines = list_items(&[
            ListItem::with_metadata(Status::Success, &a, &detail),
            ListItem::with_metadata(Status::Success, &b, &detail),
        ]);
        let columns: Vec<_> = lines
            .iter()
            .map(|line| {
                let plain = plain(line);
                plain[..plain.find("value").unwrap()].width()
            })
            .collect();
        assert_eq!(columns, [11, 11]);
        assert_eq!(wrap_with_hanging_indent("", "界 界 界", 5), "界 界\n界");
        assert_eq!(
            wrap_with_hanging_indent("", "e\u{301} e\u{301}", 3),
            "e\u{301} e\u{301}"
        );
    }

    #[test]
    fn fields_and_row_metadata_retain_normal_contrast() {
        let label = UserLine::authored("url");
        let value = UserLine::identifier("storage/path with spaces");
        let field = fields(&[(label.clone(), value.clone())]).remove(0);
        assert!(!field.contains("\x1b[2m"));
        assert!(field.ends_with(value.as_str()));
        for status in [
            Status::Success,
            Status::Warning,
            Status::Error,
            Status::Conflict,
            Status::Neutral,
        ] {
            let line = list_items(&[ListItem::with_metadata(status, &label, &value)]).remove(0);
            assert!(line.ends_with(value.as_str()), "{line:?}");
        }
        let ordinary =
            list_items(&[ListItem::with_metadata(Status::Success, &label, &value)]).remove(0);
        assert!(!ordinary.contains("\x1b[2m"));
    }

    #[test]
    fn fields_align_values_and_preserve_repeated_patterns() {
        let path = UserLine::authored("Path");
        let include = UserLine::authored("Include");
        let a = UserLine::identifier("data files");
        let b = UserLine::identifier("**/*, final.bin");
        let rendered = fields(&[(path, a.clone()), (include.clone(), b), (include, a)]);
        let plain: Vec<_> = rendered.iter().map(|line| plain(line)).collect();
        assert_eq!(
            plain,
            [
                "  Path:    data files",
                "  Include: **/*, final.bin",
                "  Include: data files"
            ]
        );
    }
}
