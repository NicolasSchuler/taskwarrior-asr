//! Live microphone controls and independent disk-spooling and transcription workers.

use anyhow::Context;
use chrono::Utc;
use crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

use super::presentation::{MeetingRecordingStatus, render_meeting_recording_frame};
use super::store::SessionLock;
use super::{
    ChunkStatus, MeetingChunkRecord, MeetingRecord, assemble_chunks_transcript,
    format_human_duration, format_offset_ts,
};
use crate::asr::AsrClient;
use crate::audio::speech::{MIN_SPEECH_DURATION_MS, MIN_SPEECH_PEAK_RMS};
use crate::audio::{ChunkReceiver, ChunkedAudioCapture, ChunkedCaptureSummary, RawAudioChunk};
use crate::context::ResolvedContext;
use crate::llm::MeetingBookmark;
use crate::shutdown::termination_requested;
use crate::state::{ensure_private_dir, write_private_file_atomic};
use crate::tty;
use crate::ui::input::{DiscardKey, LastCancelKey, answer_discard_question};
use crate::ui::renderer::InlineRenderer;
use crate::ui::views::{RenderEnv, responsive_waveform_width};
use crate::ui::waveform::WaveformMeter;
use crate::ui::{UiContext, usable_size};

#[derive(Debug, Default, Clone)]
pub(crate) struct LiveProgress {
    pub(crate) chunks_saved: usize,
    pub(crate) chunks_transcribed: usize,
    pub(crate) chunks_silent: usize,
    pub(crate) chunks_failed: usize,
    pub(crate) in_flight: bool,
    pub(crate) word_count: usize,
    pub(crate) last_snippet: Option<String>,
    pub(crate) last_error: Option<String>,
    pub(crate) total_asr_ms: u64,
}

/// Handle to the live meeting pipeline behind the audio callback:
/// - Disk spooler, a closure on Tokio's blocking thread pool (`spawn_blocking`): encodes each
///   chunk, writes its WAV and records it in `session.json` right away, hands the emptied sample
///   buffer back to the audio callback, and queues the chunk's index and file name for ASR. The
///   ASR queue is unbounded and holds no audio, so the spooler never waits on transcription
///   however slow it is.
/// - Live ASR, an async Tokio task: reads each queued WAV back from disk and transcribes it while
///   recording continues. Chunks it does not reach stay `Pending` on disk, for the
///   post-recording pass or `meeting reprocess`.
///
/// Both update `shared_record` and save it after each chunk.
pub(crate) struct LivePipelineHandles {
    pub(crate) shared_record: Arc<Mutex<MeetingRecord>>,
    pub(crate) progress: Arc<Mutex<LiveProgress>>,
    pub(crate) skip_asr: Arc<AtomicBool>,
    pub(crate) spool_handle: tokio::task::JoinHandle<anyhow::Result<()>>,
    pub(crate) asr_handle: tokio::task::JoinHandle<anyhow::Result<()>>,
}

impl LivePipelineHandles {
    /// Cancel live transcription and wait for every disk write before the
    /// caller returns an error or removes a discarded session.
    pub(super) async fn stop(self) -> anyhow::Result<()> {
        self.skip_asr.store(true, Ordering::Relaxed);
        self.asr_handle.abort();
        let _ = self.asr_handle.await;
        self.spool_handle.await?
    }

