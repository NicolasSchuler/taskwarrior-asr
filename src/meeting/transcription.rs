//! File ingestion, interrupted recording recovery and audio cleanup.

use super::asr_queue::{ChunkAsr, ChunkRunner};
use super::presentation::{meeting_input, render_meeting_transcribing_frame};
use super::store::{SessionLock, is_safe_single_component};
use super::{
    ChunkStatus, MeetingChunkRecord, MeetingRecord, MeetingStatus, assemble_chunks_transcript,
};
use crate::audio::AudioError;
use crate::audio::speech::{MIN_SPEECH_DURATION_MS, MIN_SPEECH_PEAK_RMS};
use crate::audio::{is_wav_file, load_audio_file, split_wav_file_into_chunks};
use crate::context::ResolvedContext;
use crate::state::{ensure_private_dir, write_private_file_atomic};
use crate::ui::input::poll_cancel_key;
use crate::ui::renderer::InlineRenderer;
use crate::ui::views::{Progress, RenderEnv};
use crate::ui::{UiContext, count_noun};
use anyhow::{Context, bail};
use chrono::Utc;
use std::fs;
use std::io::{self, IsTerminal, Read};
use std::path::Path;
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

pub(super) fn read_transcript_input(path: &Path) -> anyhow::Result<String> {
    if path.as_os_str() == "-" {
        if io::stdin().is_terminal() {
            bail!("`--transcript -` requires piped stdin input");
        }
        let mut buf = String::new();
        io::stdin().read_to_string(&mut buf)?;
        return Ok(buf);
    }
    fs::read_to_string(path)
        .with_context(|| format!("failed reading transcript file {}", path.display()))
}

/// Chunks of a WAV file as the splitter writes them: each chunk's audio is on disk before its
/// record arrives, and `done` gives the file's length once every chunk was written.
pub(super) struct SplitFeed {
    chunks: mpsc::UnboundedReceiver<MeetingChunkRecord>,
    done: tokio::task::JoinHandle<Result<f64, AudioError>>,
}

/// Save the audio of `--file` as chunks: a WAV file is split on Tokio's blocking pool while the
/// first chunks are already transcribed (the returned feed); any other format is saved as the
/// single chunk before this returns. Memory holds one chunk of audio at a time; the feed holds
/// only chunk records.
pub(super) fn ingest_audio_file(
    audio_path: &Path,
    chunk_secs: u64,
    target_sample_rate: u32,
    max_duration_secs: Option<u64>,
    record: &mut MeetingRecord,
    session: &SessionLock,
) -> anyhow::Result<Option<SplitFeed>> {
    let chunks_dir = session.chunks_dir()?;
    ensure_private_dir(&chunks_dir)?;

    if is_wav_file(audio_path) {
        let path_owned = audio_path.to_path_buf();
        let (tx, rx) = mpsc::unbounded_channel();
        let done = tokio::task::spawn_blocking(move || {
            split_wav_file_into_chunks(
                &path_owned,
                chunk_secs,
                target_sample_rate,
                max_duration_secs,
                |ec| {
                    let wav_name = format!("chunk_{:04}.wav", ec.index);
                    write_private_file_atomic(&chunks_dir.join(&wav_name), &ec.wav_bytes, true)
                        .map_err(|e| AudioError::EncodeError(e.to_string()))?;
                    let is_silent = (ec.end_secs - ec.start_secs) * 1000.0
                        < (MIN_SPEECH_DURATION_MS as f64)
                        || ec.peak_rms < MIN_SPEECH_PEAK_RMS;
                    // Gone only once the meeting stopped listening; the chunk is on disk anyway.
                    let _ = tx.send(MeetingChunkRecord {
                        index: ec.index,
                        start_secs: ec.start_secs,
                        end_secs: ec.end_secs,
                        audio_filename: Some(wav_name),
                        status: if is_silent {
                            ChunkStatus::Silent
                        } else {
                            ChunkStatus::Pending
                        },
                        transcript: None,
                        error: None,
                        segments: Vec::new(),
                    });
                    Ok(())
                },
            )
        });
        return Ok(Some(SplitFeed { chunks: rx, done }));
    }

    // Non-WAV audio formats (mp3, m4a, ogg, flac): preserve file & transcribe directly in one call.
    let (bytes, filename) = load_audio_file(audio_path)?;
    let saved_name = format!("chunk_0000_{}", sanitize_filename(&filename));
    write_private_file_atomic(&chunks_dir.join(&saved_name), &bytes, true)?;
    record.chunks.push(MeetingChunkRecord {
        index: 0,
        start_secs: 0.0,
        end_secs: 0.0,
        audio_filename: Some(saved_name),
        status: ChunkStatus::Pending,
        transcript: None,
        error: None,
        segments: Vec::new(),
    });
    session.save(record)?;
    Ok(None)
}

