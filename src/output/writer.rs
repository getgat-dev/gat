//! Borrowed destinations for durable output. Destination policy (including
//! color stripping) belongs to the caller, not the renderer.
use std::fmt;
use std::io::{self, Write};

/// Batches a full report or listing into few system calls.
pub(super) const BUFFER_CAPACITY: usize = 64 * 1024;

/// The destination whose write or flush failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stream {
    Stdout,
    Stderr,
}

#[derive(Clone, Copy)]
enum StreamState {
    Empty,
    Content,
    SeparatorPending,
    Failed(io::ErrorKind),
}

/// A stream-aware failure; technical source text is never rendered.
#[derive(Debug, thiserror::Error)]
#[error("output write failed")]
pub struct WriteFailure {
    pub stream: Stream,
    #[source]
    pub source: io::Error,
}

/// Writers borrowed for one rendering pass. No operation is executed here.
///
/// Flushing policy: stderr is flushed after every [`Output::line`] and once
/// after each [`Output::lines`] block. Stdout may be a buffered writer and is
/// flushed only before the next stderr output or record batch (so the two
/// streams keep their written order) and at the end of a rendering pass, so
/// buffered destination failures still reach the caller.
/// A renderer stops on its first failure, including a broken pipe. The process
/// boundary decides the exit status. A failed write may leave a partial prefix.
/// Subsequent rendering passes abandon that stream without retrying its buffer.
pub struct Output<'a> {
    stdout: &'a mut dyn Write,
    stderr: &'a mut dyn Write,
    records: Option<&'a mut dyn Write>,
    layouts: [super::OutputLayout; 2],
    /// Streams holding written but unflushed presentation lines.
    pending: [bool; 2],
    states: [StreamState; 2],
}

impl<'a> Output<'a> {
    pub fn new(stdout: &'a mut dyn Write, stderr: &'a mut dyn Write) -> Self {
        Self {
            stdout,
            stderr,
            records: None,
            layouts: [super::OutputLayout::default(); 2],
            pending: [false; 2],
            states: [StreamState::Empty; 2],
        }
    }

    /// Route machine-readable records to `records` instead of the `stdout`
    /// writer. The process boundary passes its unfiltered standard output
    /// here: a presentation filter such as ANSI stripping would alter record
    /// data (it drops DEL, which is a valid path character).
    #[must_use]
    pub fn with_record_stream(mut self, records: &'a mut dyn Write) -> Self {
        self.records = Some(records);
        self
    }

    /// Set per-stream policies at the process boundary; writers do not inspect terminals.
    pub const fn set_layouts(&mut self, stdout: super::OutputLayout, stderr: super::OutputLayout) {
        self.layouts = [stdout, stderr];
    }

    pub(crate) const fn layout(&self, stream: Stream) -> super::OutputLayout {
        self.layouts[stream as usize]
    }

    /// Width for help and paragraphs on this destination, including when redirected.
    #[must_use]
    pub fn prose_width(&self, stream: Stream) -> usize {
        self.layout(stream).prose_width()
    }

    /// Completeness is independent of the detected stream widths.
    pub fn set_full_output(&mut self, full: bool) {
        for layout in &mut self.layouts {
            *layout = layout.with_full_output(full);
        }
    }

    /// Flush presentation lines written to stdout since the last flush.
    pub(crate) fn flush_stdout(&mut self) -> Result<(), WriteFailure> {
        self.flush(Stream::Stdout)
    }

    fn flush(&mut self, stream: Stream) -> Result<(), WriteFailure> {
        if !std::mem::take(&mut self.pending[stream as usize]) {
            return Ok(());
        }
        self.writer(stream)
            .flush()
            .map_err(|source| self.failure(stream, source))
    }

    const fn writer(&mut self, stream: Stream) -> &mut (dyn Write + 'a) {
        match stream {
            Stream::Stdout => self.stdout,
            Stream::Stderr => self.stderr,
        }
    }

    fn failure(&mut self, stream: Stream, source: io::Error) -> WriteFailure {
        self.states[stream as usize] = StreamState::Failed(source.kind());
        WriteFailure { stream, source }
    }