    /// Flush audio first. Cancelling during transcription leaves the saved
    /// chunks pending for reprocess. Both workers must exit before we return.
    pub(super) async fn finish(
        self,
        session: &SessionLock,
        capture: ChunkedCaptureSummary,
        bookmarks: Vec<MeetingBookmark>,
        max_duration_secs: u64,
        mut cancel_or_render: impl FnMut(LiveProgress) -> bool,
    ) -> anyhow::Result<(MeetingRecord, bool)> {
        let spool_result = self.spool_handle.await;
        let warnings = live_capture_warnings(&capture, max_duration_secs);
        let save_result = (|| -> anyhow::Result<()> {
            let mut record = self
                .shared_record
                .lock()
                .ok()
                .context("meeting worker lost its session")?;
            record.duration_secs = Some(capture.active_secs);
            record.bookmarks = bookmarks;
            if !warnings.is_empty() {
                record.progress.recording_warning = Some(warnings.join(". "));
                record.warning = record.progress.recording_warning.clone();
            }
            record.updated_at = Utc::now();
            session.save(&record)
        })();

        let mut interval = tokio::time::interval(Duration::from_millis(80));
        interval.tick().await;
        let mut asr = self.asr_handle;
        let cancelled = loop {
            tokio::select! {
                result = &mut asr => { result??; break false; },
                _ = interval.tick() => {
                    let progress = self.progress.lock().map(|g| g.clone()).unwrap_or_default();
                    if cancel_or_render(progress) {
                        self.skip_asr.store(true, Ordering::Relaxed);
                        asr.abort();
                        match asr.await {
                            Err(err) if err.is_cancelled() => {}
                            result => result??,
                        }
                        break true;
                    }
                }
            }
        };
        spool_result
            .context("meeting disk worker failed")?
            .context(
                "meeting storage failed. Some audio may be missing. Check the session directory",
            )?;
        save_result?;
        let mut record = self
            .shared_record
            .lock()
            .ok()
            .context("meeting worker lost its session")?
            .clone();
        record.transcript = assemble_chunks_transcript(&record.chunks);
        record.updated_at = Utc::now();
        session.save(&record)?;
        Ok((record, cancelled))
    }
}

/// Spawn the disk spooler and live ASR task over a chunked capture's receiver. With
/// `live_transcribe` off, chunks are only written and stay `Pending`.
pub(crate) fn spawn_live_chunk_pipeline(
    chunks: ChunkReceiver,
    asr: AsrClient,
    session: SessionLock,
    initial_record: MeetingRecord,
    vocabulary: Vec<String>,
    live_transcribe: bool,
) -> LivePipelineHandles {
    let progress = Arc::new(Mutex::new(LiveProgress::default()));
    let skip_asr = Arc::new(AtomicBool::new(false));

    let shared_record = Arc::new(Mutex::new(initial_record));
    // `(chunk index, WAV file name)` of each chunk written to disk and waiting for live ASR.
    let (asr_tx, asr_rx) = mpsc::unbounded_channel::<(usize, String)>();

    let spool_handle = spawn_spooler(
        chunks,
        session.clone(),
        Arc::clone(&shared_record),
        Arc::clone(&progress),
        asr_tx,
        live_transcribe,
    );
    let asr_handle = spawn_live_asr(
        LiveAsr {
            asr,
            session,
            record: Arc::clone(&shared_record),
            progress: Arc::clone(&progress),
            skip: Arc::clone(&skip_asr),
            vocabulary,
        },
        asr_rx,
    );

    LivePipelineHandles {
        shared_record,
        progress,
        skip_asr,
        spool_handle,
        asr_handle,
    }
}

/// The disk spooler, on Tokio's blocking thread pool; it never waits on ASR. Each chunk is
/// recorded in `session.json`, then queued on `asr_tx` when it holds sound and
/// `live_transcribe` is on.
fn spawn_spooler(
    mut chunks: ChunkReceiver,
    spool_session: SessionLock,
    rec_spool: Arc<Mutex<MeetingRecord>>,
    prog_spool: Arc<Mutex<LiveProgress>>,
    asr_tx: mpsc::UnboundedSender<(usize, String)>,
    live_transcribe: bool,
) -> tokio::task::JoinHandle<anyhow::Result<()>> {
    tokio::task::spawn_blocking(move || {
        let chunks_dir = spool_session.chunks_dir()?;
        ensure_private_dir(&chunks_dir)?;
        while let Some(raw_chunk) = chunks.blocking_recv() {
            let idx = raw_chunk.index;
            spool_session.chunks_dir()?;
            let (chunk_rec, queue_for_asr) =
                spool_chunk(raw_chunk, &chunks, &chunks_dir, &prog_spool);

            let asr_job = queue_for_asr
                .then(|| chunk_rec.audio_filename.clone())
                .flatten();

            // Record the chunk in session.json before it is queued for ASR, so it survives a
            // crash or cancel during transcription.
            {
                let mut rec = rec_spool
                    .lock()
                    .ok()
                    .context("meeting spooler lost its session")?;
                rec.chunks.push(chunk_rec);
                rec.updated_at = Utc::now();
                spool_session
                    .save(&rec)
                    .context("could not save the chunk index")?;
            }

            if live_transcribe && let Some(wav_name) = asr_job {
                // The ASR worker is gone only after a cancel; the chunk is on disk either way.
                let _ = asr_tx.send((idx, wav_name));
            }
        }
        Ok(())
    })
}