impl SplitFeed {
    /// A feed driven by a test instead of the WAV splitter.
    #[cfg(test)]
    pub(super) fn new_for_tests(
        chunks: mpsc::UnboundedReceiver<MeetingChunkRecord>,
        done: tokio::task::JoinHandle<Result<f64, AudioError>>,
    ) -> Self {
        Self { chunks, done }
    }

    /// The next chunk, or `None` once the splitter is done.
    async fn next(feed: &mut Option<Self>) -> Option<MeetingChunkRecord> {
        match feed {
            Some(feed) => feed.chunks.recv().await,
            None => std::future::pending().await,
        }
    }

    /// Every chunk still to come, and the file's length unless splitting failed.
    async fn finish(mut self, record: &mut MeetingRecord) -> Result<f64, AudioError> {
        while let Some(chunk) = self.chunks.recv().await {
            record.chunks.push(chunk);
        }
        self.done
            .await
            .map_err(|err| AudioError::EncodeError(format!("the WAV splitter stopped: {err}")))?
    }
}

fn sanitize_filename(raw: &str) -> String {
    let base = Path::new(raw)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("audio.wav");
    let cleaned: String = base
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .collect();
    if cleaned.is_empty() {
        "audio.wav".to_string()
    } else {
        cleaned
    }
}

/// Rebuild any missing chunk records by scanning `chunks/chunk_*` on disk (crash recovery).
pub(super) fn rebuild_orphan_chunks_if_needed(
    session: &SessionLock,
    record: &mut MeetingRecord,
) -> anyhow::Result<()> {
    let chunks_dir = session.chunks_dir()?;
    let entries = match fs::read_dir(&chunks_dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err.into()),
    };
    let existing: std::collections::HashSet<String> = record
        .chunks
        .iter()
        .filter_map(|c| c.audio_filename.clone())
        .collect();
    let mut files: Vec<String> = entries
        .flatten()
        .filter_map(|e| {
            let p = e.path();
            if fs::symlink_metadata(&p)
                .map(|m| m.file_type().is_symlink() || !m.is_file())
                .unwrap_or(true)
            {
                return None;
            }
            let name = p.file_name()?.to_str()?.to_string();
            (is_safe_single_component(&name)
                && name.starts_with("chunk_")
                && !existing.contains(&name))
            .then_some(name)
        })
        .collect();
    if files.is_empty() {
        return Ok(());
    }
    files.sort();
    let mut next_idx = record.chunks.iter().map(|c| c.index + 1).max().unwrap_or(0);
    for fname in files {
        let parsed_idx = fname
            .strip_prefix("chunk_")
            .and_then(|s| s.split('.').next())
            .and_then(|num| num.parse::<usize>().ok());
        let idx = match parsed_idx {
            Some(n) if !record.chunks.iter().any(|c| c.index == n) => n,
            _ => {
                let n = next_idx;
                next_idx += 1;
                n
            }
        };
        record.chunks.push(MeetingChunkRecord {
            index: idx,
            start_secs: 0.0,
            end_secs: 0.0,
            audio_filename: Some(fname),
            status: ChunkStatus::Pending,
            transcript: None,
            error: None,
            segments: Vec::new(),
        });
    }
    record.chunks.sort_by_key(|c| c.index);
    session.save(record)
}

