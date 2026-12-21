//! Canonical lock serialization without per-row formatting or allocation.

use super::{Entry, EntryRef, VERSION};
use std::io::{self, Write};

/// Write the canonical version line, including its LF terminator.
///
/// # Errors
/// Returns the destination's write error.
pub fn write_header(out: &mut impl Write) -> io::Result<()> {
    out.write_all(VERSION.as_bytes())?;
    out.write_all(b"\n")
}

/// Write `hex64<TAB>escaped-path<LF>`, without allocating or retaining the row.
///
/// The caller establishes ordering and whole-lock invariants. Controls in the
/// decoded path (including CR and LF) always use lowercase `\xhh` escapes.
/// Ordinary spans are passed directly to the destination, so a buffered sink
/// can stream arbitrarily long paths without materializing an encoded row.
///
/// # Errors
/// Returns the destination's write error. Partial output is possible; callers
/// publishing a file must discard their staging file on failure.
pub fn write_row(out: &mut impl Write, entry: EntryRef<'_>) -> io::Result<()> {
    out.write_all(entry.oid.encode_hex(&mut [0; 64]).as_bytes())?;
    out.write_all(b"\t")?;
    let path = entry.path.as_str().as_bytes();
    let mut start = 0;
    for (i, &byte) in path.iter().enumerate() {
        if byte < 32 {
            out.write_all(&path[start..i])?;
            let [hi, lo] = crate::hex::encode_byte(byte);
            out.write_all(&[b'\\', b'x', hi, lo])?;
            start = i + 1;
        }
    }
    out.write_all(&path[start..])?;
    out.write_all(b"\n")
}

/// Append one canonical row to a resident text buffer without formatting
/// ordinary paths. The caller establishes ordering and whole-lock invariants.
pub fn append_row(out: &mut String, entry: &Entry) {
    use std::fmt::Write;
    out.push_str(entry.oid.encode_hex(&mut [0; 64]));
    out.push('\t');
    let path = entry.path.as_str();
    if path.bytes().any(|byte| byte < 32) {
        let _ = write!(out, "{}", super::EscapedPath(&entry.path));
    } else {
        out.push_str(path);
    }
    out.push('\n');
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{lexical_path::GatPath, oid::Oid};

    #[test]
    fn canonical_bytes_match_display_for_all_digest_bytes_and_controls() {
        let controls: String = (0..32).map(char::from).collect();
        let path = GatPath::parse_canonical(&format!("dir/é\" {controls}終\r\n")).unwrap();
        for offset in 0..=255u8 {
            let entry = Entry {
                path: path.clone(),
                oid: Oid::from_bytes(std::array::from_fn(|i| {
                    offset.wrapping_add(u8::try_from(i).unwrap())
                })),
            };
            let mut bytes = Vec::new();
            write_header(&mut bytes).unwrap();
            write_row(&mut bytes, entry.as_borrowed()).unwrap();
            let mut resident = format!("{VERSION}\n");
            append_row(&mut resident, &entry);
            assert_eq!(resident.as_bytes(), bytes);
            let plain = Entry {
                path: GatPath::parse_canonical("data/é.bin").unwrap(),
                oid: entry.oid,
            };
            let mut plain_bytes = Vec::new();
            write_row(&mut plain_bytes, plain.as_borrowed()).unwrap();
            let mut plain_text = String::new();
            append_row(&mut plain_text, &plain);
            assert_eq!(plain_text.as_bytes(), plain_bytes);
            assert_eq!(
                bytes,
                format!(
                    "{VERSION}\n{}\t{}\n",
                    entry.oid,
                    super::super::EscapedPath(&entry.path)
                )
                .as_bytes()
            );
        }
    }
}