/// Encode one recorded chunk, hand its sample buffer back to the capture, and write its WAV:
/// the chunk's record, and whether it holds sound to transcribe.
fn spool_chunk(
    raw_chunk: RawAudioChunk,
    chunks: &ChunkReceiver,
    chunks_dir: &Path,
    prog_spool: &Mutex<LiveProgress>,
) -> (MeetingChunkRecord, bool) {
    let idx = raw_chunk.index;
    let start_secs = raw_chunk.start_secs;
    let end_secs = raw_chunk.end_secs;
    let peak_rms = raw_chunk.peak_rms;
    let wav_name = format!("chunk_{idx:04}.wav");

    let encoded_res = raw_chunk.encode_wav();
    chunks.recycle(raw_chunk.mono_samples);
    match encoded_res {
        Ok(encoded) => {
            match write_private_file_atomic(&chunks_dir.join(&wav_name), &encoded.wav_bytes, true) {
                Ok(()) => {
                    if let Ok(mut p) = prog_spool.lock() {
                        p.chunks_saved += 1;
                    }
                    let is_silent = encoded.duration
                        < Duration::from_millis(MIN_SPEECH_DURATION_MS)
                        || peak_rms < MIN_SPEECH_PEAK_RMS;
                    if is_silent {
                        if let Ok(mut p) = prog_spool.lock() {
                            p.chunks_silent += 1;
                        }
                        (
                            MeetingChunkRecord {
                                index: idx,
                                start_secs,
                                end_secs,
                                audio_filename: Some(wav_name),
                                status: ChunkStatus::Silent,
                                transcript: None,
                                error: None,
                            },
                            false,
                        )
                    } else {
                        (
                            MeetingChunkRecord {
                                index: idx,
                                start_secs,
                                end_secs,
                                audio_filename: Some(wav_name.clone()),
                                status: ChunkStatus::Pending,
                                transcript: None,
                                error: None,
                            },
                            true,
                        )
                    }
                }
                Err(e) => {
                    let msg = format!("failed writing audio chunk: {e}");
                    if let Ok(mut p) = prog_spool.lock() {
                        p.chunks_failed += 1;
                        p.last_error = Some(msg.clone());
                    }
                    (
                        MeetingChunkRecord {
                            index: idx,
                            start_secs,
                            end_secs,
                            audio_filename: None,
                            status: ChunkStatus::Failed,
                            transcript: None,
                            error: Some(msg),
                        },
                        false,
                    )
                }
            }
        }
        Err(e) => {
            let msg = format!("failed encoding audio chunk: {e}");
            if let Ok(mut p) = prog_spool.lock() {
                p.chunks_failed += 1;
                p.last_error = Some(msg.clone());
            }
            (
                MeetingChunkRecord {
                    index: idx,
                    start_secs,
                    end_secs,
                    audio_filename: None,
                    status: ChunkStatus::Failed,
                    transcript: None,
                    error: Some(msg),
                },
                false,
            )
        }
    }
}

/// What the live ASR task works with.
struct LiveAsr {
    asr: AsrClient,
    session: SessionLock,
    record: Arc<Mutex<MeetingRecord>>,
    progress: Arc<Mutex<LiveProgress>>,
    skip: Arc<AtomicBool>,
    vocabulary: Vec<String>,
}