    fn check_stream(&self, stream: Stream) -> Result<(), WriteFailure> {
        if let StreamState::Failed(kind) = self.states[stream as usize] {
            return Err(WriteFailure {
                stream,
                source: kind.into(),
            });
        }
        Ok(())
    }

    /// Commit a separator only when a second block arrives on this stream.
    pub(crate) const fn section(&mut self, stream: Stream) {
        let state = &mut self.states[stream as usize];
        if matches!(state, StreamState::Content) {
            *state = StreamState::SeparatorPending;
        }
    }

    /// Separate stderr from the next output on either stream. A subsequent
    /// section request must not insert a second blank line.
    pub(crate) fn end_stderr_block(&mut self) -> Result<(), WriteFailure> {
        self.stderr(format_args!(""))?;
        self.states[Stream::Stderr as usize] = StreamState::Empty;
        Ok(())
    }

    pub(crate) fn line(
        &mut self,
        stream: Stream,
        args: fmt::Arguments<'_>,
    ) -> Result<(), WriteFailure> {
        self.lines(stream, |lines| lines.line(args))
    }

    /// Write consecutive lines to one stream and flush stderr once behind them,
    /// also when `write` stops early. `write` can reach no other stream, so the
    /// two streams keep their written order.
    pub(crate) fn lines(
        &mut self,
        stream: Stream,
        write: impl FnOnce(&mut Lines<'_, 'a>) -> Result<(), WriteFailure>,
    ) -> Result<(), WriteFailure> {
        if stream == Stream::Stderr {
            self.flush_stdout()?;
        }
        let written = write(&mut Lines {
            output: self,
            stream,
        });
        let flushed = match stream {
            Stream::Stdout => Ok(()),
            Stream::Stderr => self.flush(stream),
        };
        written.and(flushed)
    }

    /// Deliver a complete listing in one buffered pass without terminal layout.
    pub(crate) fn stdout_records(
        &mut self,
        encode: impl FnOnce(&mut io::BufWriter<&mut dyn Write>) -> io::Result<()>,
    ) -> Result<(), WriteFailure> {
        self.check_stream(Stream::Stdout)?;
        self.flush_stdout()?;
        let destination: &mut dyn Write = match &mut self.records {
            Some(records) => &mut **records,
            None => self.stdout,
        };
        let mut writer = io::BufWriter::with_capacity(BUFFER_CAPACITY, destination);
        let result = encode(&mut writer).and_then(|()| writer.flush());
        // Dropping a buffered writer would retry bytes after a write failure.
        drop(writer.into_parts());
        result.map_err(|source| self.failure(Stream::Stdout, source))
    }

    pub(crate) fn stderr(&mut self, args: fmt::Arguments<'_>) -> Result<(), WriteFailure> {
        self.line(Stream::Stderr, args)
    }
}

/// The one stream that an [`Output::lines`] block writes to.
pub(crate) struct Lines<'o, 'a> {
    output: &'o mut Output<'a>,
    stream: Stream,
}

impl Lines<'_, '_> {
    pub(crate) fn line(&mut self, args: fmt::Arguments<'_>) -> Result<(), WriteFailure> {
        let Self { output, stream } = self;
        let stream = *stream;
        output.check_stream(stream)?;
        let separator = if matches!(
            output.states[stream as usize],
            StreamState::SeparatorPending
        ) {
            "\n"
        } else {
            ""
        };
        let result = output
            .writer(stream)
            .write_fmt(format_args!("{separator}{args}\n"));
        // A failed write may leave buffered bytes, which no flush may retry.
        output.pending[stream as usize] = result.is_ok();
        result.map_err(|source| output.failure(stream, source))?;
        output.states[stream as usize] = StreamState::Content;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::Outcome;
    use crate::error::Diagnostic;

    struct FailingWriter {
        bytes: Vec<u8>,
        remaining: usize,
        kind: io::ErrorKind,
        fail_flush: bool,
        failures: usize,
    }

    impl Write for FailingWriter {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            if self.remaining == 0 {
                self.failures += 1;
                return Err(io::Error::new(self.kind, "SECRET technical sentinel"));
            }
            let n = self.remaining.min(buf.len());
            self.bytes.extend_from_slice(&buf[..n]);
            self.remaining -= n;
            Ok(n)
        }

        fn flush(&mut self) -> io::Result<()> {
            if self.fail_flush {
                Err(io::Error::new(self.kind, "SECRET flush sentinel"))
            } else {
                Ok(())
            }
        }
    }

