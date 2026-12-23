//! `taskvoice import DIR`: take new recordings from a folder (a phone's synced folder, say) into
//! the inbox as captures waiting for Review.
//!
//! Each new audio file is transcribed and queued with its words; nothing reaches Taskwarrior and
//! the language model sees the words only when the capture is opened. The folder is only read:
//! no file is moved, renamed or changed. A file is imported once, known by its contents
//! ([`crate::recovery::imported`]); one that may still be syncing (a temporary or hidden name,
//! empty, or changed in the last [`SETTLE_TIME`]) waits for the next import, as does one the
//! speech-to-text server could not transcribe. Symbolic links and pipes are not followed, and
//! files above [`MAX_IMPORT_BYTES`] are left alone. Each file is read through one handle that is
//! checked again before and after the read (see [`read_recording`]), so a file that changed
//! since the scan is caught.

use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use chrono::{DateTime, Local, Utc};
use serde_json::json;

use super::inbox::{QueueRequest, stage};
use super::{CaptureOutput, CaptureRequest, capture_origin};
use crate::asr::AsrClient;
use crate::audio::prepare_for_speech;
use crate::cli::ImportArgs;
use crate::context::resolve_context_using;
use crate::notify::{Event, EventKind, emit_event};
use crate::providers::Providers;
use crate::recovery::imported::{ImportLedger, ImportedFile, fnv1a64};
use crate::recovery::inbox::{
    InboxSource, discard_staged, entry_name, publish_staged, staged_entries,
};
use crate::shutdown::{stopped_by_signal_error, termination_requested};
use crate::state::{
    Links, RegularFileError, open_regular, read_to_limit, try_acquire_exclusive_lock,
};
use crate::ui::views::RenderEnv;
use crate::ui::{count_noun, sanitize_display_text, style};

/// A file changed more recently than this may still be syncing.
pub(crate) const SETTLE_TIME: Duration = Duration::from_secs(15);

/// Larger files are not imported: speech servers commonly refuse uploads above 25 MB, and the
/// file is read into memory whole.
pub(crate) const MAX_IMPORT_BYTES: u64 = 25 * 1024 * 1024;

/// File extensions taken as recordings (compared without case).
const AUDIO_EXTENSIONS: &[&str] = &[
    "wav", "m4a", "mp3", "mp4", "aac", "flac", "ogg", "oga", "opus", "webm", "caf", "amr", "3gp",
    "aif", "aiff",
];

/// Name endings sync tools give a file while it is still arriving.
const SYNCING_SUFFIXES: &[&str] = &[
    ".part",
    ".partial",
    ".crdownload",
    ".download",
    ".tmp",
    ".icloud",
    ".sync",
    ".syncthing",
];

/// Why a recording in the folder was not imported this time.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Skipped {
    /// A temporary or hidden name, empty, or changed while it was read: the next import takes it.
    StillSyncing,
    /// Changed within [`SETTLE_TIME`], so more of it may be on its way.
    JustChanged,
    /// A symbolic link, which import never follows.
    SymbolicLink,
    /// A pipe, socket or device with a recording's name.
    NotARegularFile,
    /// Above [`MAX_IMPORT_BYTES`].
    TooLarge(u64),
    /// A WAV that would not be converted for speech-to-text (see
    /// [`crate::audio::prepare_for_speech`]); the reason says why.
    Unconvertible(String),
}

impl Skipped {
    fn reason(&self) -> String {
        match self {
            Self::StillSyncing => {
                "may still be syncing; the next import takes it once it is complete".into()
            }
            Self::JustChanged => format!(
                "changed less than {} seconds ago, so it may still be syncing; the next import takes it",
                SETTLE_TIME.as_secs()
            ),
            Self::SymbolicLink => "a symbolic link, which import does not follow".into(),
            Self::NotARegularFile => "not a regular file (a pipe, socket or device)".into(),
            Self::Unconvertible(reason) => reason.clone(),
            Self::TooLarge(len) => format!(
                "{} MiB, larger than the {} MiB import takes; transcribe it with `taskvoice meeting --file`, which sends a WAV file in pieces",
                len.div_ceil(1024 * 1024),
                MAX_IMPORT_BYTES / (1024 * 1024)
            ),
        }
    }
}

