//! The record format: versioned JSON lines, one [Record] per line, starting
//! with a [Header]. The types are independent of the engine's.
//!
//! # Versioning
//!
//! - Each format has its own module (`v1`, `v2`, …) and its own types. A
//!   later format reuses the earlier types that did not change, and defines
//!   anew the ones that did, and every type that contains one.
//! - A released format is frozen. Any change to what is written, additions
//!   included, is a new format. Its golden,
//!   `tests/fixtures/records/v<N>/golden.jsonl`, is never re-blessed.
//! - The writer writes only the [current] format.
//! - [read] parses a file with the types of the format its header names,
//!   never another's, and converts the result to the current format one
//!   format at a time. A converter is a `From` impl: it cannot fail, and gives
//!   every value of the older format a meaning in the newer one.
//! - A newer format than [FORMAT] is refused, not guessed at.
//!
//! Format 1 is amended in place until 3.0.0 and frozen from then.

pub mod v1;

/// The format this release writes.
pub use v1 as current;

pub use current::*;

/// The format version written, and the newest one read.
pub const FORMAT: u32 = 1;

/// A record's text as its lines, header first, in the current format.
///
/// A last line without its newline was cut off by a killed writer and is
/// dropped. Fails on a newer format, a line that does not parse as the
/// header's format, or a missing header, naming which.
pub fn read(text: &str) -> Result<Vec<Record>, String> {
    let mut lines: Vec<&str> = text.split_inclusive('\n').collect();
    if lines.last().is_some_and(|line| !line.ends_with('\n')) {
        lines.pop();
    }
    let first = lines.first().ok_or("no run header")?;
    let header: serde_json::Value = serde_json::from_str(first).map_err(|error| format!("line 1: {error}"))?;
    let format = header.get("format").and_then(serde_json::Value::as_u64).ok_or("no run header")?;
    let records = match format {
        1 => parse::<v1::Record>(&lines)?,
        newer if newer > u64::from(FORMAT) => {
            return Err(format!("written in format {newer}; this release reads up to format {FORMAT}"));
        }
        unknown => return Err(format!("format {unknown} is not a record format")),
    };
    match records.first() {
        Some(Record { line: Line::Run(_), .. }) => Ok(records),
        _ => Err("no run header".to_owned()),
    }
}

/// Each line parsed as `R`, the record type of the header's format, and
/// converted to the current format.
fn parse<R>(lines: &[&str]) -> Result<Vec<Record>, String>
where
    R: serde::de::DeserializeOwned + Into<Record>,
{
    lines
        .iter()
        .enumerate()
        .map(|(index, line)| {
            serde_json::from_str::<R>(line)
                .map(Into::into)
                .map_err(|error| format!("line {}: {error}", index + 1))
        })
        .collect()
}
