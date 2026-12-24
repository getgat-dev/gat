//! Machine-readable record output: complete, unstyled rows encoded from
//! validated domain values, never from presentation text.

use super::{Output, ReportPaths, WriteFailure};
use gat_core::lock::{EntryBuffer, EntryRef, LockEntry};
use std::io::{self, Write};

/// A record encoding for tracked files.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RecordFormat {
    /// Canonical `gat.lock` rows: `hex64<TAB>escaped-path<LF>`.
    Raw,
    /// JSON Lines: one `{"path":…,"oid":…}` object per LF-terminated line,
    /// with terminal-altering characters `\u`-escaped.
    Jsonl,
}

/// The tracked files selected by `gat ls-files`, shaped for their destination:
/// a bounded human report or complete machine-readable records.
#[derive(Debug)]
pub enum FileListing {
    Report(ReportPaths),
    Records(FileRecords),
}

/// A late read error must never expose a partial listing. Keep compact
/// rows until the command succeeds, then encode directly into the output buffer.
#[derive(Debug)]
pub struct FileRecords {
    format: RecordFormat,
    batches: Vec<EntryBuffer>,
}

impl FileListing {
    /// An empty human report, bounded unless `full_output`.
    #[must_use]
    pub const fn report(full_output: bool) -> Self {
        Self::Report(ReportPaths::new(full_output))
    }

    /// An empty, unbounded record listing.
    #[must_use]
    pub const fn records(format: RecordFormat) -> Self {
        Self::Records(FileRecords {
            format,
            batches: Vec::new(),
        })
    }

    /// Record the next entry in repository order.
    pub fn push(&mut self, entry: LockEntry<'_>) {
        match self {
            Self::Report(paths) => paths.push(|| entry.into_owned().path),
            Self::Records(records) => records.push(entry.as_borrowed()),
        }
    }
}

impl FileRecords {
    // Limit how much buffered data must move as a listing grows.
    const BATCH_SIZE: usize = 1024;

    fn push(&mut self, entry: EntryRef<'_>) {
        let batch = match self.batches.last_mut() {
            Some(batch) if batch.entries().len() < Self::BATCH_SIZE => batch,
            _ => self.batches.push_mut(EntryBuffer::new()),
        };
        batch.push(entry);
    }

    pub(super) fn render(&self, output: &mut Output<'_>) -> Result<(), WriteFailure> {
        output.stdout_records(|out| {
            self.batches
                .iter()
                .flat_map(EntryBuffer::entries)
                .try_for_each(|entry| write_record(out, self.format, entry))
        })
    }
}