    fn status() -> Outcome {
        Outcome::Status(gat_command::StatusOutcome::NoTrackedFiles)
    }

    #[test]
    fn wrapped_elements_stop_after_the_first_failed_stderr_flush() {
        use crate::output::terminal as ui;
        use crate::presentation::UserLine;
        for kind in 0..3 {
            let mut writer = FailingWriter {
                bytes: Vec::new(),
                remaining: usize::MAX,
                kind: io::ErrorKind::Other,
                fail_flush: true,
                failures: 0,
            };
            let mut unused = Vec::new();
            let mut output = Output::new(&mut unused, &mut writer);
            output.set_layouts(
                crate::output::OutputLayout::default(),
                crate::output::OutputLayout::bounded(20),
            );
            let text = UserLine::authored("A few files need care before the next sync can start.");
            let result = match kind {
                0 => ui::list_hint(&mut output, Stream::Stderr, &text),
                1 => ui::success_heading(
                    &mut output,
                    Stream::Stderr,
                    &UserLine::authored("Sync"),
                    &text,
                ),
                _ => ui::fields(
                    &mut output,
                    Stream::Stderr,
                    &[(UserLine::authored("Note"), text)],
                ),
            };
            assert_eq!(result.unwrap_err().stream, Stream::Stderr);
            assert_eq!(
                std::str::from_utf8(&writer.bytes).unwrap().lines().count(),
                1
            );
            assert!(unused.is_empty());
        }
    }

    /// Records every non-blank write and every flush of both streams, in order.
    struct Journal<'a>(&'a std::cell::RefCell<Vec<String>>, &'static str);