/// The live ASR task: transcribes each queued chunk and updates its record in place.
fn spawn_live_asr(
    live: LiveAsr,
    mut asr_rx: mpsc::UnboundedReceiver<(usize, String)>,
) -> tokio::task::JoinHandle<anyhow::Result<()>> {
    let LiveAsr {
        asr,
        session,
        record: rec_asr,
        progress: prog_asr,
        skip: skip_flag,
        vocabulary,
    } = live;
    tokio::spawn(async move {
        let mut previous_tail: Option<String> = None;
        while let Some((idx, wav_name)) = asr_rx.recv().await {
            if skip_flag.load(Ordering::Relaxed) {
                // Leave remaining queued chunks durable as `Pending` on disk for `reprocess`.
                continue;
            }
            let attendees = rec_asr
                .lock()
                .map(|r| r.attendees.clone())
                .unwrap_or_default();
            if let Ok(mut p) = prog_asr.lock() {
                p.in_flight = true;
            }
            let prompt =
                AsrClient::format_meeting_prompt(&vocabulary, &attendees, previous_tail.as_deref());
            let t0 = Instant::now();
            let path = session.chunks_dir()?.join(&wav_name);
            let audio = fs::symlink_metadata(&path).and_then(|meta| {
                if !meta.is_file() {
                    return Err(std::io::Error::other(
                        "refusing symlinked or invalid chunk file",
                    ));
                }
                fs::read(&path)
            });
            let res = match audio {
                Ok(wav_bytes) => asr
                    .transcribe_with_prompt(wav_bytes, &wav_name, prompt.as_deref())
                    .await
                    .map_err(|err| err.to_string()),
                Err(err) => Err(format!("could not read audio chunk {wav_name}: {err}")),
            };
            let elapsed_ms = t0.elapsed().as_millis() as u64;

            match res {
                Ok(text) => {
                    previous_tail = Some(text.clone());
                    let words = text.split_whitespace().count();
                    let snippet = last_chars(&text, 72);
                    if let Ok(mut p) = prog_asr.lock() {
                        p.in_flight = false;
                        p.chunks_transcribed += 1;
                        p.word_count += words;
                        p.last_snippet = Some(snippet);
                        p.last_error = None;
                        p.total_asr_ms = p.total_asr_ms.saturating_add(elapsed_ms);
                    }
                    {
                        let mut rec = rec_asr
                            .lock()
                            .ok()
                            .context("meeting ASR lost its session")?;
                        if let Some(slot) = rec.chunks.iter_mut().find(|c| c.index == idx) {
                            slot.status = ChunkStatus::Transcribed;
                            slot.transcript = Some(text);
                            slot.error = None;
                        }
                        rec.transcript = assemble_chunks_transcript(&rec.chunks);
                        rec.updated_at = Utc::now();
                        session.save(&rec)?;
                    }
                }
                Err(msg) => {
                    if let Ok(mut p) = prog_asr.lock() {
                        p.in_flight = false;
                        p.chunks_failed += 1;
                        p.last_error = Some(msg.clone());
                        p.total_asr_ms = p.total_asr_ms.saturating_add(elapsed_ms);
                    }
                    {
                        let mut rec = rec_asr
                            .lock()
                            .ok()
                            .context("meeting ASR lost its session")?;
                        if let Some(slot) = rec.chunks.iter_mut().find(|c| c.index == idx) {
                            slot.status = ChunkStatus::Failed;
                            slot.error = Some(msg);
                        }
                        rec.updated_at = Utc::now();
                        session.save(&rec)?;
                    }
                }
            }
        }
        Ok(())
    })
}

fn last_chars(text: &str, max: usize) -> String {
    let cleaned = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let chars: Vec<char> = cleaned.chars().collect();
    if chars.len() <= max {
        cleaned
    } else {
        format!("…{}", chars[chars.len() - max..].iter().collect::<String>())
    }
}

pub(super) enum LiveRecordingResult {
    Finished {
        capture: ChunkedCaptureSummary,
        bookmarks: Vec<MeetingBookmark>,
    },
    Discarded,
}

/// Whether a meeting recording must end without the user asking: a termination signal, the length
/// cap, or a microphone that stopped working.
fn meeting_capture_must_stop(capture: &ChunkedAudioCapture) -> bool {
    termination_requested()
        || capture.is_limit_hit()
        || capture.microphone_lost()
        || capture.buffer_limit_hit()
}

/// Warnings about how a live meeting recording went, for the meeting record.
pub(super) fn live_capture_warnings(
    capture: &ChunkedCaptureSummary,
    max_duration_secs: u64,
) -> Vec<String> {
    let mut warns = Vec::new();
    if capture.truncated_by_limit {
        warns.push(format!(
            "recording stopped at {max_duration_secs}s meeting safety limit"
        ));
    }
    match (&capture.stream_error, capture.microphone_lost) {
        (Some(se), true) => warns.push(format!(
            "recording stopped early because the microphone stopped working ({se}); the {} recorded until then were kept",
            format_human_duration(capture.active_secs)
        )),
        (Some(se), false) => warns.push(format!("mic warning: {se}")),
        (None, _) => {}
    }
    if capture.buffer_limit_hit {
        warns.push("recording stopped early because the disk writer could not keep up".into());
    }
    if capture.lost_secs > 0.0 {
        warns.push(format!(
            "{:.1}s of audio could not be saved because the chunk writer had stopped",
            capture.lost_secs
        ));
    } else if capture.handoff_overrun && !capture.buffer_limit_hit {
        warns.push(
            "writing audio chunks to disk fell behind during the recording; the audio was held in memory until it caught up, and none was lost".to_string(),
        );
    }
    warns
}

