//! Session storage, exact and prefix lookup, and per-session ownership.

use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use super::model::{MEETING_FORMAT, MeetingListEntry, MeetingRecord, MeetingStatus};
use crate::history::CommittedItem;
use crate::state::format::{NewerFormat, ReadError, from_json, to_json_pretty, to_json_vec};
use crate::state::{LockGuard, acquire_blocking_lock, try_acquire_exclusive_lock};
use crate::state::{ensure_private_dir, write_private_file_atomic};
use crate::taskwarrior::project_matches_scope;
use anyhow::{Context, bail};
use chrono::{DateTime, Utc};
use serde::Deserialize;
use serde::de::{Deserializer, IgnoredAny, Visitor};
use uuid::Uuid;

pub fn meeting_sessions_dir(state_dir: &Path) -> PathBuf {
    state_dir.join("meeting_sessions")
}

pub fn session_dir(state_dir: &Path, id: &str) -> PathBuf {
    meeting_sessions_dir(state_dir).join(id)
}

pub fn session_chunks_dir(state_dir: &Path, id: &str) -> PathBuf {
    session_dir(state_dir, id).join("chunks")
}

/// Validate that a session ID or chunk filename is a single safe path component (no `/`, `..`, NUL).
pub(crate) fn is_safe_single_component(raw: &str) -> bool {
    if raw.is_empty() || raw.contains(['\0', '/', '\\']) {
        return false;
    }
    let mut comps = Path::new(raw).components();
    matches!(comps.next(), Some(Component::Normal(_))) && comps.next().is_none()
}

pub fn generate_meeting_id(now: DateTime<Utc>) -> String {
    let short = &Uuid::new_v4().simple().to_string()[..6];
    format!("{}-{short}", now.format("%Y%m%d-%H%M%S"))
}

/// Atomically persist `session.json`, lightweight `meta.json`, and `transcript.txt` inside
/// `<state_dir>/meeting_sessions/<id>/` with private `0700`/`0600` permissions on Unix.
#[cfg(test)]
pub fn save_meeting_session(state_dir: &Path, record: &MeetingRecord) -> anyhow::Result<()> {
    let lock = SessionLock::acquire(state_dir, &record.id)?;
    if session_dir(state_dir, &record.id)
        .join("session.json")
        .try_exists()?
    {
        let saved = lock.load()?;
        if saved.created_at != record.created_at
            || saved.progress.revision != record.progress.revision
            || saved.updated_at != record.updated_at
        {
            bail!("meeting `{}` changed since it was loaded", record.id);
        }
        lock.revision
            .store(saved.progress.revision, Ordering::Relaxed);
    }
    lock.save(record)
}

pub(crate) fn check_directory(path: &Path) -> anyhow::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() => Ok(()),
        Ok(_) => bail!(
            "refusing symlinked or invalid meeting directory {}",
            path.display()
        ),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err.into()),
    }
}

fn persist(state_dir: &Path, record: &MeetingRecord) -> anyhow::Result<()> {
    let dir = session_dir(state_dir, &record.id);
    check_directory(&meeting_sessions_dir(state_dir))?;
    check_directory(&dir)?;
    ensure_private_dir(&dir)?;
    let json_bytes = to_json_pretty(record, MEETING_FORMAT)?;
    write_private_file_atomic(&dir.join("session.json"), &json_bytes, true)?;
    let meta = MeetingListEntry::from(record);
    let meta_bytes = to_json_vec(&meta, MEETING_FORMAT)?;
    write_private_file_atomic(&dir.join("meta.json"), &meta_bytes, true)?;
    if !record.transcript.is_empty() {
        write_private_file_atomic(
            &dir.join("transcript.txt"),
            record.transcript.as_bytes(),
            true,
        )?;
    }
    Ok(())
}

/// The meetings in scope, newest first and at most `limit` (0 for all), from one pass over
/// `meeting_sessions/` that reads each session's small `meta.json` and never a transcript. Sessions
/// a newer taskvoice wrote and sessions that cannot be read are left out; [`scan_meetings`]
/// names them.
pub fn list_meeting_entries(
    state_dir: &Path,
    project_filter: Option<&str>,
    limit: usize,
) -> Vec<MeetingListEntry> {
    scan_meetings(state_dir, project_filter, limit).entries
}