    impl Write for Journal<'_> {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            let text = String::from_utf8_lossy(buf);
            if !text.trim().is_empty() {
                self.0
                    .borrow_mut()
                    .push(format!("{} {}", self.1, text.trim_end()));
            }
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            self.0.borrow_mut().push(format!("{} flush", self.1));
            Ok(())
        }
    }

    #[test]
    fn stdout_is_flushed_only_before_stderr_and_at_the_end_of_a_pass() {
        let journal = std::cell::RefCell::new(Vec::new());
        let mut stdout = Journal(&journal, "out");
        let mut stderr = Journal(&journal, "err");
        let mut output = Output::new(&mut stdout, &mut stderr);
        output.line(Stream::Stdout, format_args!("a")).unwrap();
        output.line(Stream::Stdout, format_args!("b")).unwrap();
        output.line(Stream::Stderr, format_args!("c")).unwrap();
        output.line(Stream::Stderr, format_args!("d")).unwrap();
        crate::output::render::render(&mut output, status()).unwrap();
        let journal = journal.into_inner();
        let expected = [
            "out a",
            "out b",
            "out flush",
            "err c",
            "err flush",
            "err d",
            "err flush",
        ];
        assert_eq!(journal[..expected.len()], expected);
        let pass = &journal[expected.len()..];
        assert!(pass.len() > 1);
        assert!(pass.iter().all(|entry| entry.starts_with("out ")));
        assert_eq!(
            pass.iter().position(|entry| entry == "out flush"),
            Some(pass.len() - 1)
        );
    }

    #[test]
    fn a_block_of_stderr_lines_is_flushed_once_even_when_it_stops_early() {
        for stops_early in [false, true] {
            let journal = std::cell::RefCell::new(Vec::new());
            let mut stdout = Journal(&journal, "out");
            let mut stderr = Journal(&journal, "err");
            let mut output = Output::new(&mut stdout, &mut stderr);
            output.line(Stream::Stdout, format_args!("a")).unwrap();
            let result = output.lines(Stream::Stderr, |lines| {
                lines.line(format_args!("b"))?;
                lines.line(format_args!("c"))?;
                if stops_early {
                    return Err(WriteFailure {
                        stream: Stream::Stdout,
                        source: io::ErrorKind::Other.into(),
                    });
                }
                Ok(())
            });
            assert_eq!(result.is_err(), stops_early);
            assert_eq!(
                journal.into_inner(),
                ["out a", "out flush", "err b", "err c", "err flush"]
            );
        }
    }

    #[test]
    fn outcome_reports_immediate_partial_and_broken_pipe_writes() {
        let mut expected = Vec::new();
        crate::output::render::render(&mut Output::new(&mut expected, &mut Vec::new()), status())
            .unwrap();
        for kind in [io::ErrorKind::Other, io::ErrorKind::BrokenPipe] {
            for remaining in [0, 5] {
                let mut writer = FailingWriter {
                    bytes: Vec::new(),
                    remaining,
                    kind,
                    fail_flush: false,
                    failures: 0,
                };
                let mut stderr = Vec::new();
                let failure = crate::output::render::render(
                    &mut Output::new(&mut writer, &mut stderr),
                    status(),
                )
                .unwrap_err();
                assert_eq!(failure.stream, Stream::Stdout);
                assert_eq!(failure.source.kind(), kind);
                assert_eq!(writer.bytes, expected[..remaining]);
                assert_eq!(writer.failures, 1);
                assert!(stderr.is_empty());
                let mapped = crate::error::Failure::from(failure);
                assert_eq!(
                    mapped.diagnostic().summary(),
                    "Could not write command output to stdout"
                );
                assert!(!mapped.diagnostic().summary().contains("SECRET"));
            }
        }
    }

    #[test]
    fn records_use_their_own_stream_and_report_its_failures_as_stdout() {
        let mut stdout = Vec::new();
        let mut records = Vec::new();
        let mut unused = Vec::new();
        let mut output = Output::new(&mut stdout, &mut unused).with_record_stream(&mut records);
        output
            .stdout_records(|out| out.write_all(b"row\n"))
            .unwrap();
        assert_eq!(
            (stdout.as_slice(), records.as_slice()),
            (&b""[..], &b"row\n"[..])
        );

        // Without a dedicated stream, records share the stdout writer.
        let mut stdout = Vec::new();
        Output::new(&mut stdout, &mut unused)
            .stdout_records(|out| out.write_all(b"row\n"))
            .unwrap();
        assert_eq!(stdout, b"row\n");

        for fail_flush in [false, true] {
            let mut writer = FailingWriter {
                bytes: Vec::new(),
                remaining: if fail_flush { usize::MAX } else { 0 },
                kind: io::ErrorKind::BrokenPipe,
                fail_flush,
                failures: 0,
            };
            let failure = Output::new(&mut Vec::new(), &mut unused)
                .with_record_stream(&mut writer)
                .stdout_records(|out| out.write_all(b"row\n"))
                .unwrap_err();
            assert_eq!(failure.stream, Stream::Stdout);
            assert_eq!(failure.source.kind(), io::ErrorKind::BrokenPipe);
            assert_eq!(writer.failures, usize::from(!fail_flush));
        }
    }

    #[test]
    fn failed_error_rendering_stops_at_the_partial_prefix() {
        let diagnostic = Diagnostic::new_for_test("Safe summary").with_hint_for_test("Safe hint");
        let mut expected = Vec::new();
        crate::output::error::render(
            &mut Output::new(&mut Vec::new(), &mut expected),
            &diagnostic,
        )
        .unwrap();
        for remaining in [0, 7] {
            let mut writer = FailingWriter {
                bytes: Vec::new(),
                remaining,
                kind: io::ErrorKind::Other,
                fail_flush: false,
                failures: 0,
            };
            let mut stdout = Vec::new();
            let failure = crate::output::error::render(
                &mut Output::new(&mut stdout, &mut writer),
                &diagnostic,
            )
            .unwrap_err();
            assert_eq!(failure.stream, Stream::Stderr);
            assert_eq!(writer.bytes, expected[..remaining]);
            assert_eq!(writer.failures, 1);
            assert!(stdout.is_empty());
        }
    }

    #[test]
    fn notice_failure_stops_writing_and_drains_observations() {
        use crate::lifecycle::{Lifecycle, Surface};
        let notices = || {
            let lifecycle = Lifecycle::new();
            lifecycle.observe(Surface::Command("gc"));
            lifecycle
        };
        let expected = crate::output::rendered(Stream::Stderr, Default::default(), |output| {
            crate::output::notices::emit(output, &notices())
        });
        // The last byte is the blank line separating notices from the report.
        for remaining in [0, 7, expected.len() - 1] {
            let lifecycle = notices();
            let mut writer = FailingWriter {
                bytes: Vec::new(),
                remaining,
                kind: io::ErrorKind::Other,
                fail_flush: false,
                failures: 0,
            };
            let mut stdout = Vec::new();
            let failure = crate::output::notices::emit(
                &mut Output::new(&mut stdout, &mut writer),
                &lifecycle,
            )
            .unwrap_err();
            assert_eq!(failure.stream, Stream::Stderr);
            assert_eq!(writer.bytes, expected.as_bytes()[..remaining]);
            assert_eq!(writer.failures, 1);
            assert!(stdout.is_empty());
            assert!(lifecycle.take_notices().is_empty());
        }
    }

    #[test]
    fn a_closed_notice_pipe_is_not_retried_by_a_later_diagnostic() {
        use crate::lifecycle::{Lifecycle, Surface};
        let lifecycle = Lifecycle::new();
        lifecycle.observe(Surface::Command("gc"));
        let mut writer = io::BufWriter::new(FailingWriter {
            bytes: Vec::new(),
            remaining: 3,
            kind: io::ErrorKind::BrokenPipe,
            fail_flush: false,
            failures: 0,
        });
        let mut stdout = Vec::new();
        let mut output = Output::new(&mut stdout, &mut writer);
        let notice = crate::output::notices::emit(&mut output, &lifecycle).unwrap_err();
        assert_eq!(notice.source.kind(), io::ErrorKind::BrokenPipe);

        // The process treats a closed pipe as an early reader exit. The other
        // stream remains usable even when the command has its own diagnostic.
        crate::output::render::render(&mut output, status()).unwrap();
        let diagnostic = Diagnostic::new_for_test("Safe summary");
        let failure = crate::output::error::render(&mut output, &diagnostic).unwrap_err();
        assert!(!stdout.is_empty());
        assert_eq!(failure.stream, Stream::Stderr);
        assert_eq!(failure.source.kind(), io::ErrorKind::BrokenPipe);
        let (writer, _) = writer.into_parts();
        assert_eq!(writer.failures, 1);
    }

    #[test]
    fn flush_failure_is_reported_on_the_correct_stream() {
        for stream in [Stream::Stdout, Stream::Stderr] {
            let mut writer = FailingWriter {
                bytes: Vec::new(),
                remaining: usize::MAX,
                kind: io::ErrorKind::Other,
                fail_flush: true,
                failures: 0,
            };
            let mut unused = Vec::new();
            let mut output = match stream {
                Stream::Stdout => Output::new(&mut writer, &mut unused),
                Stream::Stderr => Output::new(&mut unused, &mut writer),
            };
            let failure = match stream {
                Stream::Stdout => {
                    output.line(stream, format_args!("safe")).unwrap();
                    output.flush_stdout().unwrap_err()
                }
                Stream::Stderr => output.line(stream, format_args!("safe")).unwrap_err(),
            };
            assert_eq!(failure.stream, stream);
            // A failed stdout is abandoned: stderr never retries its flush.
            if stream == Stream::Stdout {
                output.line(Stream::Stderr, format_args!("next")).unwrap();
            }
            assert_eq!(writer.bytes, b"safe\n");
        }
    }

    #[test]
    fn a_failed_stderr_row_is_not_followed_by_a_flush_or_another_row() {
        for (remaining, fail_flush, failures) in [(5, false, 1), (usize::MAX, true, 0)] {
            let mut writer = FailingWriter {
                bytes: Vec::new(),
                remaining,
                kind: io::ErrorKind::Other,
                fail_flush,
                failures: 0,
            };
            let mut unused = Vec::new();
            let mut output = Output::new(&mut unused, &mut writer);
            let failure = output
                .lines(Stream::Stderr, |lines| {
                    lines.line(format_args!("safe"))?;
                    lines.line(format_args!("next"))
                })
                .unwrap_err();
            assert_eq!(failure.stream, Stream::Stderr);
            assert!(output.stderr(format_args!("later")).is_err());
            assert_eq!(writer.bytes, b"safe\nnext\n"[..remaining.min(10)]);
            assert_eq!(writer.failures, failures);
        }
    }
}