/// What one import did, for the summary.
#[derive(Default)]
struct Report {
    imported: Vec<(String, String)>,
    silent: Vec<String>,
    skipped: Vec<(String, Skipped)>,
    failed: Vec<(String, String)>,
    already: usize,
}

/// `taskvoice import DIR`.
pub(crate) async fn run_import_flow(
    request: CaptureRequest<'_>,
    output: CaptureOutput,
    args: &ImportArgs,
) -> anyhow::Result<()> {
    let CaptureRequest {
        cfg,
        state_dir,
        cwd,
        explicit_project,
        no_project,
        ..
    } = request;
    let Some(_lock) = try_acquire_exclusive_lock(&state_dir.join("import.lock"))? else {
        anyhow::bail!("another `taskvoice import` is running; try again once it has finished");
    };
    let mut ledger = ImportLedger::load(state_dir)?;
    finish_interrupted_imports(state_dir, &ledger)?;

    let dir = if args.dir.is_absolute() {
        args.dir.clone()
    } else {
        cwd.join(&args.dir)
    };
    let mut report = Report::default();
    let candidates = scan_folder(&dir, SystemTime::now(), &mut report)?;
    // A phone recording was not made in the folder this runs in: its capture gets `-p`'s
    // project or none, and the vocabulary of the config and remembered spellings, never a
    // repository's. It "comes from" the imported folder, which opening it resolves again.
    let explicit_project = explicit_project.filter(|_| !no_project);
    let ctx = resolve_context_using(
        |_| None,
        cfg,
        &dir,
        state_dir,
        explicit_project,
        false,
        false,
    );
    let providers = if candidates.is_empty() {
        None
    } else {
        Some(Providers::new(cfg)?)
    };
    let total = candidates.len();
    for (index, path) in candidates.into_iter().enumerate() {
        let Some(providers) = providers.as_ref() else {
            break;
        };
        if termination_requested() {
            print_report(&report, &dir, output)?;
            return Err(stopped_by_signal_error());
        }
        let name = file_label(&path);
        if output.ui.is_tty {
            eprintln!(
                "{}",
                style::muted(
                    output.ui.color,
                    &format!(
                        "  Transcribing {} ({} of {total})…",
                        sanitize_display_text(&name),
                        index + 1
                    )
                )
            );
        }
        let heard = match import_file(&path, &ledger, &providers.asr, &ctx.vocabulary).await {
            FileOutcome::Known => {
                report.already += 1;
                continue;
            }
            FileOutcome::Skipped(why) => {
                report.skipped.push((name, why));
                continue;
            }
            FileOutcome::Failed(why) => {
                report.failed.push((name, why));
                continue;
            }
            FileOutcome::Stopped => {
                print_report(&report, &dir, output)?;
                return Err(stopped_by_signal_error());
            }
            FileOutcome::Heard(heard) => heard,
        };
        let mut record = ImportedFile {
            name: name.clone(),
            len: heard.len,
            fnv1a64: heard.digest,
            imported_at: Utc::now(),
            entry: None,
        };
        let Some(transcript) = heard.transcript else {
            ledger.files.push(record);
            ledger.save(state_dir)?;
            report.silent.push(name);
            continue;
        };
        let origin = capture_origin(
            &ctx,
            &dir,
            None,
            DateTime::<Local>::from(heard.modified).fixed_offset(),
        );
        let staged = stage(QueueRequest {
            state_dir,
            origin: &origin,
            source: InboxSource::Import,
            transcript: &transcript,
            items: None,
            left_out: Vec::new(),
            open_tasks: &[],
            source_file: Some(name.clone()),
        })?;
        let entry = published_name(&staged);
        record.entry = Some(entry.clone());
        ledger.files.push(record);
        if let Err(err) = ledger.save(state_dir) {
            let _ = discard_staged(&staged);
            return Err(err.into());
        }
        publish_staged(&staged)?;
        report.imported.push((name, entry));
    }
    if !report.imported.is_empty() {
        let event = Event::new(EventKind::Queued, "import", ctx.project.as_deref())
            .with_count(report.imported.len());
        emit_event(&cfg.behavior.on_event, &event);
    }
    print_report(&report, &dir, output)?;
    if report.failed.is_empty() {
        Ok(())
    } else {
        Err(ImportIncomplete(report.failed.len()).into())
    }
}