fn write_record(out: &mut impl Write, format: RecordFormat, entry: EntryRef<'_>) -> io::Result<()> {
    match format {
        RecordFormat::Raw => gat_core::lock::encoding::write_row(out, entry),
        RecordFormat::Jsonl => {
            out.write_all(br#"{"path":""#)?;
            write_json_string_body(out, entry.path.as_str())?;
            writeln!(out, r#"","oid":"{}"}}"#, entry.oid)
        }
    }
}

/// Write `text` as the contents of a JSON string. Beyond the escapes JSON
/// requires, every character that could alter a terminal's layout is written
/// as `\uXXXX` escapes (UTF-16 units, as JSON specifies), so a record printed
/// to a terminal is as inert as a report row.
fn write_json_string_body(out: &mut impl Write, text: &str) -> io::Result<()> {
    // Most paths are printable ASCII and need no escaping.
    if text
        .bytes()
        .all(|byte| matches!(byte, b' '..=b'~') && byte != b'"' && byte != b'\\')
    {
        return out.write_all(text.as_bytes());
    }
    let mut start = 0;
    for (index, c) in text.char_indices() {
        let layout = crate::presentation::alters_terminal_layout(c);
        if layout || matches!(c, '"' | '\\') {
            out.write_all(&text.as_bytes()[start..index])?;
            if layout {
                for unit in c.encode_utf16(&mut [0; 2]) {
                    write!(out, "\\u{unit:04x}")?;
                }
            } else {
                write!(out, "\\{c}")?;
            }
            start = index + c.len_utf8();
        }
    }
    out.write_all(&text.as_bytes()[start..])
}

#[cfg(test)]
mod tests {
    use super::*;
    use gat_core::lexical_path::GatPath;
    use gat_core::lock::{Entry, test_probes};
    use gat_core::oid::Oid;

    fn entry(path: &str, byte: u8) -> Entry {
        Entry {
            path: GatPath::parse_canonical(path).unwrap(),
            oid: Oid::from_bytes([byte; 32]),
        }
    }

    fn rendered(format: RecordFormat, entries: &[Entry]) -> String {
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let before = test_probes::owned_entries();
        let mut listing = FileListing::records(format);
        for entry in entries {
            listing.push(entry.as_borrowed().into());
        }
        let FileListing::Records(records) = listing else {
            unreachable!()
        };
        records
            .render(&mut Output::new(&mut stdout, &mut stderr))
            .unwrap();
        assert_eq!(test_probes::owned_entries(), before);
        assert!(stderr.is_empty());
        String::from_utf8(stdout).unwrap()
    }

    /// Paths that stress both encodings: every C0 control, a JSON quote,
    /// non-ASCII text, and a terminal escape sequence.
    fn hostile_entries() -> Vec<Entry> {
        let controls: String = (1..32).map(char::from).collect();
        vec![
            entry("data/plain.bin", 0x00),
            entry(&format!("dir/é\" {controls}終"), 0xab),
            entry("unsafe\x1b[31m\u{202e}\u{7f}\u{9b}.bin", 0xff),
        ]
    }

    #[test]
    fn raw_records_are_the_rows_of_a_canonical_lock() {
        let mut lock = gat_core::lock::Lock::default();
        lock.upsert_many(hostile_entries());
        let mut header = Vec::new();
        gat_core::lock::encoding::write_header(&mut header).unwrap();
        let rows = rendered(RecordFormat::Raw, &lock.entries);
        assert_eq!(String::from_utf8(header).unwrap() + &rows, lock.to_string());
    }

    #[test]
    fn jsonl_records_are_one_standard_json_object_per_line() {
        let entries = hostile_entries();
        let text = rendered(RecordFormat::Jsonl, &entries);
        assert!(text.ends_with('\n'));
        let lines: Vec<_> = text.lines().collect();
        assert_eq!(text.matches('\n').count(), entries.len());
        for (line, entry) in lines.iter().zip(&entries) {
            let value: serde_json::Value = serde_json::from_str(line).unwrap();
            assert_eq!(
                value,
                serde_json::json!({
                    "path": entry.path.as_str(),
                    "oid": entry.oid.to_string(),
                })
            );
            assert!(!line.contains(crate::presentation::alters_terminal_layout));
        }
        assert_eq!(
            lines[0],
            format!(r#"{{"path":"data/plain.bin","oid":"{}"}}"#, "0".repeat(64))
        );
    }

    #[test]
    fn record_batches_preserve_order_in_both_formats() {
        let entries: Vec<_> = (0..=FileRecords::BATCH_SIZE)
            .map(|index| entry(&format!("dir/{index:05}"), 0xab))
            .collect();
        for format in [RecordFormat::Raw, RecordFormat::Jsonl] {
            let mut expected = Vec::new();
            for entry in &entries {
                write_record(&mut expected, format, entry.as_borrowed()).unwrap();
            }
            assert_eq!(rendered(format, &entries).as_bytes(), expected);
        }
    }

    #[test]
    fn no_entries_produce_no_output() {
        for format in [RecordFormat::Raw, RecordFormat::Jsonl] {
            assert_eq!(rendered(format, &[]), "");
        }
    }
}