/// Transcribe all `Pending` and `Failed` chunks in `record`, up to `asr.parallel` at a time (see
/// [`super::asr_queue`]). Returns `Ok(true)` if cancelled mid-way by user keypress, `Ok(false)`
/// when finished.
pub(super) async fn transcribe_pending_or_failed_chunks(
    renderer: &mut InlineRenderer,
    asr: ChunkAsr<'_>,
    session: &SessionLock,
    record: &mut MeetingRecord,
    ctx: &ResolvedContext,
    ui: UiContext,
) -> anyhow::Result<bool> {
    transcribe_chunks(renderer, asr, session, record, ctx, ui, None).await
}

/// [`transcribe_pending_or_failed_chunks`] while `feed` may still add the chunks of a file being
/// split. Chunks are saved in `session.json` before they are sent. On a key press the requests in
/// flight stop, the splitter still writes every chunk, and the session is saved for
/// `meeting reprocess`. If splitting fails, the requests stop and its error is returned.
pub(super) async fn transcribe_chunks(
    renderer: &mut InlineRenderer,
    asr: ChunkAsr<'_>,
    session: &SessionLock,
    record: &mut MeetingRecord,
    ctx: &ResolvedContext,
    ui: UiContext,
    mut feed: Option<SplitFeed>,
) -> anyhow::Result<bool> {
    let needs_work = record
        .chunks
        .iter()
        .any(|c| matches!(c.status, ChunkStatus::Pending | ChunkStatus::Failed));
    if !needs_work && feed.is_none() {
        return Ok(false);
    }

    let mut runner = ChunkRunner::new(asr, session.chunks_dir()?, &ctx.vocabulary);
    let started = Instant::now();
    let mut tick = 0usize;
    let mut interval = tokio::time::interval(Duration::from_millis(80));
    interval.tick().await;
    let mut redraw = true;

    loop {
        runner.send_ready(&mut record.chunks, &record.attendees, feed.is_some());
        if feed.is_none() && !runner.busy() {
            return Ok(false);
        }
        if redraw {
            let done_count = record
                .chunks
                .iter()
                .filter(|c| matches!(c.status, ChunkStatus::Transcribed | ChunkStatus::Silent))
                .count();
            let frame = render_meeting_transcribing_frame(
                Progress {
                    tick,
                    model: asr.client.model(),
                    elapsed: started.elapsed(),
                },
                done_count,
                record.chunks.len(),
                meeting_input(record),
                ctx.badge_label().as_deref(),
                RenderEnv::current(ui),
            );
            let _ = renderer.render(&frame);
        }
        redraw = true;

        tokio::select! {
            chunk = SplitFeed::next(&mut feed) => {
                match chunk {
                    Some(chunk) => {
                        record.chunks.push(chunk);
                        // Take whatever else is written already, then save once.
                        while let Some(more) = feed.as_mut().and_then(|f| f.chunks.try_recv().ok()) {
                            record.chunks.push(more);
                        }
                    }
                    None => {
                        let split = match feed.take() {
                            Some(feed) => feed.finish(record).await,
                            None => continue,
                        };
                        match split {
                            Ok(secs) => record.duration_secs = Some(secs),
                            Err(err) => {
                                runner.abort();
                                record.transcript = assemble_chunks_transcript(&record.chunks);
                                session.save(record)?;
                                return Err(err.into());
                            }
                        }
                    }
                }
                record.updated_at = Utc::now();
                session.save(record)?;
            }
            reply = runner.next_reply(), if runner.busy() => {
                runner.apply(&mut record.chunks, reply);
                record.transcript = assemble_chunks_transcript(&record.chunks);
                record.updated_at = Utc::now();
                session.save(record)?;
            }
            _ = interval.tick() => {
                if poll_cancel_key(ui) {
                    runner.abort();
                    if let Some(feed) = feed.take()
                        && let Ok(secs) = feed.finish(record).await
                    {
                        record.duration_secs = Some(secs);
                    }
                    record.transcript = assemble_chunks_transcript(&record.chunks);
                    record.updated_at = Utc::now();
                    session.save(record)?;
                    return Ok(true);
                }
                redraw = ui.animations;
                if redraw {
                    tick = tick.wrapping_add(1);
                }
            }
        }
    }
}