/// Some recordings could not be read or transcribed; they wait for the next import.
#[derive(Debug, thiserror::Error)]
#[error("{} could not be imported; the next import tries again", count_noun(*.0, "recording", "recordings"))]
pub struct ImportIncomplete(usize);

/// Publish entries whose file the ledger records and remove the others: what an import that
/// stopped between staging an entry and publishing it left behind.
fn finish_interrupted_imports(state_dir: &Path, ledger: &ImportLedger) -> io::Result<()> {
    for staged in staged_entries(state_dir) {
        if ledger.records_entry(&published_name(&staged)) {
            publish_staged(&staged)?;
        } else {
            discard_staged(&staged)?;
        }
    }
    Ok(())
}

/// The entry name a staged path gets once published.
fn published_name(staged: &Path) -> String {
    let name = entry_name(staged);
    name.strip_suffix(".importing")
        .map_or_else(|| name.clone(), ToString::to_string)
}

fn file_label(path: &Path) -> String {
    path.file_name().map_or_else(
        || path.display().to_string(),
        |n| n.to_string_lossy().into_owned(),
    )
}

/// The recordings in `dir` to look at, by name; files that wait or are refused go to `report`.
/// Anything that is not a recording is passed over without a word.
fn scan_folder(dir: &Path, now: SystemTime, report: &mut Report) -> anyhow::Result<Vec<PathBuf>> {
    let entries = fs::read_dir(dir)
        .map_err(|err| anyhow::anyhow!("could not read the folder {} ({err})", dir.display()))?;
    let mut names: Vec<(String, PathBuf)> = entries
        .filter_map(Result::ok)
        .map(|e| (e.file_name().to_string_lossy().into_owned(), e.path()))
        .collect();
    names.sort();
    let mut candidates = Vec::new();
    for (name, path) in names {
        let Some(audio) = audio_name(&name) else {
            continue;
        };
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            report.skipped.push((name, Skipped::SymbolicLink));
            continue;
        }
        if meta.is_dir() {
            continue;
        }
        if !meta.is_file() {
            report.skipped.push((name, Skipped::NotARegularFile));
            continue;
        }
        if audio == AudioName::Syncing || meta.len() == 0 {
            report.skipped.push((name, Skipped::StillSyncing));
            continue;
        }
        if recently_changed(&meta, now) {
            report.skipped.push((name, Skipped::JustChanged));
            continue;
        }
        if meta.len() > MAX_IMPORT_BYTES {
            report.skipped.push((name, Skipped::TooLarge(meta.len())));
            continue;
        }
        candidates.push(path);
    }
    Ok(candidates)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AudioName {
    /// A recording's name.
    Complete,
    /// A recording's name as a sync tool gives it while the file arrives.
    Syncing,
}

/// Whether `name` is a recording's, and whether it is still arriving; `None` for anything else.
fn audio_name(name: &str) -> Option<AudioName> {
    let lower = name.to_ascii_lowercase();
    let has_audio_extension = |text: &str| {
        Path::new(text)
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| AUDIO_EXTENSIONS.contains(&ext))
    };
    let syncing_suffix = SYNCING_SUFFIXES
        .iter()
        .find(|suffix| lower.ends_with(*suffix));
    let hidden = lower.starts_with('.') || lower.starts_with('~');
    let inner = syncing_suffix.map_or(lower.as_str(), |suffix| {
        &lower[..lower.len() - suffix.len()]
    });
    let inner = inner.trim_start_matches(['.', '~']);
    if syncing_suffix.is_some() || hidden {
        // `.memo.m4a.icloud`, `memo.m4a.part`, `~memo.m4a`: a recording still arriving.
        return (has_audio_extension(inner)
            || AUDIO_EXTENSIONS
                .iter()
                .any(|ext| inner.contains(&format!(".{ext}."))))
        .then_some(AudioName::Syncing);
    }
    has_audio_extension(&lower).then_some(AudioName::Complete)
}

fn recently_changed(meta: &fs::Metadata, now: SystemTime) -> bool {
    meta.modified()
        .ok()
        .and_then(|modified| now.duration_since(modified).ok())
        .is_none_or(|age| age < SETTLE_TIME)
}

