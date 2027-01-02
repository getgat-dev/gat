//! Canonical lock serialization without per-row formatting or allocation.

use super::{EntryRef, VERSION};
use std::convert::Infallible;
use std::io::{self, Write};

/// Write the canonical version line, including its LF terminator.
///
/// # Errors
/// Returns the destination's write error.
pub fn write_header(out: &mut impl Write) -> io::Result<()> {
    out.write_all(VERSION.as_bytes())?;
    out.write_all(b"\n")
}

/// Emit one row, `hex64<TAB>escaped-path<LF>`, as consecutive pieces of text.
/// Controls in the decoded path (including CR and LF) always use lowercase
/// `\xhh` escapes; ordinary spans are passed on borrowed.
fn emit_row<E>(entry: EntryRef<'_>, mut emit: impl FnMut(&str) -> Result<(), E>) -> Result<(), E> {
    emit(entry.oid.encode_hex(&mut [0; 64]))?;
    emit("\t")?;
    let path = entry.path.as_str();
    let mut start = 0;
    for (i, byte) in path.bytes().enumerate() {
        if byte < 32 {
            emit(&path[start..i])?;
            let [hi, lo] = crate::hex::encode_byte(byte);
            emit("\\x")?;
            emit(std::str::from_utf8(&[hi, lo]).expect("hex digits are ASCII"))?;
            start = i + 1;
        }
    }
    emit(&path[start..])?;
    emit("\n")
}

/// Write one canonical row, without allocating or retaining it.
///
/// The caller establishes ordering and whole-lock invariants. Ordinary spans
/// go directly to the destination, so a buffered sink can stream arbitrarily
/// long paths without materializing an encoded row.
///
/// # Errors
/// Returns the destination's write error. Partial output is possible; callers
/// publishing a file must discard their staging file on failure.
pub fn write_row(out: &mut impl Write, entry: EntryRef<'_>) -> io::Result<()> {
    emit_row(entry, |text| out.write_all(text.as_bytes()))
}

/// Append one canonical row to a resident text buffer. The caller establishes
/// ordering and whole-lock invariants.
pub fn append_row(out: &mut String, entry: EntryRef<'_>) {
    let Ok(()) = emit_row::<Infallible>(entry, |text| {
        out.push_str(text);
        Ok(())
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{lexical_path::GatPath, lock::Entry, oid::Oid};
    use std::fmt::Write as _;

    #[test]
    fn rows_spell_every_digest_byte_and_control_canonically() {
        let controls: String = (1..32).map(char::from).collect();
        let mut escaped = String::new();
        for byte in 1..32 {
            write!(escaped, "\\x{byte:02x}").unwrap();
        }
        for (path, spelling) in [
            ("data/é.bin".to_owned(), "data/é.bin".to_owned()),
            (
                format!("dir/é\" {controls}終\r\n"),
                format!("dir/é\" {escaped}終\\x0d\\x0a"),
            ),
        ] {
            let path = GatPath::parse_canonical(&path).unwrap();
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
                append_row(&mut resident, entry.as_borrowed());
                assert_eq!(resident.as_bytes(), bytes);
                assert_eq!(resident, format!("{VERSION}\n{}\t{spelling}\n", entry.oid));
            }
        }
    }
}
