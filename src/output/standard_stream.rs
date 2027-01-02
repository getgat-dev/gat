//! Standard output and error as presentation destinations: one owner for how
//! they are buffered and when their styling is stripped.

use super::writer::BUFFER_CAPACITY;
use anstream::adapter::StripBytes;
use anstream::stream::{AsLockedWrite, RawStream};
use anstream::{AutoStream, ColorChoice};
use std::io::{self, BufWriter, Write};

/// A process stream that receives styled lines, buffered until a flush.
///
/// A stream without color is stripped above the buffer. Stripping yields a
/// fragment per escape sequence, and std's line-buffered stdout would write
/// each of them separately. Styled bytes keep `AutoStream` below the buffer,
/// because it needs the real handle to drive a Windows console.
pub struct StandardStream<S: RawStream + AsLockedWrite> {
    buffer: BufWriter<AutoStream<S>>,
    strip: Option<StripBytes>,
}

impl<S: RawStream + AsLockedWrite> StandardStream<S> {
    /// Detect the color policy of `raw` from its terminal and the environment.
    #[must_use]
    pub fn new(raw: S) -> Self {
        let choice = AutoStream::choice(&raw);
        Self::with_choice(raw, choice)
    }

    fn with_choice(raw: S, choice: ColorChoice) -> Self {
        let (choice, strip) = match choice {
            ColorChoice::Never => (ColorChoice::AlwaysAnsi, Some(StripBytes::new())),
            styled => (styled, None),
        };
        Self {
            buffer: BufWriter::with_capacity(BUFFER_CAPACITY, AutoStream::new(raw, choice)),
            strip,
        }
    }

    /// Discard unflushed bytes. `Output` flushes every completed rendering
    /// pass, so they belong to a failed write that a plain drop would retry.
    pub fn abandon(self) {
        drop(self.buffer.into_parts());
    }
}

impl<S: RawStream + AsLockedWrite> Write for StandardStream<S> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let Some(strip) = &mut self.strip else {
            return self.buffer.write(bytes);
        };
        for printable in strip.strip_next(bytes) {
            self.buffer.write_all(printable)?;
        }
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.buffer.flush()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::output::{Output, Stream};
    use std::cell::RefCell;
    use std::rc::Rc;

    #[derive(Clone, Default)]
    struct Writes(Rc<RefCell<Vec<String>>>);

    impl Write for Writes {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            let text = String::from_utf8(bytes.to_vec()).unwrap();
            self.0.borrow_mut().push(text);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    fn stream(writes: &Writes, choice: ColorChoice) -> StandardStream<Box<dyn Write>> {
        StandardStream::with_choice(Box::new(writes.clone()), choice)
    }

    #[test]
    fn escapes_never_split_a_buffered_write() {
        let style = anstyle::Style::new().bold();
        let styled = format!("{style}row{style:#} detail\n");
        for (choice, line) in [
            (ColorChoice::Never, "row detail\n"),
            (ColorChoice::AlwaysAnsi, styled.as_str()),
        ] {
            let (out, err) = (Writes::default(), Writes::default());
            let mut stdout = stream(&out, choice);
            let mut stderr = stream(&err, choice);
            let mut output = Output::new(&mut stdout, &mut stderr);
            for stream in [Stream::Stdout, Stream::Stderr] {
                for _ in 0..3 {
                    output
                        .line(stream, format_args!("{style}row{style:#} detail"))
                        .unwrap();
                }
            }
            assert_eq!(*out.0.borrow(), [line.repeat(3)]);
            assert_eq!(*err.0.borrow(), [line; 3]);
        }
    }

    #[test]
    fn abandoned_bytes_are_never_written() {
        let writes = Writes::default();
        let mut stdout = stream(&writes, ColorChoice::Never);
        stdout.write_all(b"unflushed").unwrap();
        stdout.abandon();
        assert!(writes.0.borrow().is_empty());
    }
}