/// A session a newer taskvoice wrote: its ID and why it is refused.
pub(crate) type NewerSession = (String, NewerFormat);

/// What one pass over `meeting_sessions/` found.
#[derive(Debug, Default)]
pub(crate) struct MeetingScan {
    /// The readable sessions in scope, newest first, at most the limit asked for.
    pub(crate) entries: Vec<MeetingListEntry>,
    /// Sessions a newer taskvoice wrote, newest first. Their project cannot be read, so they are
    /// named whatever the scope.
    pub(crate) newer: Vec<NewerSession>,
    /// Sessions whose `meta.json` and `session.json` are both missing or damaged, newest first.
    pub(crate) unreadable: Vec<String>,
}

/// One pass over `meeting_sessions/`, newest first by directory name. A session's `meta.json`
/// is enough for its row; `session.json` is read only when `meta.json` is missing, damaged or
/// names another meeting, and then without keeping its transcript or chunks (see
/// [`SessionHead`]).
///
/// Generated IDs begin with their creation second (UTC), so with a `limit` the scan stops once
/// it has that many rows and the next directory was created in an earlier second; sessions it
/// did not reach are not checked. Directory names that are not generated IDs, or a row whose
/// creation time does not match its ID, turn the early stop off.
pub(crate) fn scan_meetings(
    state_dir: &Path,
    project_filter: Option<&str>,
    limit: usize,
) -> MeetingScan {
    let mut scan = MeetingScan::default();
    let root = meeting_sessions_dir(state_dir);
    if check_directory(&root).is_err() {
        return scan;
    }
    let Ok(dir) = fs::read_dir(&root) else {
        return scan;
    };
    let mut names: Vec<String> = dir
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().into_string().ok()?;
            (is_safe_single_component(&name)
                && fs::symlink_metadata(entry.path()).is_ok_and(|md| md.is_dir()))
            .then_some(name)
        })
        .collect();
    names.sort_unstable_by(|a, b| b.cmp(a));
    let mut ordered = limit > 0 && names.iter().all(|name| id_second(name).is_some());
    for name in names {
        if ordered
            && let Some(last) = scan.entries.get(limit.saturating_sub(1))
            && id_second(&name) < id_second(&last.id)
        {
            break;
        }
        match read_list_entry(&root.join(&name), &name) {
            Listed::Entry(entry) => {
                ordered &= id_second(&name)
                    == Some(
                        entry
                            .created_at
                            .format(ID_SECOND_FORMAT)
                            .to_string()
                            .as_str(),
                    );
                if project_filter
                    .is_none_or(|proj| project_matches_scope(entry.project.as_deref(), proj))
                {
                    scan.entries.push(entry);
                }
            }
            Listed::Newer(why) => scan.newer.push((name, why)),
            Listed::Unreadable => scan.unreadable.push(name),
        }
    }
    scan.entries.sort_by(|a, b| {
        b.created_at
            .cmp(&a.created_at)
            .then_with(|| b.id.cmp(&a.id))
    });
    if limit > 0 {
        scan.entries.truncate(limit);
    }
    scan
}

/// How [`generate_meeting_id`] writes the creation second at the start of an ID.
const ID_SECOND_FORMAT: &str = "%Y%m%d-%H%M%S";

/// The creation second a generated meeting ID starts with (`YYYYMMDD-HHMMSS`), or `None` when
/// `id` is not one.
fn id_second(id: &str) -> Option<&str> {
    let bytes = id.as_bytes();
    let generated = bytes.len() > 16
        && bytes[..8].iter().all(u8::is_ascii_digit)
        && bytes[8] == b'-'
        && bytes[9..15].iter().all(u8::is_ascii_digit)
        && bytes[15] == b'-';
    generated.then(|| &id[..15])
}

/// One session directory, as listing sees it.
enum Listed {
    Entry(MeetingListEntry),
    Newer(NewerFormat),
    Unreadable,
}

