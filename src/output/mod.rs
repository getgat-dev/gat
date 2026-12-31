//! The output boundary: everything that decides *how* (and whether)
//! something is shown to the user lives under this module, kept separate
//! from `gat-command` (which only returns data) and `app` (which only
//! dispatches). `progress` is the transient, stderr-only sibling of
//! `render`'s durable `Outcome` rendering, and `records` is its
//! machine-readable sibling: unstyled data written past the presentation
//! stream's filtering.

pub(crate) mod cleanup;
pub mod error;
mod flow;
mod layout;
mod list;
pub mod notices;
pub mod progress;
mod records;
pub mod render;
mod rows;
mod standard_stream;
pub(crate) mod sync_summary;
mod system;
mod terminal;
pub mod usage;
mod writer;

pub use layout::{OutputLayout, ReportPaths};
pub use records::{FileListing, RecordFormat};
pub use standard_stream::StandardStream;
pub use writer::{Output, Stream, WriteFailure};

pub(crate) use terminal::CLAP_STYLES;

/// Renders with one layout for both streams and returns the styled text of
/// `stream`. The other stream must stay empty.
#[cfg(test)]
fn rendered(
    stream: Stream,
    layout: OutputLayout,
    render: impl FnOnce(&mut Output<'_>) -> Result<(), WriteFailure>,
) -> String {
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let mut output = Output::new(&mut stdout, &mut stderr);
    output.set_layouts(layout, layout);
    render(&mut output).unwrap();
    let (written, unused) = match stream {
        Stream::Stdout => (stdout, stderr),
        Stream::Stderr => (stderr, stdout),
    };
    assert!(unused.is_empty());
    String::from_utf8(written).unwrap()
}

/// Exercise the process adapter's ANSI stripping in renderer tests.
#[cfg(test)]
pub(crate) fn strip_ansi(text: &str) -> String {
    use std::io::Write;
    let mut output = anstream::StripStream::new(Vec::new());
    output.write_all(text.as_bytes()).unwrap();
    String::from_utf8(output.into_inner()).unwrap()
}