/// A recording read and transcribed.
struct Heard {
    /// The words; `None` when nothing was heard.
    transcript: Option<String>,
    len: u64,
    digest: String,
    modified: SystemTime,
}

enum FileOutcome {
    /// Imported before (same contents).
    Known,
    Skipped(Skipped),
    Failed(String),
    /// A termination signal arrived while it was being transcribed.
    Stopped,
    Heard(Heard),
}

/// Read `path` through one handle ([`read_recording`]), check the ledger, transcribe it.
async fn import_file(
    path: &Path,
    ledger: &ImportLedger,
    asr: &AsrClient,
    vocabulary: &[String],
) -> FileOutcome {
    let (bytes, modified) = match read_recording(path, SystemTime::now()) {
        Ok(recording) => recording,
        Err(outcome) => return outcome,
    };
    let len = bytes.len() as u64;
    let digest = fnv1a64(&bytes);
    if ledger.contains(len, &digest) {
        return FileOutcome::Known;
    }
    let audio = match prepare_for_speech(bytes) {
        Ok(audio) => audio,
        // Never sent as it is: its header may lie about its length.
        Err(err) => return FileOutcome::Skipped(Skipped::Unconvertible(err.to_string())),
    };
    let filename = file_label(path);
    let mut transcription = Box::pin(asr.transcribe(audio, &filename, vocabulary));
    let mut poll = tokio::time::interval(Duration::from_millis(100));
    let result = loop {
        tokio::select! {
            result = &mut transcription => break result,
            _ = poll.tick() => {
                if termination_requested() {
                    return FileOutcome::Stopped;
                }
            }
        }
    };
    match result {
        Ok(text) => FileOutcome::Heard(Heard {
            transcript: Some(text.trim().to_string()).filter(|t| !t.is_empty()),
            len,
            digest,
            modified,
        }),
        Err(crate::asr::AsrError::EmptyTranscript) => FileOutcome::Heard(Heard {
            transcript: None,
            len,
            digest,
            modified,
        }),
        Err(err) => FileOutcome::Failed(format!("speech-to-text failed: {err}")),
    }
}

/// Read the recording at `path` and its modification time, if it is a settled regular file of at
/// most [`MAX_IMPORT_BYTES`]. Everything is checked on one open handle, which neither follows a
/// symbolic link nor waits on a pipe, so a file swapped for a link, grown or still written since
/// the folder was scanned is caught here: size and time before and after the read must agree.
fn read_recording(path: &Path, now: SystemTime) -> Result<(Vec<u8>, SystemTime), FileOutcome> {
    let skipped = |why| Err(FileOutcome::Skipped(why));
    let failed = |what: &str, err: RegularFileError| {
        let why = match err {
            RegularFileError::Io(err) => err.to_string(),
            other => other.to_string(),
        };
        Err(FileOutcome::Failed(format!("could not {what} it ({why})")))
    };
    let (file, before) = match open_regular(path, Links::Refuse) {
        Ok(opened) => opened,
        Err(RegularFileError::SymbolicLink) => return skipped(Skipped::SymbolicLink),
        Err(RegularFileError::NotRegular) => return skipped(Skipped::NotARegularFile),
        // Moved away or renamed by the sync tool since the scan.
        Err(RegularFileError::NotFound) => return skipped(Skipped::StillSyncing),
        Err(err) => return failed("open", err),
    };
    if before.len() == 0 {
        return skipped(Skipped::StillSyncing);
    }
    if recently_changed(&before, now) {
        return skipped(Skipped::JustChanged);
    }
    if before.len() > MAX_IMPORT_BYTES {
        return skipped(Skipped::TooLarge(before.len()));
    }
    let bytes = match read_to_limit(&file, MAX_IMPORT_BYTES) {
        Ok(bytes) => bytes,
        Err(RegularFileError::TooLarge { limit }) => {
            return skipped(Skipped::TooLarge(limit + 1));
        }
        Err(err) => return failed("read", err),
    };
    let settled = file
        .metadata()
        .is_ok_and(|after| same_state(&before, &after))
        && bytes.len() as u64 == before.len();
    if !settled {
        return skipped(Skipped::StillSyncing);
    }
    Ok((bytes, before.modified().unwrap_or(now)))
}