/// Esc or Ctrl-C, the keys that ask before discarding a meeting recording, other than a release.
pub(super) fn is_meeting_cancel_key(key: &KeyEvent) -> bool {
    key.kind != KeyEventKind::Release
        && matches!(
            (key.code, key.modifiers),
            (KeyCode::Esc, _) | (KeyCode::Char('c'), KeyModifiers::CONTROL)
        )
}

/// What a key press does while the "Discard this meeting recording? \[y\] yes" question shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ConfirmDiscardKey {
    /// `y`: discard the recording.
    Discard,
    /// Enter: finish and save, as without the question.
    Finish,
    /// `n`, or a separate Esc / Ctrl-C press: close the question and keep recording.
    Keep,
    /// Anything else, including the cancel key that opened the question still held down: the
    /// question stays open and nothing happens.
    Ignore,
}

/// Decide a key press while the discard question shows, following
/// [`answer_discard_question`] with Esc and Ctrl-C as the cancel keys
/// (`since_previous_cancel_key` is the time since the previous one); Enter finishes and saves.
pub(super) fn confirm_discard_key(
    key: &KeyEvent,
    since_previous_cancel_key: Option<Duration>,
) -> ConfirmDiscardKey {
    if key.code == KeyCode::Enter && key.kind == KeyEventKind::Press {
        return ConfirmDiscardKey::Finish;
    }
    match answer_discard_question(key, is_meeting_cancel_key(key), since_previous_cancel_key) {
        DiscardKey::Discard => ConfirmDiscardKey::Discard,
        DiscardKey::Keep => ConfirmDiscardKey::Keep,
        DiscardKey::Ask | DiscardKey::Ignore | DiscardKey::Other => ConfirmDiscardKey::Ignore,
    }
}

/// What the live recording screen shows besides the waveform: the repository badge, the
/// meeting title, and the live transcription progress when `live_transcribe` is on.
pub(super) struct LiveScreen<'a> {
    pub(super) ctx: &'a ResolvedContext,
    pub(super) title: &'a str,
    pub(super) live_transcribe: bool,
    pub(super) progress: &'a Arc<Mutex<LiveProgress>>,
}

pub(super) fn run_live_meeting_recording_loop(
    renderer: &mut InlineRenderer,
    capture: ChunkedAudioCapture,
    level_rx: &mut mpsc::UnboundedReceiver<crate::audio::AudioLevel>,
    screen: LiveScreen<'_>,
    ui: UiContext,
) -> anyhow::Result<LiveRecordingResult> {
    if !ui.is_tty {
        return record_without_terminal(capture, level_rx);
    }

    let mut live = LiveRecording::new(&screen, ui);
    loop {
        if meeting_capture_must_stop(&capture) {
            return Ok(LiveRecordingResult::Finished {
                capture: capture.stop(),
                bookmarks: live.bookmarks,
            });
        }

        while let Ok(level) = level_rx.try_recv() {
            live.meter.push(level.rms, level.paused);
        }
        live.render(renderer, &capture, &screen, ui)?;

        if tty::poll_event(Duration::from_millis(33))? {
            let key = match tty::read_event()? {
                Event::Key(key) => key,
                Event::Resize(cols, rows) => {
                    live.meter
                        .set_width(responsive_waveform_width(usable_size(cols, rows).0));
                    live.rendered_static = false;
                    continue;
                }
                _ => continue,
            };
            match live.on_key(&key, &capture) {
                KeyOutcome::Continue => {}
                KeyOutcome::Finish => {
                    return Ok(LiveRecordingResult::Finished {
                        capture: capture.stop(),
                        bookmarks: live.bookmarks,
                    });
                }
                KeyOutcome::Discard => {
                    capture.cancel();
                    return Ok(LiveRecordingResult::Discarded);
                }
            }
        }
    }
}

