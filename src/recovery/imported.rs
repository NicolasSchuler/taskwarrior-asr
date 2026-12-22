//! `imported.json`: the files `taskvoice import` already took, so each is imported once.
//!
//! A file is known by its length and a 64-bit FNV-1a digest of its contents, not by its name or
//! time, so a synced copy that arrives again under another name or with a new modification
//! time is not imported twice, and a new recording that reuses an old name is. The record also
//! names the inbox entry it became, which lets an import that stopped between writing the entry
//! and publishing it finish the job (see [`crate::recovery::inbox`]). Versioned like every
//! durable format ([`LEDGER_FORMAT`]); a damaged ledger is never overwritten.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::state::format::{NewerFormat, ReadError, from_json, to_json_pretty};
use crate::state::write_private_file_atomic;

/// Format version of `imported.json` this build writes and reads.
pub(crate) const LEDGER_FORMAT: u32 = 1;

/// One file an import took.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportedFile {
    /// Its name in the folder then (shown, never used to match).
    pub name: String,
    pub len: u64,
    /// FNV-1a 64 of its contents, as 16 hex digits.
    pub fnv1a64: String,
    pub imported_at: DateTime<Utc>,
    /// The inbox entry it became; `None` when nothing was heard in it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub entry: Option<String>,
}

/// The contents of `imported.json`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportLedger {
    #[serde(default)]
    pub files: Vec<ImportedFile>,
}

/// Why the ledger could not be read. Importing stops: without it every file would be imported
/// again.
#[derive(Debug, thiserror::Error)]
pub enum LedgerError {
    #[error(transparent)]
    Newer(#[from] NewerFormat),
    #[error("could not read {} ({source})", path.display())]
    Io { path: PathBuf, source: io::Error },
    #[error(
        "{} is damaged, so taskvoice cannot tell which files it already imported. Move it away to import again (files may then be imported a second time)",
        path.display()
    )]
    Invalid { path: PathBuf },
}

pub fn ledger_path(state_dir: &Path) -> PathBuf {
    state_dir.join("imported.json")
}

impl ImportLedger {
    /// The ledger in `state_dir`; empty before the first import.
    pub fn load(state_dir: &Path) -> Result<Self, LedgerError> {
        let path = ledger_path(state_dir);
        let raw = match fs::read(&path) {
            Ok(raw) => raw,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(source) => return Err(LedgerError::Io { path, source }),
        };
        from_json(&raw, LEDGER_FORMAT).map_err(|err| match err {
            ReadError::Newer(found) => LedgerError::Newer(NewerFormat::version(
                &path,
                "the list of imported files",
                found,
                LEDGER_FORMAT,
            )),
            ReadError::Invalid => LedgerError::Invalid { path },
        })
    }

    /// Write the ledger (pretty JSON, `"v"` first, readable only by the user).
    pub fn save(&self, state_dir: &Path) -> io::Result<()> {
        let body = to_json_pretty(self, LEDGER_FORMAT)?;
        write_private_file_atomic(&ledger_path(state_dir), &body, true)
    }

    /// Whether a file with these contents was imported before.
    pub fn contains(&self, len: u64, digest: &str) -> bool {
        self.files
            .iter()
            .any(|file| file.len == len && file.fnv1a64 == digest)
    }

    /// Whether a file became the inbox entry named `entry`.
    pub fn records_entry(&self, entry: &str) -> bool {
        self.files
            .iter()
            .any(|file| file.entry.as_deref() == Some(entry))
    }
}

/// The 64-bit FNV-1a digest of `bytes` as 16 hex digits: stable across Rust versions and
/// platforms, unlike `std`'s hasher.
pub fn fnv1a64(bytes: &[u8]) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    format!("{hash:016x}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_digest_is_fnv1a_64() {
        assert_eq!(fnv1a64(b""), "cbf29ce484222325");
        assert_eq!(fnv1a64(b"a"), "af63dc4c8601ec8c");
        assert_eq!(fnv1a64(b"foobar"), "85944171f73967e8");
    }

    #[test]
    fn the_ledger_round_trips_and_refuses_newer_or_damaged_files() {
        let tmp = tempfile::TempDir::new().unwrap();
        assert_eq!(
            ImportLedger::load(tmp.path()).unwrap(),
            ImportLedger::default()
        );
        let ledger = ImportLedger {
            files: vec![ImportedFile {
                name: "memo.m4a".into(),
                len: 3,
                fnv1a64: fnv1a64(b"abc"),
                imported_at: Utc::now(),
                entry: Some("x.inbox.json".into()),
            }],
        };
        ledger.save(tmp.path()).unwrap();
        let read = ImportLedger::load(tmp.path()).unwrap();
        assert_eq!(read, ledger);
        assert!(read.contains(3, &fnv1a64(b"abc")));
        assert!(!read.contains(3, &fnv1a64(b"abd")));
        assert!(read.records_entry("x.inbox.json"));
        let raw = fs::read_to_string(ledger_path(tmp.path())).unwrap();
        assert!(raw.trim_start().starts_with("{\n  \"v\": 1"), "{raw}");

        fs::write(ledger_path(tmp.path()), r#"{"v": 2, "files": []}"#).unwrap();
        assert!(matches!(
            ImportLedger::load(tmp.path()),
            Err(LedgerError::Newer(_))
        ));
        fs::write(ledger_path(tmp.path()), "{damaged").unwrap();
        assert!(matches!(
            ImportLedger::load(tmp.path()),
            Err(LedgerError::Invalid { .. })
        ));
    }
}