fn same_state(before: &fs::Metadata, after: &fs::Metadata) -> bool {
    after.len() == before.len() && after.modified().ok() == before.modified().ok()
}

fn print_report(report: &Report, dir: &Path, output: CaptureOutput) -> anyhow::Result<()> {
    let CaptureOutput { mode, ui, .. } = output;
    let mut out = io::stdout().lock();
    if mode.json {
        let doc = json!({
            "imported": report.imported.iter().map(|(file, entry)| json!({"file": file, "entry": entry})).collect::<Vec<_>>(),
            "nothing_heard": report.silent,
            "skipped": report.skipped.iter().map(|(file, why)| json!({"file": file, "reason": why.reason()})).collect::<Vec<_>>(),
            "failed": report.failed.iter().map(|(file, error)| json!({"file": file, "error": error})).collect::<Vec<_>>(),
            "already_imported": report.already,
        });
        writeln!(out, "{}", crate::text::to_json_pretty(&doc)?)?;
        return Ok(());
    }
    let env = RenderEnv::stdout(ui);
    let color = env.color;
    let row = |mark: String, text: &str| {
        writeln!(
            io::stdout().lock(),
            "{}",
            env.hanging(&format!("  {mark} "), text)
        )
    };
    if report.imported.is_empty() {
        let what = if report.failed.is_empty() {
            "Nothing new to import from"
        } else {
            "Nothing imported from"
        };
        let nothing = format!(
            "{what} {}.",
            sanitize_display_text(&dir.display().to_string())
        );
        writeln!(out, "{}", env.hanging("", &nothing))?;
    } else {
        let one = report.imported.len() == 1;
        let imported = format!(
            "Imported {} into the inbox: `taskvoice inbox` opens {}",
            count_noun(report.imported.len(), "recording", "recordings"),
            if one { "it" } else { "them one by one" },
        );
        let mark = style::cyan(color, "◆");
        writeln!(out, "{}", env.hanging(&format!("{mark} "), &imported))?;
    }
    for (file, entry) in &report.imported {
        let imported = format!(
            "{} → {}",
            sanitize_display_text(file),
            sanitize_display_text(entry)
        );
        row(style::green(color, "✓"), &imported)?;
    }
    for file in &report.silent {
        let silent = format!("{}: nothing heard, not queued", sanitize_display_text(file));
        row(style::dim(color, "·"), &silent)?;
    }
    for (file, why) in &report.skipped {
        let skipped = format!("{}: {}", sanitize_display_text(file), why.reason());
        row(style::dim(color, "·"), &skipped)?;
    }
    for (file, error) in &report.failed {
        let failed = format!(
            "{}: {}, left for the next import",
            sanitize_display_text(file),
            sanitize_display_text(error)
        );
        row(style::amber(color, "⚠"), &failed)?;
    }
    if report.already > 0 {
        writeln!(
            out,
            "  {}",
            style::muted(
                color,
                &format!(
                    "{} imported before",
                    count_noun(report.already, "recording", "recordings")
                )
            )
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capture_commit::CaptureOrigin;
    use crate::recovery::inbox::list_entries;

    fn staged(state_dir: &Path) -> PathBuf {
        let origin = CaptureOrigin {
            project: None,
            cwd: state_dir.to_path_buf(),
            instructions: None,
            meeting_id: None,
            captured_at: Local::now().fixed_offset(),
        };
        stage(QueueRequest {
            state_dir,
            origin: &origin,
            source: InboxSource::Import,
            transcript: "call the plumber",
            items: None,
            left_out: Vec::new(),
            open_tasks: &[],
            source_file: Some("memo.m4a".into()),
        })
        .unwrap()
    }

    fn settled(path: &Path, len: u64) {
        let file = fs::File::create(path).unwrap();
        file.set_len(len).unwrap();
        file.set_modified(SystemTime::now() - Duration::from_secs(60))
            .unwrap();
    }

    fn mkfifo(path: &Path) {
        let name = std::ffi::CString::new(path.as_os_str().as_encoded_bytes()).unwrap();
        // SAFETY: `name` is a valid NUL-terminated path for the duration of the call.
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
    }

    /// A file is judged as it is when read, on the handle that reads it, not as the
    /// scan saw it: grown past the limit, still being written, swapped for a symbolic link or for
    /// a pipe since the scan, it is left alone, and reading a pipe never blocks.
    #[test]
    fn a_file_that_changed_since_the_scan_is_judged_as_it_is_when_read() {
        let tmp = tempfile::TempDir::new().unwrap();
        let memo = tmp.path().join("memo.wav");
        settled(&memo, 1_000);
        let mut report = Report::default();
        let candidates = scan_folder(tmp.path(), SystemTime::now(), &mut report).unwrap();
        assert_eq!(candidates, vec![memo.clone()]);
        let read = |now| read_recording(&memo, now);
        assert!(matches!(read(SystemTime::now()), Ok((bytes, _)) if bytes.len() == 1_000));

        settled(&memo, MAX_IMPORT_BYTES + 1);
        assert!(matches!(
            read(SystemTime::now()),
            Err(FileOutcome::Skipped(Skipped::TooLarge(len))) if len == MAX_IMPORT_BYTES + 1
        ));

        settled(&memo, 1_000);
        fs::OpenOptions::new()
            .append(true)
            .open(&memo)
            .unwrap()
            .write_all(b"more")
            .unwrap();
        assert!(matches!(
            read(SystemTime::now()),
            Err(FileOutcome::Skipped(Skipped::JustChanged))
        ));

        let elsewhere = tmp.path().join("elsewhere.bin");
        settled(&elsewhere, 1_000);
        fs::remove_file(&memo).unwrap();
        std::os::unix::fs::symlink(&elsewhere, &memo).unwrap();
        assert!(matches!(
            read(SystemTime::now()),
            Err(FileOutcome::Skipped(Skipped::SymbolicLink))
        ));

        fs::remove_file(&memo).unwrap();
        mkfifo(&memo);
        assert!(matches!(
            read(SystemTime::now()),
            Err(FileOutcome::Skipped(Skipped::NotARegularFile))
        ));
        let mut report = Report::default();
        assert!(
            scan_folder(tmp.path(), SystemTime::now(), &mut report)
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            report.skipped,
            vec![("memo.wav".to_string(), Skipped::NotARegularFile)]
        );
    }

    /// An import that stopped after writing an entry publishes it next time if the ledger
    /// recorded its file (so the file is not imported again), and removes it otherwise (so the
    /// file, which the ledger does not know, is imported again): never lost, never twice.
    #[test]
    fn an_interrupted_import_is_finished_or_undone_by_the_ledger() {
        let tmp = tempfile::TempDir::new().unwrap();
        let recorded = staged(tmp.path());
        let unrecorded = staged(tmp.path());
        let ledger = ImportLedger {
            files: vec![ImportedFile {
                name: "memo.m4a".into(),
                len: 3,
                fnv1a64: fnv1a64(b"abc"),
                imported_at: Utc::now(),
                entry: Some(published_name(&recorded)),
            }],
        };
        assert!(list_entries(tmp.path()).is_empty());
        finish_interrupted_imports(tmp.path(), &ledger).unwrap();
        let listed = list_entries(tmp.path());
        assert_eq!(listed.len(), 1);
        assert_eq!(entry_name(&listed[0]), published_name(&recorded));
        assert!(staged_entries(tmp.path()).is_empty());
        assert!(!unrecorded.exists());
    }

    #[test]
    fn recordings_are_told_from_files_still_arriving_and_from_everything_else() {
        assert_eq!(audio_name("memo.m4a"), Some(AudioName::Complete));
        assert_eq!(audio_name("Memo 2.M4A"), Some(AudioName::Complete));
        assert_eq!(audio_name("call.wav"), Some(AudioName::Complete));
        for syncing in [
            "memo.m4a.part",
            ".memo.m4a.icloud",
            "~memo.m4a",
            ".syncthing.memo.m4a.tmp",
            "memo.m4a.crdownload",
            ".memo.m4a",
        ] {
            assert_eq!(audio_name(syncing), Some(AudioName::Syncing), "{syncing}");
        }
        for other in [".DS_Store", "notes.txt", "photo.jpg", "x.tmp", "README"] {
            assert_eq!(audio_name(other), None, "{other}");
        }
    }
}