/// Without a terminal: record until Enter on stdin, a stop signal or the end of the recording.
fn record_without_terminal(
    capture: ChunkedAudioCapture,
    level_rx: &mut mpsc::UnboundedReceiver<crate::audio::AudioLevel>,
) -> anyhow::Result<LiveRecordingResult> {
    let bookmarks: Vec<MeetingBookmark> = Vec::new();
    eprintln!("Recording meeting… press Enter to finish or send SIGTERM/Ctrl+C.");
    level_rx.close();
    while !meeting_capture_must_stop(&capture) {
        if crate::ui::input::poll_prompt_line()? {
            let _ = crate::ui::input::read_prompt_line()?;
            break;
        }
    }
    let capture = capture.stop();
    if capture.microphone_lost {
        eprintln!("Recording stopped because the microphone stopped working.");
    }
    Ok(LiveRecordingResult::Finished { capture, bookmarks })
}

/// What a key press asks of the live recording.
enum KeyOutcome {
    Continue,
    /// Stop and save the recording.
    Finish,
    /// Throw the recording away.
    Discard,
}

/// The live recording screen's state between frames: the waveform, the clock without pauses,
/// bookmarks, the bookmark note being typed, the discard question and the last flash message.
struct LiveRecording {
    meter: WaveformMeter,
    repo_badge: Option<String>,
    started_at: Instant,
    paused_duration: Duration,
    pause_started: Option<Instant>,
    bookmarks: Vec<MeetingBookmark>,
    // `(offset_secs, draft_text)`: the offset is taken when note entry opens, not when it ends.
    bookmark_input: Option<(f64, String)>,
    confirm_discard: bool,
    last_cancel_key: LastCancelKey,
    status_flash: Option<(String, Instant)>,
    rendered_static: bool,
}

impl LiveRecording {
    fn new(screen: &LiveScreen<'_>, ui: UiContext) -> Self {
        let wave_width = responsive_waveform_width(ui.current_width());
        Self {
            meter: WaveformMeter::new(wave_width),
            repo_badge: screen.ctx.badge_label(),
            started_at: Instant::now(),
            paused_duration: Duration::ZERO,
            pause_started: None,
            bookmarks: Vec::new(),
            bookmark_input: None,
            confirm_discard: false,
            last_cancel_key: LastCancelKey::default(),
            status_flash: None,
            rendered_static: false,
        }
    }

    /// Recorded time so far, without pauses.
    fn active_elapsed(&self) -> Duration {
        let Self {
            started_at,
            paused_duration,
            pause_started,
            ..
        } = *self;
        if let Some(ps) = pause_started {
            ps.saturating_duration_since(started_at)
                .saturating_sub(paused_duration)
        } else {
            started_at.elapsed().saturating_sub(paused_duration)
        }
    }

    /// Draw the next frame (every tick with animations, else only after a change).
    fn render(
        &mut self,
        renderer: &mut InlineRenderer,
        capture: &ChunkedAudioCapture,
        screen: &LiveScreen<'_>,
        ui: UiContext,
    ) -> anyhow::Result<()> {
        let paused = capture.is_paused();
        let active_elapsed = self.active_elapsed();

        if let Some((_, ts)) = &self.status_flash
            && ts.elapsed() > Duration::from_secs(4)
        {
            self.status_flash = None;
        }

        let stream_warn = capture.stream_error();
        let p = screen
            .progress
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default();

        if ui.animations || !self.rendered_static {
            let status_view = MeetingRecordingStatus {
                title: screen.title,
                elapsed: active_elapsed,
                paused,
                live_transcribe: screen.live_transcribe,
                chunks_saved: p.chunks_saved,
                chunks_transcribed: p.chunks_transcribed,
                chunks_failed: p.chunks_failed,
                in_flight: p.in_flight,
                word_count: p.word_count,
                bookmark_count: self.bookmarks.len(),
                last_snippet: p.last_snippet.as_deref(),
                last_error: p.last_error.as_deref(),
                stream_warning: stream_warn.as_deref(),
                disk_writer_behind: capture.handoff_overrun(),
                bookmark_input: self.bookmark_input.as_ref().map(|(_, s)| s.as_str()),
                confirm_discard: self.confirm_discard,
                flash_message: self.status_flash.as_ref().map(|(m, _)| m.as_str()),
            };
            let frame = render_meeting_recording_frame(
                &self.meter,
                &status_view,
                self.repo_badge.as_deref(),
                RenderEnv::current(ui),
            );
            renderer.render(&frame)?;
            self.rendered_static = true;
        }
        Ok(())
    }