/// The list row of the session in `dir_path`, from `meta.json` when it holds this session's row,
/// else from `session.json`.
fn read_list_entry(dir_path: &Path, dir_name: &str) -> Listed {
    let meta_path = dir_path.join("meta.json");
    let listed = fs::symlink_metadata(&meta_path)
        .ok()
        .filter(|md| md.is_file())
        .and_then(|_| fs::read(&meta_path).ok())
        .map(|raw| from_json::<MeetingListEntry>(&raw, MEETING_FORMAT));
    match listed {
        Some(Err(ReadError::Newer(found))) => Listed::Newer(NewerFormat::version(
            meta_path,
            format!("meeting `{dir_name}`"),
            found,
            MEETING_FORMAT,
        )),
        Some(Ok(entry)) if entry.id == dir_name => Listed::Entry(entry),
        _ => {
            let Some(raw) = read_session_file(dir_path) else {
                return Listed::Unreadable;
            };
            match from_json::<SessionHead>(&raw, MEETING_FORMAT) {
                Ok(head) => Listed::Entry(head.into_entry(dir_name)),
                Err(ReadError::Newer(found)) => Listed::Newer(NewerFormat::version(
                    dir_path.join("session.json"),
                    format!("meeting `{dir_name}`"),
                    found,
                    MEETING_FORMAT,
                )),
                Err(ReadError::Invalid) => Listed::Unreadable,
            }
        }
    }
}

/// The fields of `session.json` a list row needs, read without keeping the transcript, the
/// chunks or the analysis' text: only their word and item counts. For sessions without a usable
/// `meta.json` (older versions wrote none, or a crash between the two files).
#[derive(Deserialize)]
struct SessionHead {
    created_at: DateTime<Utc>,
    title: String,
    #[serde(default)]
    project: Option<String>,
    #[serde(default)]
    attendees: Vec<String>,
    #[serde(default)]
    duration_secs: Option<f64>,
    status: MeetingStatus,
    #[serde(default)]
    transcript: WordCount,
    #[serde(default)]
    analysis: Option<AnalysisCounts>,
    #[serde(default)]
    markdown_path: Option<PathBuf>,
    #[serde(default)]
    committed_task_count: usize,
}

impl SessionHead {
    /// The row [`MeetingListEntry::from`] derives from the full record, bound to the directory's
    /// name.
    fn into_entry(self, dir_name: &str) -> MeetingListEntry {
        let (decision_count, extracted_item_count) = self
            .analysis
            .map_or((0, 0), |a| (a.key_decisions.len(), a.items.len()));
        MeetingListEntry {
            id: dir_name.to_string(),
            created_at: self.created_at,
            title: self.title,
            project: self.project,
            attendees: self.attendees,
            duration_secs: self.duration_secs,
            status: self.status,
            word_count: self.transcript.0,
            decision_count,
            extracted_item_count,
            committed_task_count: self.committed_task_count,
            markdown_path: self.markdown_path,
        }
    }
}

/// How many decisions and proposed items an analysis holds, without their text.
#[derive(Deserialize)]
struct AnalysisCounts {
    #[serde(default)]
    key_decisions: Vec<IgnoredAny>,
    #[serde(default)]
    items: Vec<IgnoredAny>,
}

/// The number of words in a JSON string, counted while it is parsed instead of kept.
#[derive(Default)]
struct WordCount(usize);

impl<'de> Deserialize<'de> for WordCount {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Words;
        impl Visitor<'_> for Words {
            type Value = WordCount;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("a transcript string")
            }
            fn visit_str<E: serde::de::Error>(self, text: &str) -> Result<WordCount, E> {
                Ok(WordCount(text.split_whitespace().count()))
            }
        }
        deserializer.deserialize_str(Words)
    }
}

