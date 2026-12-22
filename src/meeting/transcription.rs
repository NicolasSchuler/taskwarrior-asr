//! File ingestion, interrupted recording recovery and audio cleanup.

use super::presentation::render_meeting_transcribing_frame;
use super::store::{SessionLock, is_safe_single_component};
use super::{
    ChunkStatus, MeetingChunkRecord, MeetingRecord, MeetingStatus, assemble_chunks_transcript,
};
use crate::asr::AsrClient;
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

/// Make the audio durable before the first provider call.
pub(super) async fn ingest_audio_file(
    audio_path: &Path,
    chunk_secs: u64,
    target_sample_rate: u32,
    max_duration_secs: Option<u64>,
    record: &mut MeetingRecord,
    session: &SessionLock,
) -> anyhow::Result<()> {
    let chunks_dir = session.chunks_dir()?;
    ensure_private_dir(&chunks_dir)?;

    if is_wav_file(audio_path) {
        // Stream the WAV from disk one chunk at a time, so memory does not grow with its length.
        let path_owned = audio_path.to_path_buf();
        let chunks_dir_bg = chunks_dir.clone();
        let (chunk_records, total_secs) = tokio::task::spawn_blocking(move || {
            let mut created = Vec::new();
            let secs = split_wav_file_into_chunks(
                &path_owned,
                chunk_secs,
                target_sample_rate,
                max_duration_secs,
                |ec| {
                    let wav_name = format!("chunk_{:04}.wav", ec.index);
                    write_private_file_atomic(&chunks_dir_bg.join(&wav_name), &ec.wav_bytes, true)
                        .map_err(|e| crate::audio::AudioError::EncodeError(e.to_string()))?;
                    let is_silent = (ec.end_secs - ec.start_secs) * 1000.0
                        < (MIN_SPEECH_DURATION_MS as f64)
                        || ec.peak_rms < MIN_SPEECH_PEAK_RMS;
                    created.push(MeetingChunkRecord {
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
                    });
                    Ok(())
                },
            )?;
            Ok::<_, crate::audio::AudioError>((created, secs))
        })
        .await??;

        record.duration_secs = Some(total_secs);
        record.chunks = chunk_records;
        return session.save(record);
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
    });
    session.save(record)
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
        });
    }
    record.chunks.sort_by_key(|c| c.index);
    session.save(record)
}

/// Transcribe all `Pending` and `Failed` chunks in `record` sequentially with prompt continuity.
/// Returns `Ok(true)` if cancelled mid-way by user keypress, `Ok(false)` when finished.
pub(super) async fn transcribe_pending_or_failed_chunks(
    renderer: &mut InlineRenderer,
    asr: &AsrClient,
    session: &SessionLock,
    record: &mut MeetingRecord,
    ctx: &ResolvedContext,
    ui: UiContext,
) -> anyhow::Result<bool> {
    let total_chunks = record.chunks.len();
    if total_chunks == 0 {
        return Ok(false);
    }

    let needs_work = record
        .chunks
        .iter()
        .any(|c| matches!(c.status, ChunkStatus::Pending | ChunkStatus::Failed));
    if !needs_work {
        return Ok(false);
    }

    let chunks_dir = session.chunks_dir()?;
    let started = Instant::now();
    let mut tick = 0usize;
    let mut previous_tail: Option<String> = None;

    for idx in 0..total_chunks {
        if record.chunks[idx].status == ChunkStatus::Transcribed {
            previous_tail = record.chunks[idx].transcript.clone();
            continue;
        }
        if record.chunks[idx].status == ChunkStatus::Silent {
            continue;
        }

        let Some(wav_name) = record.chunks[idx].audio_filename.clone() else {
            record.chunks[idx].status = ChunkStatus::Failed;
            continue;
        };
        if !is_safe_single_component(&wav_name) {
            record.chunks[idx].status = ChunkStatus::Failed;
            record.chunks[idx].error = Some("invalid chunk filename".to_string());
            continue;
        }
        let wav_path = chunks_dir.join(&wav_name);
        if fs::symlink_metadata(&wav_path)
            .map(|m| !m.is_file())
            .unwrap_or(false)
        {
            record.chunks[idx].status = ChunkStatus::Failed;
            record.chunks[idx].error = Some("refusing symlinked or invalid chunk file".to_string());
            continue;
        }
        let Ok(bytes) = fs::read(&wav_path) else {
            record.chunks[idx].status = ChunkStatus::Failed;
            record.chunks[idx].error = Some(format!("missing audio chunk {}", wav_path.display()));
            continue;
        };

        let prompt = AsrClient::format_meeting_prompt(
            &ctx.vocabulary,
            &record.attendees,
            previous_tail.as_deref(),
        );

        let done_count = record
            .chunks
            .iter()
            .filter(|c| matches!(c.status, ChunkStatus::Transcribed | ChunkStatus::Silent))
            .count();

        let initial = render_meeting_transcribing_frame(
            Progress {
                tick,
                model: asr.model(),
                elapsed: started.elapsed(),
            },
            done_count,
            total_chunks,
            ctx.badge_label().as_deref(),
            RenderEnv::current(ui),
        );
        let _ = renderer.render(&initial);

        let mut fut = Box::pin(asr.transcribe_with_prompt(bytes, &wav_name, prompt.as_deref()));
        let mut interval = tokio::time::interval(Duration::from_millis(80));
        interval.tick().await;

        let res = loop {
            tokio::select! {
                r = &mut fut => break r,
                _ = interval.tick() => {
                    if poll_cancel_key(ui) {
                        record.transcript = assemble_chunks_transcript(&record.chunks);
                        record.updated_at = Utc::now();
                        session.save(record)?;
                        return Ok(true);
                    }
                    if ui.animations {
                        tick = tick.wrapping_add(1);
                        let frame = render_meeting_transcribing_frame(Progress { tick, model: asr.model(), elapsed: started.elapsed() }, done_count, total_chunks, ctx.badge_label().as_deref(), RenderEnv::current(ui));
                        let _ = renderer.render(&frame);
                    }
                }
            }
        };

        match res {
            Ok(text) => {
                previous_tail = Some(text.clone());
                record.chunks[idx].status = ChunkStatus::Transcribed;
                record.chunks[idx].transcript = Some(text);
                record.chunks[idx].error = None;
            }
            Err(err) => {
                record.chunks[idx].status = ChunkStatus::Failed;
                record.chunks[idx].error = Some(err.to_string());
            }
        }
        record.transcript = assemble_chunks_transcript(&record.chunks);
        record.updated_at = Utc::now();
        session.save(record)?;
    }

    Ok(false)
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