    /// Act on one key: bookmark note entry first, then the discard question, then the controls.
    fn on_key(&mut self, key: &KeyEvent, capture: &ChunkedAudioCapture) -> KeyOutcome {
        let since_previous_cancel_key = self
            .last_cancel_key
            .since_previous(is_meeting_cancel_key(key), Instant::now());
        // Bookmark note entry; recording continues meanwhile.
        if self.bookmark_input.is_some() {
            self.on_bookmark_key(key);
            return KeyOutcome::Continue;
        }

        // Controls and discarding act on presses only. Most terminals report a held key's
        // auto-repeats as presses too; the confirmation below tells those apart by timing.
        if key.kind != KeyEventKind::Press {
            return KeyOutcome::Continue;
        }

        // Recordings of 10 s or more need a second, separate Esc / Ctrl-C to discard.
        if self.confirm_discard {
            match confirm_discard_key(key, since_previous_cancel_key) {
                ConfirmDiscardKey::Discard => {
                    return KeyOutcome::Discard;
                }
                ConfirmDiscardKey::Finish => {
                    return KeyOutcome::Finish;
                }
                ConfirmDiscardKey::Ignore => {}
                ConfirmDiscardKey::Keep => {
                    self.confirm_discard = false;
                    self.rendered_static = false;
                }
            }
            return KeyOutcome::Continue;
        }

        let active_elapsed = self.active_elapsed();
        match (key.code, key.modifiers) {
            (KeyCode::Enter, _) => {
                return KeyOutcome::Finish;
            }
            (KeyCode::Char(' '), _) => {
                let now_paused = capture.toggle_pause();
                self.rendered_static = false;
                if now_paused {
                    self.pause_started = Some(Instant::now());
                } else if let Some(ps) = self.pause_started.take() {
                    self.paused_duration += ps.elapsed();
                }
            }
            (KeyCode::Char('m'), KeyModifiers::NONE) => {
                let offset = active_elapsed.as_secs_f64();
                self.bookmarks.push(MeetingBookmark {
                    offset_secs: offset,
                    note: None,
                });
                self.status_flash = Some((
                    format!("★ Bookmarked {}", format_offset_ts(offset)),
                    Instant::now(),
                ));
                self.rendered_static = false;
            }
            (KeyCode::Char('M'), _) | (KeyCode::Char('b'), _) | (KeyCode::Char('B'), _) => {
                self.bookmark_input = Some((active_elapsed.as_secs_f64(), String::new()));
                self.rendered_static = false;
            }
            (KeyCode::Esc, _) | (KeyCode::Char('c'), KeyModifiers::CONTROL) => {
                if active_elapsed < Duration::from_secs(10) {
                    return KeyOutcome::Discard;
                }
                self.confirm_discard = true;
                self.rendered_static = false;
            }
            _ => {}
        }
        KeyOutcome::Continue
    }

    /// A key while a bookmark note is typed: Enter saves it, Esc or Ctrl-C drops it.
    fn on_bookmark_key(&mut self, key: &KeyEvent) {
        let Some((captured_offset, ref mut draft)) = self.bookmark_input else {
            return;
        };
        if !matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat) {
            return;
        }
        match (key.code, key.modifiers) {
            (KeyCode::Enter, _) if key.kind == KeyEventKind::Press => {
                let note = draft.trim().to_string();
                self.bookmarks.push(MeetingBookmark {
                    offset_secs: captured_offset,
                    note: (!note.is_empty()).then_some(note.clone()),
                });
                let ts = format_offset_ts(captured_offset);
                let label = if note.is_empty() {
                    format!("★ Bookmarked {ts}")
                } else {
                    format!("★ Bookmarked {ts}: {note}")
                };
                self.status_flash = Some((label, Instant::now()));
                self.bookmark_input = None;
                self.rendered_static = false;
            }
            (KeyCode::Esc, _) | (KeyCode::Char('c'), KeyModifiers::CONTROL) => {
                self.bookmark_input = None;
                self.rendered_static = false;
            }
            (KeyCode::Backspace, _) => {
                draft.pop();
                self.rendered_static = false;
            }
            (KeyCode::Char(c), mods)
                if !mods.contains(KeyModifiers::CONTROL)
                    && !mods.contains(KeyModifiers::ALT)
                    && draft.chars().count() < 120 =>
            {
                draft.push(c);
                self.rendered_static = false;
            }
            _ => {}
        }
    }
}