/// A session's `session.json`: `Ok(None)` when it is missing or cannot be read, an error when a
/// newer taskvoice wrote it.
fn load_verified_session_file(
    dir_path: &Path,
    expected_id: &str,
) -> Result<Option<MeetingRecord>, NewerFormat> {
    let Some(raw) = read_session_file(dir_path) else {
        return Ok(None);
    };
    let mut rec: MeetingRecord = match from_json(&raw, MEETING_FORMAT) {
        Ok(rec) => rec,
        Err(ReadError::Newer(found)) => {
            return Err(NewerFormat::version(
                dir_path.join("session.json"),
                format!("meeting `{expected_id}`"),
                found,
                MEETING_FORMAT,
            ));
        }
        Err(ReadError::Invalid) => return Ok(None),
    };
    // Bind session identity to the enumerated directory name (never trust tampered internal ID).
    rec.id = expected_id.to_string();
    // Sanitize chunk filenames against path traversal.
    for c in &mut rec.chunks {
        if let Some(ref fname) = c.audio_filename
            && !is_safe_single_component(fname)
        {
            c.audio_filename = None;
        }
    }
    Ok(Some(rec))
}

/// The bytes of `session.json` in a real (not symlinked) session directory.
fn read_session_file(dir_path: &Path) -> Option<Vec<u8>> {
    if !fs::symlink_metadata(dir_path.parent()?).ok()?.is_dir()
        || !fs::symlink_metadata(dir_path).ok()?.is_dir()
    {
        return None;
    }
    let session_file = dir_path.join("session.json");
    if !fs::symlink_metadata(&session_file).ok()?.is_file() {
        return None;
    }
    fs::read(&session_file).ok()
}

/// List full saved meeting sessions sorted newest-first, optionally filtered by exact project scope.
pub fn list_meeting_sessions(
    state_dir: &Path,
    project_filter: Option<&str>,
    limit: usize,
) -> Vec<MeetingRecord> {
    let entries = list_meeting_entries(state_dir, project_filter, limit);
    entries
        .into_iter()
        .filter_map(|e| read_exact(state_dir, &e.id, project_filter).ok())
        .collect()
}

/// Why the session `id` cannot be opened when its `session.json` is missing or damaged.
fn unreadable_session(id: &str) -> String {
    format!(
        "meeting `{id}` could not be read: its session.json is missing or damaged. Move its folder out of `meeting_sessions` in the state directory to keep it from being listed"
    )
}

/// Load a saved meeting session by `"latest"`, exact ID (O(1) direct open), or unique ID prefix,
/// optionally constrained to `project_scope`.
pub fn load_meeting_session_scoped(
    state_dir: &Path,
    id_or_latest: &str,
    project_scope: Option<&str>,
) -> anyhow::Result<MeetingRecord> {
    let query = id_or_latest.trim();
    if query.is_empty() {
        bail!("meeting ID cannot be empty (pass `latest` or an ID from `taskvoice meeting list`)");
    }

    // An exact ID opens its directory directly instead of listing every session.
    if !query.eq_ignore_ascii_case("latest") && is_safe_single_component(query) {
        let candidate_dir = session_dir(state_dir, query);
        if candidate_dir.is_dir()
            && !fs::symlink_metadata(&candidate_dir)
                .map(|m| m.file_type().is_symlink())
                .unwrap_or(true)
        {
            let Some(rec) = load_verified_session_file(&candidate_dir, query)? else {
                bail!("{}", unreadable_session(query));
            };
            if let Some(proj) = project_scope
                && !project_matches_scope(rec.project.as_deref(), proj)
            {
                bail!(
                    "meeting `{query}` belongs to project `{}` (outside active scope `{proj}`; pass `--all` to access)",
                    rec.project.as_deref().unwrap_or("global")
                );
            }
            return Ok(rec);
        }
    }

    let MeetingScan {
        entries,
        newer,
        unreadable,
    } = scan_meetings(state_dir, project_scope, 0);
    // Never pick an older meeting because the one meant was written by a newer taskvoice: the
    // newest session for `latest`, any session the prefix matches otherwise.
    let latest = query.eq_ignore_ascii_case("latest");
    let newest_readable = entries.first().map(|e| e.id.as_str());
    if let Some((_, why)) = newer.into_iter().find(|(id, _)| {
        if latest {
            newest_readable.is_none_or(|newest| id.as_str() > newest)
        } else {
            id.starts_with(query)
        }
    }) {
        return Err(why.into());
    }
    if entries.is_empty() {
        if !latest && let Some(id) = unreadable.iter().find(|id| id.starts_with(query)) {
            bail!("{}", unreadable_session(id));
        }
        if let Some(proj) = project_scope {
            bail!(
                "no meetings recorded in project `{proj}` (pass `--all` or start one with `taskvoice meeting`)"
            );
        }
        bail!("no meetings recorded yet (start one with `taskvoice meeting`)");
    }

    if query.eq_ignore_ascii_case("latest") {
        let first = &entries[0];
        return read_exact(state_dir, &first.id, project_scope);
    }

    // Prefix match ONLY (no substring `.contains()` matching across unrelated IDs).
    let matches: Vec<&MeetingListEntry> =
        entries.iter().filter(|m| m.id.starts_with(query)).collect();
    match matches.len() {
        0 => {
            if let Some(id) = unreadable.iter().find(|id| id.starts_with(query)) {
                bail!("{}", unreadable_session(id));
            }
            bail!("no meeting matching prefix `{query}` (run `taskvoice meeting list` to view IDs)")
        }
        1 => {
            let id = &matches[0].id;
            read_exact(state_dir, id, project_scope)
        }
        n => {
            let sample: Vec<&str> = matches.iter().take(5).map(|m| m.id.as_str()).collect();
            bail!(
                "ambiguous meeting ID prefix `{query}` matched {n} sessions ({}); pass a longer prefix",
                sample.join(", ")
            );
        }
    }
}

