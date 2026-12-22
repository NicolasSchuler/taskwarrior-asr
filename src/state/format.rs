//! Version markers of the durable formats (ARCH-13).
//!
//! Every record taskvoice writes to `history.jsonl`, `perf.jsonl`, a saved capture's
//! `.meta.json` and a meeting's `session.json` and `meta.json` starts with `"v": N`, the version
//! of its format, which the owning module defines. Records without it were written by taskvoice
//! 0.1.1 or earlier and read as version 0; older versions ignore the marker.
//!
//! A format's version goes up when an older taskvoice could misread a record: a new enum
//! variant inside it, a field whose loss on rewrite matters, a changed meaning. Fields older
//! versions may skip (`#[serde(default)]`) keep the version. A record of a higher version than
//! this build reads is refused with [`NewerFormat`], never skipped, so an older taskvoice does
//! not act on the wrong record instead (undo an older batch, say).

use std::path::PathBuf;

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

/// A durable record written by a newer taskvoice than this one, which this one leaves alone.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error(
    "{what} in {} was written by a newer taskvoice ({detail}), so this version leaves it untouched",
    file.display()
)]
pub struct NewerFormat {
    /// The file holding the record.
    pub file: PathBuf,
    /// What the record is, e.g. `the newest batch` or `the saved capture`.
    pub what: String,
    /// How it is newer, e.g. `format 2; this version reads up to format 1`.
    pub detail: String,
}

impl NewerFormat {
    /// A record whose format version `found` is above `supported`.
    pub(crate) fn version(
        file: impl Into<PathBuf>,
        what: impl Into<String>,
        found: u32,
        supported: u32,
    ) -> Self {
        Self {
            file: file.into(),
            what: what.into(),
            detail: format!("format {found}; this version reads up to format {supported}"),
        }
    }
}

#[derive(Serialize)]
struct Versioned<'a, T> {
    v: u32,
    #[serde(flatten)]
    record: &'a T,
}

#[derive(Deserialize)]
struct Probe {
    #[serde(default)]
    v: u32,
}

/// `record` as one line of JSON with `"v": version` first.
pub(crate) fn to_json_line<T: Serialize>(record: &T, version: u32) -> serde_json::Result<String> {
    serde_json::to_string(&Versioned { v: version, record })
}

/// `record` as compact JSON with `"v": version` first.
pub(crate) fn to_json_vec<T: Serialize>(record: &T, version: u32) -> serde_json::Result<Vec<u8>> {
    serde_json::to_vec(&Versioned { v: version, record })
}

/// `record` as pretty JSON with `"v": version` first.
pub(crate) fn to_json_pretty<T: Serialize>(
    record: &T,
    version: u32,
) -> serde_json::Result<Vec<u8>> {
    serde_json::to_vec_pretty(&Versioned { v: version, record })
}

/// Why a versioned record could not be read.
#[derive(Debug)]
pub(crate) enum ReadError {
    /// A newer taskvoice wrote it in this format version.
    Newer(u32),
    /// It is not a record of this type (damaged, or not JSON).
    Invalid,
}

/// The format version of a JSON record: its `"v"`, or 0 when it has none. `None` when the text
/// is not a JSON object.
pub(crate) fn version_of(json: &[u8]) -> Option<u32> {
    serde_json::from_slice::<Probe>(json)
        .ok()
        .map(|probe| probe.v)
}

/// Read a record written in a format version up to `supported`.
pub(crate) fn from_json<T: DeserializeOwned>(json: &[u8], supported: u32) -> Result<T, ReadError> {
    match version_of(json) {
        Some(found) if found > supported => Err(ReadError::Newer(found)),
        _ => serde_json::from_slice(json).map_err(|_| ReadError::Invalid),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug, PartialEq, Serialize, Deserialize)]
    struct Record {
        name: String,
        #[serde(default)]
        count: u32,
    }

    #[test]
    fn records_carry_their_version_and_newer_ones_are_refused() {
        let record = Record {
            name: "a".into(),
            count: 2,
        };
        let line = to_json_line(&record, 1).unwrap();
        assert_eq!(line, r#"{"v":1,"name":"a","count":2}"#);
        assert_eq!(from_json::<Record>(line.as_bytes(), 1).unwrap(), record);
        // A record from before versioning reads as version 0.
        let old = br#"{"name":"a"}"#;
        assert_eq!(version_of(old), Some(0));
        assert_eq!(from_json::<Record>(old, 1).unwrap().count, 0);
        // Newer: refused even when it would parse, and when it would not.
        assert!(matches!(
            from_json::<Record>(br#"{"v":2,"name":"a"}"#, 1),
            Err(ReadError::Newer(2))
        ));
        assert!(matches!(
            from_json::<Record>(br#"{"v":2,"renamed":true}"#, 1),
            Err(ReadError::Newer(2))
        ));
        assert!(matches!(
            from_json::<Record>(b"{not json", 1),
            Err(ReadError::Invalid)
        ));
        let pretty = String::from_utf8(to_json_pretty(&record, 1).unwrap()).unwrap();
        assert!(pretty.starts_with("{\n  \"v\": 1,\n"), "{pretty}");
    }
}