pub(super) fn finalize_chunks_and_cleanup(
    session: &SessionLock,
    record: &mut MeetingRecord,
    keep_audio: bool,
) -> anyhow::Result<()> {
    record.transcript = assemble_chunks_transcript(&record.chunks);
    let chunks_dir = session.chunks_dir()?;
    let (mut retryable, mut missing) = (0, 0);
    for chunk in &mut record.chunks {
        if matches!(chunk.status, ChunkStatus::Failed | ChunkStatus::Pending) {
            chunk.status = ChunkStatus::Failed;
            if chunk.audio_filename.as_deref().is_some_and(|name| {
                is_safe_single_component(name)
                    && fs::symlink_metadata(chunks_dir.join(name)).is_ok_and(|meta| meta.is_file())
            }) {
                retryable += 1;
            } else {
                missing += 1;
            }
        }
    }
    record.updated_at = Utc::now();
    if missing + retryable > 0 {
        record.status = MeetingStatus::PartialAsrError;
        if missing > 0 {
            record.add_warning(format!(
                "{} cannot be recovered because no recording is available",
                count_noun(missing, "audio chunk", "audio chunks")
            ));
        }
        if retryable > 0 {
            let (chunks, remain) = if retryable == 1 {
                ("audio chunk", "remains")
            } else {
                ("audio chunks", "remain")
            };
            record.add_warning(format!(
                "{retryable} {chunks} failed transcription and {remain} on disk. Run `taskvoice meeting reprocess {}` to retry",
                record.id
            ));
        }
        session.save(record)?;
        if record.transcript.trim().is_empty() {
            let reason = record
                .chunks
                .iter()
                .find_map(|c| c.error.as_deref())
                .unwrap_or("ASR failed");
            bail!(
                "transcription failed for meeting `{}` ({reason}). {}",
                record.id,
                record.warning.as_deref().unwrap_or_default()
            );
        }
        return Ok(());
    }

    record.status = MeetingStatus::Transcribed;
    // The durable transcript must exist before its source can be removed.
    session.save(record)?;
    if record.transcript.trim().is_empty() {
        bail!("nothing heard (all recorded audio chunks were silent)");
    }

    if keep_audio || record.keep_audio.unwrap_or(true) {
        return Ok(());
    }
    let mut retained = 0;
    for chunk in &mut record.chunks {
        let Some(name) = chunk.audio_filename.as_deref() else {
            continue;
        };
        let path = chunks_dir.join(name);
        let removed = is_safe_single_component(name)
            && match fs::symlink_metadata(&path) {
                Ok(meta) if meta.is_file() => fs::remove_file(&path).is_ok(),
                Err(err) if err.kind() == io::ErrorKind::NotFound => true,
                _ => false,
            };
        if removed {
            chunk.audio_filename = None;
        } else {
            // Keep the association so an orphan scan cannot transcribe it a second time.
            retained += 1;
        }
    }
    if retained > 0 {
        record.add_warning(format!(
            "Could not remove {}. Check the session audio directory",
            count_noun(retained, "audio chunk", "audio chunks")
        ));
    } else {
        let _ = fs::remove_dir(&chunks_dir);
    }
    session.save(record)
}