/// Load a saved meeting session across all projects (convenience wrapper).
pub fn load_meeting_session(state_dir: &Path, id_or_latest: &str) -> anyhow::Result<MeetingRecord> {
    load_meeting_session_scoped(state_dir, id_or_latest, None)
}

/// A lock outside the removable session directory. Always acquire the retry
/// lock (if needed) first and Taskwarrior history last. Contenders fail fast.
#[derive(Clone)]
pub(crate) struct SessionLock {
    _guard: Arc<LockGuard>,
    pub(crate) state_dir: PathBuf,
    id: String,
    revision: Arc<AtomicU64>,
}

impl SessionLock {
    pub(crate) fn acquire(state_dir: &Path, id: &str) -> anyhow::Result<Self> {
        if !is_safe_single_component(id) {
            bail!("invalid meeting session id `{id}`");
        }
        let locks = state_dir.join("meeting_locks");
        check_directory(&locks)?;
        let path = locks.join(format!("{id}.lock"));
        let guard = try_acquire_exclusive_lock(&path)?.with_context(|| {
            format!("meeting `{id}` is busy. Try again when the current operation finishes")
        })?;
        Ok(Self {
            _guard: Arc::new(guard),
            state_dir: state_dir.to_path_buf(),
            id: id.into(),
            revision: Arc::new(AtomicU64::new(0)),
        })
    }

    pub(crate) fn start(state_dir: &Path, id: &str) -> anyhow::Result<Self> {
        let lock = Self::acquire(state_dir, id)?;
        if session_dir(state_dir, id).try_exists()? {
            bail!("meeting `{id}` already exists");
        }
        Ok(lock)
    }

    pub(crate) fn save(&self, record: &MeetingRecord) -> anyhow::Result<()> {
        if record.id != self.id {
            bail!("meeting identity changed while saving");
        }
        let prev = self
            .revision
            .load(Ordering::Relaxed)
            .max(record.progress.revision);
        let next_revision = prev.saturating_add(1);
        let mut stamped = record.clone();
        stamped.progress.revision = next_revision;
        persist(&self.state_dir, &stamped)?;
        self.revision.store(next_revision, Ordering::Relaxed);
        Ok(())
    }

    pub(crate) fn chunks_dir(&self) -> anyhow::Result<PathBuf> {
        let path = session_chunks_dir(&self.state_dir, &self.id);
        check_directory(&meeting_sessions_dir(&self.state_dir))?;
        check_directory(&session_dir(&self.state_dir, &self.id))?;
        check_directory(&path)?;
        Ok(path)
    }

    pub(crate) fn lock_notes(&self) -> io::Result<LockGuard> {
        acquire_blocking_lock(&self.state_dir.join("meeting_notes.lock"))
    }

    /// Check that `record` is still what the session holds and has no tasks waiting for
    /// `retry`, before the caller deletes its note and then [`Self::remove_directory`].
    pub(crate) fn check_deletable(&self, record: &MeetingRecord) -> anyhow::Result<()> {
        let current = self.load()?;
        if self.id != record.id
            || current.updated_at != record.updated_at
            || current.progress.revision != record.progress.revision
        {
            bail!("meeting changed before deletion. Check the meeting and try again");
        }
        if record.progress.pending_retry {
            bail!(
                "meeting `{}` has tasks awaiting retry. Resolve them with `taskvoice retry` before deleting the meeting",
                self.id
            );
        }
        Ok(())
    }

    pub(crate) fn remove_directory(&self) -> anyhow::Result<()> {
        let dir = session_dir(&self.state_dir, &self.id);
        check_directory(&meeting_sessions_dir(&self.state_dir))?;
        check_directory(&dir)?;
        fs::remove_dir_all(&dir)
            .with_context(|| format!("failed removing session directory {}", dir.display()))
    }

    fn load(&self) -> anyhow::Result<MeetingRecord> {
        read_exact(&self.state_dir, &self.id, None)
    }

    /// Retry calls this under the same lock it acquired before changing Taskwarrior.
    pub(crate) fn record_committed(
        &self,
        items: &[CommittedItem],
        pending_retry: bool,
    ) -> anyhow::Result<()> {
        self.record_retry_outcome(items, pending_retry, false)
    }

    pub(crate) fn record_retry_outcome(
        &self,
        items: &[CommittedItem],
        pending_retry: bool,
        uncertain: bool,
    ) -> anyhow::Result<()> {
        let mut record = self.load()?;
        record.progress.commit_pending |= uncertain;
        record.record_committed(items);
        record.progress.pending_retry = pending_retry;
        record.updated_at = Utc::now();
        self.save(&record)
    }
}

/// Resolve once, then reload by exact ID and recheck scope after acquiring the lock.
/// A concurrent delete must not retarget a prefix or `latest` to a different session.
pub(crate) fn lock_selected(
    state_dir: &Path,
    selector: &str,
    scope: Option<&str>,
) -> anyhow::Result<(SessionLock, MeetingRecord)> {
    let id = load_meeting_session_scoped(state_dir, selector, scope)?.id;
    let lock = SessionLock::acquire(state_dir, &id)?;
    let record = read_exact(state_dir, &id, scope)?;
    Ok((lock, record))
}

/// A saved remainder can outlive a session removed by an older version.
/// Dropping it is safe, but replay still requires a verified live session.
pub(crate) fn lock_session_for_drop(
    state_dir: &Path,
    id: &str,
) -> anyhow::Result<Option<SessionLock>> {
    let lock = SessionLock::acquire(state_dir, id)?;
    let dir = session_dir(state_dir, id);
    check_directory(&meeting_sessions_dir(state_dir))?;
    check_directory(&dir)?;
    if !dir.try_exists()? {
        return Ok(None);
    }
    lock.load()?;
    Ok(Some(lock))
}

/// A retry sidecar must refer to an existing, exact ID, never a prefix.
pub(crate) fn lock_session(state_dir: &Path, id: &str) -> anyhow::Result<SessionLock> {
    let lock = SessionLock::acquire(state_dir, id)?;
    lock.load()?;
    Ok(lock)
}

fn read_exact(state_dir: &Path, id: &str, scope: Option<&str>) -> anyhow::Result<MeetingRecord> {
    // A newer session is refused with its own error, which the binary gives a hint for.
    let record = load_verified_session_file(&session_dir(state_dir, id), id)?
        .with_context(|| unreadable_session(id))?;
    if let Some(project) = scope
        && !project_matches_scope(record.project.as_deref(), project)
    {
        bail!("meeting `{id}` is outside active scope `{project}` (pass `--all` to access)");
    }
    Ok(record)
}
