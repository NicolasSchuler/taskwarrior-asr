//! Microphone capture, resampling, and WAV encoding, decoding and chunking.
//!
//! Two capture modes share the same device selection and sample conversion:
//! - [`AudioCapture`] keeps the whole recording in memory, for single captures (interactive
//!   and hotkey); `max_duration` bounds its memory.
//! - [`ChunkedAudioCapture`] is for meetings: it cuts the stream into silence-aligned chunks and
//!   hands each to a consumer (the meeting spooler) through a bounded channel, so memory stays
//!   bounded however long the meeting runs.
//!
//! All audio leaves this module as mono 16-bit PCM WAV at the configured target rate (16 kHz
//! when unset, never below [`MIN_AUDIO_SAMPLE_RATE`]). Both captures report levels over an
//! unbounded channel; a dropped receiver is fine. The chunked capture's callback never blocks:
//! it skips a block when its state is locked and never waits for the consumer. This module
//! writes no files and makes no network requests.

use std::f64::consts::PI;
use std::fs;
use std::io::{Cursor, Read};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{I24, Sample, SampleFormat, Stream};
use hound::{SampleFormat as HoundSampleFormat, WavReader, WavSpec, WavWriter};
use thiserror::Error;
use tokio::sync::mpsc;

use crate::config::MIN_AUDIO_SAMPLE_RATE;

pub(crate) mod speech;

/// Why recording, reading or converting audio failed.
#[derive(Debug, Error)]
pub enum AudioError {
    /// No device was configured and the system has no default input device.
    #[error("no audio input device (microphone) found")]
    NoInputDevice,

    /// The configured device name matched no device exactly (case-insensitively) and not
    /// exactly one device by substring.
    #[error("audio input device `{name}` not found (available: {available})")]
    DeviceNotFound { name: String, available: String },

    /// The device's input configuration could not be read or uses an unsupported sample format;
    /// also a WAV file longer than the meeting's `max_duration_secs`.
    #[error("failed to query microphone configuration: {0}")]
    ConfigError(String),

    /// The input stream could not be built or started, or it reported an error and nothing was
    /// captured.
    #[error("failed to open audio input stream: {0}")]
    StreamError(String),

    /// Encoding or decoding a WAV failed (including an unreadable WAV file), or the capture
    /// buffer's lock was poisoned.
    #[error("failed to encode WAV audio: {0}")]
    EncodeError(String),

    /// An audio file given on the command line could not be read.
    #[error("failed to read audio file {path}: {source}")]
    ReadFile {
        path: String,
        #[source]
        source: std::io::Error,
    },

    /// The recording, file or WAV holds no samples, and no stream error explains why.
    #[error("no audio samples were captured")]
    EmptyCapture,

    /// The device disappeared (see [`is_fatal_stream_error`]) before a single sample arrived.
    #[error("the microphone stopped working before any audio was recorded: {0}")]
    MicrophoneLost(String),
}

/// Whether an error reported by a running input stream means the microphone is gone, so that
/// nothing more will be recorded and the recording should end with what it has.
///
/// `cpal` names the two fatal cases: the device disappeared (`DeviceNotAvailable`, e.g. a headset
/// was unplugged) or the stream must be rebuilt (`StreamInvalidated`). An overrun is a glitch the
/// stream recovers from. Backend-specific errors carry only a description, so for those the text
/// decides (ALSA reports an unplugged USB microphone as `ENODEV: No such device`).
pub fn is_fatal_stream_error(err: &cpal::StreamError) -> bool {
    match err {
        cpal::StreamError::DeviceNotAvailable | cpal::StreamError::StreamInvalidated => true,
        cpal::StreamError::BufferUnderrun => false,
        cpal::StreamError::BackendSpecific { err } => {
            let lower = err.description.to_ascii_lowercase();
            [
                "no such device",
                "no longer available",
                "disconnected",
                "unplugged",
                "device not found",
                "invalidated",
            ]
            .iter()
            .any(|needle| lower.contains(needle))
        }
    }
}

/// Highest plausible input sample rate (768 kHz studio DXD PCM). Rejecting bogus header rates
/// prevents tiny malformed WAV files from allocating gigabytes for a sinc filter LUT.
const MAX_INPUT_SAMPLE_RATE: u32 = 768_000;

/// Errors reported by a running input stream: the message to show, and whether any of them meant
/// the microphone is gone (see [`is_fatal_stream_error`]).
#[derive(Default)]
struct StreamErrorState {
    message: Mutex<Option<String>>,
    microphone_lost: AtomicBool,
}

impl StreamErrorState {
    /// Called from `cpal`'s error callback. Once the microphone is lost, later non-fatal errors do
    /// not replace the message that explains why.
    fn record(&self, err: &cpal::StreamError) {
        let fatal = is_fatal_stream_error(err);
        if !fatal && self.microphone_lost.load(Ordering::Acquire) {
            return;
        }
        if let Ok(mut guard) = self.message.lock() {
            *guard = Some(err.to_string());
        }
        if fatal {
            self.microphone_lost.store(true, Ordering::Release);
        }
    }

    fn message(&self) -> Option<String> {
        self.message.lock().ok().and_then(|g| g.clone())
    }

    fn microphone_lost(&self) -> bool {
        self.microphone_lost.load(Ordering::Acquire)
    }
}

#[derive(Debug, Clone, Copy)]
pub struct AudioLevel {
    /// Root-mean-square amplitude in [0.0, 1.0].
    pub rms: f32,
    /// Peak amplitude in [0.0, 1.0].
    pub peak: f32,
    pub paused: bool,
    pub elapsed: Duration,
}

#[derive(Debug, Clone)]
pub struct AudioCaptureResult {
    pub wav_bytes: Vec<u8>,
    pub duration: Duration,
    pub sample_rate: u32,
    pub peak_rms: f32,
    pub first_audio_ms: Option<u64>,
    pub stream_error: Option<String>,
    /// The microphone stopped working, ending the recording early (see [`is_fatal_stream_error`]).
    pub microphone_lost: bool,
    pub truncated_by_limit: bool,
}

/// Raw buffered mono PCM returned immediately when stopping the mic, so resampling and
/// WAV encoding can run off the UI thread (`spawn_blocking`) after rendering `Transcribing`.
pub struct RawCapturedAudio {
    pub mono_samples: Vec<f32>,
    pub source_sample_rate: u32,
    pub target_sample_rate: u32,
    pub peak_rms: f32,
    pub first_audio_ms: Option<u64>,
    pub stream_error: Option<String>,
    /// The microphone stopped working during the recording (see [`is_fatal_stream_error`]), so
    /// the recording ended early with what was captured until then.
    pub microphone_lost: bool,
    pub truncated_by_limit: bool,
}

impl RawCapturedAudio {
    pub fn into_wav_result(self) -> Result<AudioCaptureResult, AudioError> {
        if self.mono_samples.is_empty() {
            if let Some(msg) = self.stream_error {
                if self.microphone_lost {
                    return Err(AudioError::MicrophoneLost(msg));
                }
                return Err(AudioError::StreamError(msg));
            }
            return Err(AudioError::EmptyCapture);
        }

        let resampled = resample_for_wav(
            &self.mono_samples,
            self.source_sample_rate,
            self.target_sample_rate,
        )?;
        let duration =
            Duration::from_secs_f64((resampled.len() as f64) / (self.target_sample_rate as f64));
        let wav_bytes = encode_mono_wav_i16(&resampled, self.target_sample_rate)?;

        Ok(AudioCaptureResult {
            wav_bytes,
            duration,
            sample_rate: self.target_sample_rate,
            peak_rms: self.peak_rms,
            first_audio_ms: self.first_audio_ms,
            stream_error: self.stream_error,
            microphone_lost: self.microphone_lost,
            truncated_by_limit: self.truncated_by_limit,
        })
    }
}

/// Raw mono PCM chunk emitted periodically during long meeting recordings.
#[derive(Debug, Clone)]
pub struct RawAudioChunk {
    pub index: usize,
    pub start_secs: f64,
    pub end_secs: f64,
    pub mono_samples: Vec<f32>,
    pub source_sample_rate: u32,
    pub target_sample_rate: u32,
    pub peak_rms: f32,
}

impl RawAudioChunk {
    /// Resample and encode the chunk as a mono WAV, leaving `mono_samples` in place so its buffer
    /// can be handed back with [`ChunkReceiver::recycle`].
    pub fn encode_wav(&self) -> Result<AudioCaptureResult, AudioError> {
        if self.mono_samples.is_empty() {
            return Err(AudioError::EmptyCapture);
        }
        let resampled = resample_for_wav(
            &self.mono_samples,
            self.source_sample_rate,
            self.target_sample_rate,
        )?;
        let duration =
            Duration::from_secs_f64((resampled.len() as f64) / (self.target_sample_rate as f64));
        let wav_bytes = encode_mono_wav_i16(&resampled, self.target_sample_rate)?;
        Ok(AudioCaptureResult {
            wav_bytes,
            duration,
            sample_rate: self.target_sample_rate,
            peak_rms: self.peak_rms,
            first_audio_ms: None,
            stream_error: None,
            microphone_lost: false,
            truncated_by_limit: false,
        })
    }
}

/// Mono 16-bit WAV chunk at the target sample rate, produced by splitting a long WAV file.
#[derive(Debug, Clone)]
pub struct EncodedAudioChunk {
    pub index: usize,
    pub start_secs: f64,
    pub end_secs: f64,
    pub peak_rms: f32,
    pub wav_bytes: Vec<u8>,
}

/// Maximum queue depth. Large chunks use fewer slots to stay within the PCM budget.
const CHUNK_HANDOFF_SLOTS: usize = 16;

/// At most 512 MiB of live mono f32 samples across the active buffer, queued chunks and
/// the chunk being written by the spooler. Encoding and transcription have separate buffers.
const MAX_OUTSTANDING_SAMPLES: usize = 512 * 1024 * 1024 / size_of::<f32>();

struct ChunkLimits {
    soft: usize,
    hard: usize,
    handoff_slots: usize,
}

impl ChunkLimits {
    fn new(rate: u32, output_rate: u32, chunk_secs: u64) -> Self {
        // A temporary stall may double any chunk. Leave space for at least two such
        // chunks in the queue, one in the spooler and one being filled, even at high rates.
        let rate = u64::from(rate.max(1));
        // Upsampling also needs a bounded working buffer in the spooler.
        let cap =
            ((MAX_OUTSTANDING_SAMPLES / 8) as u64 * rate / rate.max(u64::from(output_rate))).max(1);
        let samples = |seconds: u64| rate.saturating_mul(seconds).min(cap) as usize;
        let seconds = chunk_secs.max(15);
        let hard = samples(seconds.saturating_add(15));
        let handoff_slots = CHUNK_HANDOFF_SLOTS.min(MAX_OUTSTANDING_SAMPLES / (2 * hard) - 2);
        Self {
            soft: samples(seconds),
            hard,
            handoff_slots,
        }
    }
}

/// Emptied chunk buffers the spooler can hand back to the audio callback for reuse. Two cover the
/// steady state (one being filled while the previous one is written); more would only keep
/// memory allocated.
const SPENT_BUFFER_SLOTS: usize = 2;

/// Receiving side of a chunked capture: completed chunks in order, and the way back for their
/// emptied sample buffers so the audio callback reuses their capacity instead of allocating.
pub struct ChunkReceiver {
    chunks: mpsc::Receiver<RawAudioChunk>,
    spent_buffers: std::sync::mpsc::SyncSender<Vec<f32>>,
    max_recycled_capacity: Option<usize>,
}

impl ChunkReceiver {
    /// Wait for the next completed chunk; `None` once the capture has stopped and every chunk
    /// has been received.
    pub fn blocking_recv(&mut self) -> Option<RawAudioChunk> {
        self.chunks.blocking_recv()
    }

    /// Hand an emptied sample buffer back to the audio callback. When the callback already has
    /// enough spare buffers, or the capture is gone, the buffer is freed here, off the audio thread.
    pub fn recycle(&self, mut buffer: Vec<f32>) {
        buffer.clear();
        if let Some(cap) = self.max_recycled_capacity
            && buffer.capacity() > cap
        {
            buffer.shrink_to(cap);
        }
        let _ = self.spent_buffers.try_send(buffer);
    }
}

/// The two paths between the audio callback and the spooler: the chunk sender (callback side),
/// the spooler's [`ChunkReceiver`], and the receiving end for spent buffers (callback side).
#[cfg(test)]
pub(crate) fn chunk_channel(
    slots: usize,
) -> (
    mpsc::Sender<RawAudioChunk>,
    ChunkReceiver,
    std::sync::mpsc::Receiver<Vec<f32>>,
) {
    chunk_channel_with_capacity(slots, None)
}

pub(crate) fn chunk_channel_with_capacity(
    slots: usize,
    max_recycled_capacity: Option<usize>,
) -> (
    mpsc::Sender<RawAudioChunk>,
    ChunkReceiver,
    std::sync::mpsc::Receiver<Vec<f32>>,
) {
    let (chunk_tx, chunks) = mpsc::channel(slots);
    let (spent_tx, spent_rx) = std::sync::mpsc::sync_channel(SPENT_BUFFER_SLOTS);
    (
        chunk_tx,
        ChunkReceiver {
            chunks,
            spent_buffers: spent_tx,
            max_recycled_capacity,
        },
        spent_rx,
    )
}

/// What the audio callback reports about handing chunks to the spooler. Atomics, so the
/// recording view reads them without contending for the callback's lock.
#[derive(Default)]
struct HandoffStatus {
    /// A completed chunk found the spooler's queue full at least once; its samples stayed in the
    /// active buffer and went out with a later chunk.
    overrun: AtomicBool,
    /// Recording stopped before it could exceed the buffer budget, or the spooler exited.
    buffer_limit_hit: AtomicBool,
    /// Let the recording view inspect progress without locking out an audio callback.
    recorded_samples: AtomicU64,
    /// Samples discarded because the spooler was gone, so nothing could ever have written them.
    lost_samples: AtomicU64,
}

/// What a chunked capture recorded, returned by [`ChunkedAudioCapture::stop`].
#[derive(Debug, Clone, Default)]
pub struct ChunkedCaptureSummary {
    pub active_secs: f64,
    pub truncated_by_limit: bool,
    pub stream_error: Option<String>,
    /// The microphone stopped working (see [`is_fatal_stream_error`]), ending the recording early.
    pub microphone_lost: bool,
    /// The spooler fell behind at least once; audio was held in memory until it caught up.
    pub handoff_overrun: bool,
    /// Recording stopped early because the disk spooler could not accept more audio.
    pub buffer_limit_hit: bool,
    /// Seconds of audio that could not be handed to the spooler at all.
    pub lost_secs: f64,
}

/// Bounded-memory streaming microphone capture for long meetings.
///
/// A chunk is handed over once it is at least `chunk_secs` (minimum 15) long and the input has
/// been quiet for 0.35 s, or at `chunk_secs + 15` s, subject to the live PCM budget.
/// A temporary disk stall may extend a chunk up to twice that length. An [`AudioLevel`] is sent for
/// every 1/30 s of input frames (at most one per callback).
pub struct ChunkedAudioCapture {
    stream: Option<Stream>,
    state: Arc<Mutex<ChunkIngestState>>,
    paused: Arc<AtomicBool>,
    limit_hit: Arc<AtomicBool>,
    handoff: Arc<HandoffStatus>,
    stream_errors: Arc<StreamErrorState>,
    chunk_tx: Option<mpsc::Sender<RawAudioChunk>>,
    source_sample_rate: u32,
    target_sample_rate: u32,
    pub device_name: String,
}

struct ChunkIngestState {
    /// Samples of the chunk being recorded. Handing it over swaps in a spent buffer.
    buffer: Vec<f32>,
    /// Emptied buffers handed back by the spooler ([`ChunkReceiver::recycle`]).
    spent_buffers: std::sync::mpsc::Receiver<Vec<f32>>,
    chunk_index: usize,
    chunk_start_samples: u64,
    total_active_samples: u64,
    chunk_peak_rms: f32,
    quiet_run_frames: usize,
    accum_sum_sq: f64,
    accum_peak: f32,
    accum_frames: usize,
}

impl ChunkedAudioCapture {
    pub fn start(
        preferred_device: Option<&str>,
        target_sample_rate: u32,
        chunk_secs: u64,
        max_duration: Option<Duration>,
    ) -> Result<(Self, mpsc::UnboundedReceiver<AudioLevel>, ChunkReceiver), AudioError> {
        let host = cpal::default_host();
        let (device, device_name) = select_input_device(&host, preferred_device)?;

        let default_cfg = device
            .default_input_config()
            .map_err(|e| AudioError::ConfigError(e.to_string()))?;
        let sample_format = default_cfg.sample_format();
        let channels = default_cfg.channels() as usize;
        let source_sample_rate = default_cfg.sample_rate();
        let stream_config: cpal::StreamConfig = default_cfg.into();

        let (mut capture, callback, level_rx, chunks) = Self::without_stream(
            device_name,
            channels,
            source_sample_rate,
            target_sample_rate,
            chunk_secs,
            max_duration,
        );

        let stream = start_input_stream(
            &device,
            &stream_config,
            sample_format,
            Arc::clone(&capture.stream_errors),
            callback,
        )?;
        capture.stream = Some(stream);

        Ok((capture, level_rx, chunks))
    }

    /// The capture's state, channels and audio callback without an audio device: [`Self::start`]
    /// attaches the callback to a `cpal` input stream, tests feed it samples directly.
    pub(crate) fn without_stream(
        device_name: String,
        channels: usize,
        source_sample_rate: u32,
        target_sample_rate: u32,
        chunk_secs: u64,
        max_duration: Option<Duration>,
    ) -> (
        Self,
        ChunkCallback,
        mpsc::UnboundedReceiver<AudioLevel>,
        ChunkReceiver,
    ) {
        let effective_target_sr = if target_sample_rate == 0 {
            16_000
        } else {
            target_sample_rate.max(MIN_AUDIO_SAMPLE_RATE)
        };
        let limits = ChunkLimits::new(source_sample_rate, effective_target_sr, chunk_secs);
        let quiet_trigger_frames = ((source_sample_rate as f32) * 0.35).max(1.0) as usize;
        let max_total_samples = max_duration
            .map(|d| (source_sample_rate as u64).saturating_mul(d.as_secs().max(1)))
            .unwrap_or(u64::MAX);
        let buffer_capacity = limits.hard;

        // Only stop() may use the last slot. It moves the active buffer there without
        // waiting for a stalled writer to take another chunk.
        let (chunk_tx, chunks, spent_rx) =
            chunk_channel_with_capacity(limits.handoff_slots + 1, Some(buffer_capacity));
        // Allocate the active buffer and one spare up front, so the first hand-over reuses
        // capacity before the spooler has returned any buffer.
        chunks.recycle(Vec::with_capacity(buffer_capacity));
        let state = Arc::new(Mutex::new(ChunkIngestState {
            buffer: Vec::with_capacity(buffer_capacity),
            spent_buffers: spent_rx,
            chunk_index: 0,
            chunk_start_samples: 0,
            total_active_samples: 0,
            chunk_peak_rms: 0.0,
            quiet_run_frames: 0,
            accum_sum_sq: 0.0,
            accum_peak: 0.0,
            accum_frames: 0,
        }));
        let paused = Arc::new(AtomicBool::new(false));
        let limit_hit = Arc::new(AtomicBool::new(false));
        let handoff = Arc::new(HandoffStatus::default());
        let (level_tx, level_rx) = mpsc::unbounded_channel();

        let callback = ChunkCallback {
            params: ChunkCallbackParams {
                channels,
                source_sample_rate,
                target_sample_rate: effective_target_sr,
                soft_chunk_samples: limits.soft,
                hard_chunk_samples: limits.hard,
                buffer_capacity,
                quiet_trigger_frames,
                max_total_samples,
                emit_interval_frames: ((source_sample_rate as f32) / 30.0).max(1.0) as usize,
                started_at: Instant::now(),
            },
            state: Arc::clone(&state),
            paused: Arc::clone(&paused),
            limit_hit: Arc::clone(&limit_hit),
            handoff: Arc::clone(&handoff),
            level_tx,
            chunk_tx: chunk_tx.clone(),
        };
        let capture = Self {
            stream: None,
            state,
            paused,
            limit_hit,
            handoff,
            stream_errors: Arc::new(StreamErrorState::default()),
            chunk_tx: Some(chunk_tx),
            source_sample_rate,
            target_sample_rate: effective_target_sr,
            device_name,
        };
        (capture, callback, level_rx, chunks)
    }

    pub fn toggle_pause(&self) -> bool {
        let prev = self.paused.fetch_xor(true, Ordering::Relaxed);
        !prev
    }

    pub fn is_paused(&self) -> bool {
        self.paused.load(Ordering::Relaxed)
    }

    pub fn is_limit_hit(&self) -> bool {
        self.limit_hit.load(Ordering::Relaxed)
    }

    pub fn stream_error(&self) -> Option<String> {
        self.stream_errors.message()
    }

    /// The microphone stopped working; nothing more will be recorded.
    pub fn microphone_lost(&self) -> bool {
        self.stream_errors.microphone_lost()
    }

    /// The spooler fell behind at least once and audio is (or was) held in memory for it.
    pub fn handoff_overrun(&self) -> bool {
        self.handoff.overrun.load(Ordering::Relaxed)
    }

    /// No more input is accepted. Call [`Self::stop`] to flush the retained prefix.
    pub fn buffer_limit_hit(&self) -> bool {
        self.handoff.buffer_limit_hit.load(Ordering::Relaxed)
    }

    /// Report `err` as `cpal`'s error callback would.
    #[cfg(test)]
    pub(crate) fn report_stream_error_for_tests(&self, err: cpal::StreamError) {
        self.stream_errors.record(&err);
    }

    pub fn active_recorded_secs(&self) -> f64 {
        let samples = self.handoff.recorded_samples.load(Ordering::Relaxed);
        (samples as f64) / (self.source_sample_rate.max(1) as f64)
    }

    /// Stop recording, hand the remaining samples to the spooler as the last chunk, and close the
    /// chunk channel. The last slot is reserved so stopping never waits for disk space.
    pub fn stop(mut self) -> ChunkedCaptureSummary {
        self.stream.take();
        let sr = self.source_sample_rate.max(1) as f64;
        let mut active_secs = 0.0;
        let mut last_chunk = None;
        if let Ok(mut st) = self.state.lock() {
            active_secs = (st.total_active_samples as f64) / sr;
            if !st.buffer.is_empty() {
                last_chunk = Some(RawAudioChunk {
                    index: st.chunk_index,
                    start_secs: (st.chunk_start_samples as f64) / sr,
                    end_secs: (st.total_active_samples as f64) / sr,
                    mono_samples: std::mem::take(&mut st.buffer),
                    source_sample_rate: self.source_sample_rate,
                    target_sample_rate: self.target_sample_rate,
                    peak_rms: st.chunk_peak_rms,
                });
                st.chunk_index += 1;
                st.chunk_start_samples = st.total_active_samples;
                st.chunk_peak_rms = 0.0;
            }
        }
        // Dropping the sender (after the last chunk) lets the spooler drain and exit.
        if let Some(tx) = self.chunk_tx.take()
            && let Some(chunk) = last_chunk
            && let Err(unsent) = tx.try_send(chunk)
        {
            self.handoff.lost_samples.fetch_add(
                unsent.into_inner().mono_samples.len() as u64,
                Ordering::Relaxed,
            );
        }
        ChunkedCaptureSummary {
            active_secs,
            truncated_by_limit: self.limit_hit.load(Ordering::Relaxed),
            stream_error: self.stream_errors.message(),
            microphone_lost: self.stream_errors.microphone_lost(),
            handoff_overrun: self.handoff.overrun.load(Ordering::Relaxed),
            buffer_limit_hit: self.buffer_limit_hit(),
            lost_secs: (self.handoff.lost_samples.load(Ordering::Relaxed) as f64) / sr,
        }
    }

    /// Cancel capture without emitting the remaining tail.
    pub fn cancel(mut self) {
        self.stream.take();
        self.chunk_tx.take();
    }
}

#[derive(Clone, Copy)]
struct ChunkCallbackParams {
    channels: usize,
    source_sample_rate: u32,
    target_sample_rate: u32,
    soft_chunk_samples: usize,
    hard_chunk_samples: usize,
    /// Capacity every active buffer starts with, so a chunk does not grow it inside the callback.
    buffer_capacity: usize,
    quiet_trigger_frames: usize,
    max_total_samples: u64,
    emit_interval_frames: usize,
    started_at: Instant,
}

/// Everything the audio callback of a [`ChunkedAudioCapture`] works with.
#[derive(Clone)]
pub(crate) struct ChunkCallback {
    params: ChunkCallbackParams,
    state: Arc<Mutex<ChunkIngestState>>,
    paused: Arc<AtomicBool>,
    limit_hit: Arc<AtomicBool>,
    handoff: Arc<HandoffStatus>,
    level_tx: mpsc::UnboundedSender<AudioLevel>,
    chunk_tx: mpsc::Sender<RawAudioChunk>,
}

impl ChunkCallback {
    /// Take one block of interleaved samples from the input stream.
    pub(crate) fn ingest<T: Copy>(&self, interleaved: &[T], to_f32: impl Fn(T) -> f32) {
        // A backend may deliver more than a chunk in a single callback. Process bounded
        // slices so a large input block cannot bypass the handoff limit.
        let block = self
            .params
            .hard_chunk_samples
            .saturating_mul(self.params.channels.max(1));
        for data in interleaved.chunks(block) {
            if self.chunk_tx.is_closed() {
                self.handoff.buffer_limit_hit.store(true, Ordering::Relaxed);
                return;
            }
            if self.handoff.buffer_limit_hit.load(Ordering::Relaxed) {
                return;
            }
            self.ingest_block(data, &to_f32);
        }
    }

    fn ingest_block<T: Copy>(&self, interleaved: &[T], to_f32: impl Fn(T) -> f32) {
        let params = &self.params;
        let ch = params.channels.max(1);
        let frames = interleaved.len() / ch;
        if frames == 0 {
            return;
        }

        let is_paused = self.paused.load(Ordering::Relaxed);
        let Ok(mut st) = self.state.try_lock() else {
            return;
        };

        let mut sum_sq = 0.0_f64;
        let mut peak = 0.0_f32;

        if !is_paused && !self.limit_hit.load(Ordering::Relaxed) {
            let remaining = usize::try_from(
                params
                    .max_total_samples
                    .saturating_sub(st.total_active_samples),
            )
            .unwrap_or(usize::MAX);
            let space = 2 * params.hard_chunk_samples - st.buffer.len();
            let to_take = frames.min(remaining).min(space);
            if to_take == remaining {
                self.limit_hit.store(true, Ordering::Relaxed);
            } else if to_take < frames {
                // We can only keep a prefix of this block. Finish at that point even if
                // the writer frees a slot during this callback to avoid a hidden gap.
                self.handoff.buffer_limit_hit.store(true, Ordering::Relaxed);
            }
            (sum_sq, peak) = append_mono(&mut st.buffer, interleaved, ch, to_take, to_f32);
            st.total_active_samples = st.total_active_samples.saturating_add(to_take as u64);
            self.handoff
                .recorded_samples
                .store(st.total_active_samples, Ordering::Relaxed);
        }

        st.accum_sum_sq += sum_sq;
        if peak > st.accum_peak {
            st.accum_peak = peak;
        }
        st.accum_frames += frames;

        if st.accum_frames >= params.emit_interval_frames {
            let rms = if is_paused || st.accum_frames == 0 {
                0.0
            } else {
                (st.accum_sum_sq / (st.accum_frames as f64)).sqrt() as f32
            };
            let chunk_peak = if is_paused { 0.0 } else { st.accum_peak };
            let interval_frames = st.accum_frames;
            st.accum_sum_sq = 0.0;
            st.accum_peak = 0.0;
            st.accum_frames = 0;

            if !is_paused {
                if rms > st.chunk_peak_rms {
                    st.chunk_peak_rms = rms;
                }
                if rms < 0.012 {
                    st.quiet_run_frames = st.quiet_run_frames.saturating_add(interval_frames);
                } else {
                    st.quiet_run_frames = 0;
                }
            }

            let _ = self.level_tx.send(AudioLevel {
                rms,
                peak: chunk_peak,
                paused: is_paused,
                elapsed: params.started_at.elapsed(),
            });
        }

        let should_flush = !st.buffer.is_empty()
            && (st.buffer.len() >= params.hard_chunk_samples
                || (st.buffer.len() >= params.soft_chunk_samples
                    && st.quiet_run_frames >= params.quiet_trigger_frames));

        if should_flush {
            self.hand_over_chunk(&mut st);
        }
    }

    /// Hand the active buffer to the spooler as a completed chunk and continue in a spent buffer.
    fn hand_over_chunk(&self, st: &mut ChunkIngestState) {
        let params = &self.params;
        let sr = params.source_sample_rate.max(1) as f64;
        // The callback is the sole producer until the stream is dropped by stop().
        let permit = if self.chunk_tx.capacity() <= 1 && !self.chunk_tx.is_closed() {
            Err(mpsc::error::TrySendError::Full(()))
        } else {
            self.chunk_tx.try_reserve()
        };
        match permit {
            Ok(permit) => {
                // Continue in a buffer the spooler handed back. Only when it has none to return
                // yet (it is still writing earlier chunks) is one allocated here, and then at full
                // capacity, so the new chunk does not grow it inside the callback.
                let mut next = st.spent_buffers.try_recv().unwrap_or_default();
                next.clear();
                next.reserve(params.buffer_capacity);
                let mono_samples = std::mem::replace(&mut st.buffer, next);
                permit.send(RawAudioChunk {
                    index: st.chunk_index,
                    start_secs: (st.chunk_start_samples as f64) / sr,
                    end_secs: (st.total_active_samples as f64) / sr,
                    mono_samples,
                    source_sample_rate: params.source_sample_rate,
                    target_sample_rate: params.target_sample_rate,
                    peak_rms: st.chunk_peak_rms,
                });
            }
            Err(mpsc::error::TrySendError::Full(())) => {
                self.handoff.overrun.store(true, Ordering::Relaxed);
                if st.buffer.len() == 2 * params.hard_chunk_samples {
                    self.handoff.buffer_limit_hit.store(true, Ordering::Relaxed);
                }
                return;
            }
            Err(mpsc::error::TrySendError::Closed(())) => {
                // Nothing will ever receive chunks again: count the samples instead of letting
                // the buffer grow for the rest of the recording.
                self.handoff
                    .lost_samples
                    .fetch_add(st.buffer.len() as u64, Ordering::Relaxed);
                self.handoff.buffer_limit_hit.store(true, Ordering::Relaxed);
                st.buffer.clear();
            }
        }
        st.chunk_index += 1;
        st.chunk_start_samples = st.total_active_samples;
        st.chunk_peak_rms = 0.0;
        st.quiet_run_frames = 0;
    }
}

/// Returns true iff `bytes` begins with a standard RIFF WAVE header.
pub fn is_wav_bytes(bytes: &[u8]) -> bool {
    bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WAVE"
}

/// Inspect the first 12 bytes of a file on disk to check if it is a RIFF WAVE file
/// without reading the entire file into memory.
pub fn is_wav_file(path: &Path) -> bool {
    let Ok(mut f) = fs::File::open(path) else {
        return false;
    };
    let mut header = [0u8; 12];
    f.read_exact(&mut header).is_ok() && is_wav_bytes(&header)
}

/// Stream-decode a WAV reader in bounded memory, downmix and resample each silence-aligned chunk
/// to `target_sample_rate` mono 16-bit WAV, and invoke `on_chunk` as each chunk completes.
pub fn stream_wav_into_chunks<R, F>(
    mut reader: WavReader<R>,
    target_chunk_secs: u64,
    target_sample_rate: u32,
    max_duration_secs: Option<u64>,
    mut on_chunk: F,
) -> Result<f64, AudioError>
where
    R: Read,
    F: FnMut(EncodedAudioChunk) -> Result<(), AudioError>,
{
    let spec = reader.spec();
    let channels = (spec.channels as usize).max(1);
    let src_rate = spec.sample_rate;
    if src_rate == 0 || src_rate > MAX_INPUT_SAMPLE_RATE {
        return Err(AudioError::EncodeError(format!(
            "WAV input sample rate ({src_rate} Hz) is outside the supported range"
        )));
    }
    let dst_rate = if target_sample_rate == 0 {
        16_000
    } else {
        target_sample_rate.max(MIN_AUDIO_SAMPLE_RATE)
    };

    if let Some(max_secs) = max_duration_secs.filter(|&s| s > 0) {
        let header_secs = (reader.duration() as f64) / (src_rate as f64);
        if header_secs > (max_secs as f64) + 1.0 {
            return Err(AudioError::ConfigError(format!(
                "WAV duration ({:.0}s) exceeds meeting max_duration_secs ({max_secs}s)",
                header_secs
            )));
        }
    }

    let limits = ChunkLimits::new(src_rate, dst_rate, target_chunk_secs);
    let src_soft_len = limits.soft;
    let src_flush_threshold = limits.hard;
    let src_window_len = src_flush_threshold - src_soft_len;
    let src_step = ((src_rate as usize) / 5).max(1);

    let mut mono_buf: Vec<f32> =
        Vec::with_capacity(src_flush_threshold.min(reader.duration() as usize));
    let mut total_src_frames: u64 = 0;
    let mut chunk_start_frame: u64 = 0;
    let mut chunk_index: usize = 0;

    let mut flush_chunk = |slice: &[f32], start_frame: u64, idx: usize| -> Result<(), AudioError> {
        let resampled = resample_for_wav(slice, src_rate, dst_rate)?;
        let peak_rms = slice_peak_rms(&resampled, ((dst_rate as usize) / 10).max(1));
        let wav_bytes = encode_mono_wav_i16(&resampled, dst_rate)?;
        let start_secs = (start_frame as f64) / (src_rate as f64);
        let end_secs = ((start_frame + slice.len() as u64) as f64) / (src_rate as f64);
        on_chunk(EncodedAudioChunk {
            index: idx,
            start_secs,
            end_secs,
            peak_rms,
            wav_bytes,
        })
    };

    let mut push_frame = |sample_mono: f32| -> Result<(), AudioError> {
        mono_buf.push(sample_mono);
        total_src_frames += 1;
        if mono_buf.len() >= src_flush_threshold {
            let search_start = src_soft_len.saturating_sub(src_window_len / 3);
            let search_end = mono_buf.len();
            let split = find_quietest_split(&mono_buf, search_start, search_end, src_step);
            flush_chunk(&mono_buf[..split], chunk_start_frame, chunk_index)?;
            chunk_start_frame += split as u64;
            chunk_index += 1;
            mono_buf.drain(..split);
        }
        Ok(())
    };

    match (spec.sample_format, spec.bits_per_sample) {
        (HoundSampleFormat::Float, _) => {
            let mut sum = 0.0_f32;
            let mut ch_i = 0usize;
            for sample in reader.samples::<f32>() {
                let s = sample.map_err(|e| {
                    AudioError::EncodeError(format!("failed decoding float WAV: {e}"))
                })?;
                sum += s;
                ch_i += 1;
                if ch_i == channels {
                    push_frame((sum / (channels as f32)).clamp(-1.0, 1.0))?;
                    sum = 0.0;
                    ch_i = 0;
                }
            }
        }
        (HoundSampleFormat::Int, bits) if bits <= 16 => {
            let scale = (1_i64 << bits.saturating_sub(1).max(1)) as f32;
            let mut sum = 0.0_f32;
            let mut ch_i = 0usize;
            for sample in reader.samples::<i16>() {
                let s = sample.map_err(|e| {
                    AudioError::EncodeError(format!("failed decoding int16 WAV: {e}"))
                })?;
                sum += ((s as f32) / scale).clamp(-1.0, 1.0);
                ch_i += 1;
                if ch_i == channels {
                    push_frame((sum / (channels as f32)).clamp(-1.0, 1.0))?;
                    sum = 0.0;
                    ch_i = 0;
                }
            }
        }
        (HoundSampleFormat::Int, bits) => {
            let scale = (1_i64 << bits.saturating_sub(1).clamp(1, 31)) as f32;
            let mut sum = 0.0_f32;
            let mut ch_i = 0usize;
            for sample in reader.samples::<i32>() {
                let s = sample.map_err(|e| {
                    AudioError::EncodeError(format!("failed decoding int32 WAV: {e}"))
                })?;
                sum += ((s as f32) / scale).clamp(-1.0, 1.0);
                ch_i += 1;
                if ch_i == channels {
                    push_frame((sum / (channels as f32)).clamp(-1.0, 1.0))?;
                    sum = 0.0;
                    ch_i = 0;
                }
            }
        }
    }

    if total_src_frames == 0 {
        return Err(AudioError::EmptyCapture);
    }

    if !mono_buf.is_empty() {
        flush_chunk(&mono_buf, chunk_start_frame, chunk_index)?;
    }

    Ok((total_src_frames as f64) / (src_rate as f64))
}

/// Stream-decode a WAV file directly from disk in bounded memory into silence-aligned chunks.
pub fn split_wav_file_into_chunks<F>(
    path: &Path,
    target_chunk_secs: u64,
    target_sample_rate: u32,
    max_duration_secs: Option<u64>,
    on_chunk: F,
) -> Result<f64, AudioError>
where
    F: FnMut(EncodedAudioChunk) -> Result<(), AudioError>,
{
    let reader = WavReader::open(path).map_err(|e| {
        AudioError::EncodeError(format!("invalid WAV file {}: {e}", path.display()))
    })?;
    stream_wav_into_chunks(
        reader,
        target_chunk_secs,
        target_sample_rate,
        max_duration_secs,
        on_chunk,
    )
}

/// Decode a WAV byte buffer, resample to `target_sample_rate` mono, and split into
/// silence-aligned chunks. With `c = max(target_chunk_secs, 15)`, each chunk but the last is cut
/// at the quietest point between `c - 5` and `c + 15` seconds, subject to the PCM buffer cap.
pub fn split_wav_bytes_into_chunks(
    wav_bytes: &[u8],
    target_chunk_secs: u64,
    target_sample_rate: u32,
) -> Result<(Vec<EncodedAudioChunk>, f64), AudioError> {
    let reader = WavReader::new(Cursor::new(wav_bytes))
        .map_err(|e| AudioError::EncodeError(format!("invalid WAV file: {e}")))?;
    let mut chunks = Vec::new();
    let total_secs = stream_wav_into_chunks(
        reader,
        target_chunk_secs,
        target_sample_rate,
        None,
        |chunk| {
            chunks.push(chunk);
            Ok(())
        },
    )?;
    Ok((chunks, total_secs))
}

fn find_quietest_split(
    samples: &[f32],
    search_start: usize,
    search_end: usize,
    win: usize,
) -> usize {
    let win = win.max(1);
    if search_end <= search_start + win {
        return search_end.min(samples.len());
    }
    let mut best_pos = search_start + (search_end - search_start) / 2;
    let mut best_energy = f64::INFINITY;
    let mut pos = search_start;
    let stride = (win / 2).max(1);
    while pos + win <= search_end {
        let energy: f64 = samples[pos..pos + win]
            .iter()
            .map(|&s| (s as f64) * (s as f64))
            .sum::<f64>()
            / (win as f64);
        if energy < best_energy {
            best_energy = energy;
            best_pos = pos + win / 2;
        }
        pos += stride;
    }
    best_pos.clamp(search_start, search_end)
}

fn slice_peak_rms(samples: &[f32], window: usize) -> f32 {
    if samples.is_empty() {
        return 0.0;
    }
    let w = window.max(1);
    let mut peak = 0.0_f32;
    for chunk in samples.chunks(w) {
        let mean_sq =
            chunk.iter().map(|&s| (s as f64) * (s as f64)).sum::<f64>() / (chunk.len() as f64);
        let rms = mean_sq.sqrt() as f32;
        if rms > peak {
            peak = rms;
        }
    }
    peak
}

/// Active microphone capture handle. Drop or call `stop()` / `stop_raw()` to close the stream.
pub struct AudioCapture {
    stream: Option<Stream>,
    samples: Arc<Mutex<Vec<f32>>>,
    paused: Arc<AtomicBool>,
    limit_hit: Arc<AtomicBool>,
    first_audio_ms: Arc<AtomicU64>,
    source_sample_rate: u32,
    target_sample_rate: u32,
    peak_rms: Arc<Mutex<f32>>,
    stream_errors: Arc<StreamErrorState>,
    pub device_name: String,
}

impl AudioCapture {
    /// Start capturing audio immediately from the default (or configured) microphone.
    /// Sends an [`AudioLevel`] for every 1/30 s of input frames into the returned channel.
    pub fn start(
        preferred_device: Option<&str>,
        target_sample_rate: u32,
    ) -> Result<(Self, mpsc::UnboundedReceiver<AudioLevel>), AudioError> {
        Self::start_with_limit(preferred_device, target_sample_rate, None)
    }

    /// Start capturing audio with an optional `max_duration` safety cap (preventing unbounded
    /// memory growth if a headless `toggle` capture is accidentally left running).
    pub fn start_with_limit(
        preferred_device: Option<&str>,
        target_sample_rate: u32,
        max_duration: Option<Duration>,
    ) -> Result<(Self, mpsc::UnboundedReceiver<AudioLevel>), AudioError> {
        let host = cpal::default_host();
        let (device, device_name) = select_input_device(&host, preferred_device)?;

        let default_cfg = device
            .default_input_config()
            .map_err(|e| AudioError::ConfigError(e.to_string()))?;
        let sample_format = default_cfg.sample_format();
        let channels = default_cfg.channels() as usize;
        let source_sample_rate = default_cfg.sample_rate();
        let stream_config: cpal::StreamConfig = default_cfg.into();

        // Preallocate 30 seconds of mono audio so typical notes never reallocate in the callback.
        let initial_cap = (source_sample_rate as usize).saturating_mul(30);
        let max_samples = max_duration
            .map(|d| {
                usize::try_from((source_sample_rate as u64).saturating_mul(d.as_secs().max(1)))
                    .unwrap_or(usize::MAX)
            })
            .unwrap_or(usize::MAX);

        let samples = Arc::new(Mutex::new(Vec::<f32>::with_capacity(
            initial_cap.min(max_samples),
        )));
        let paused = Arc::new(AtomicBool::new(false));
        let limit_hit = Arc::new(AtomicBool::new(false));
        let first_audio_ms = Arc::new(AtomicU64::new(u64::MAX));
        let peak_rms = Arc::new(Mutex::new(0.0_f32));
        let stream_errors = Arc::new(StreamErrorState::default());
        let started_at = Instant::now();
        let (level_tx, level_rx) = mpsc::unbounded_channel();

        let callback = NoteCallback {
            channels,
            max_samples,
            samples: Arc::clone(&samples),
            paused: Arc::clone(&paused),
            limit_hit: Arc::clone(&limit_hit),
            first_audio_ms: Arc::clone(&first_audio_ms),
            peak_rms: Arc::clone(&peak_rms),
            emit_interval_frames: ((source_sample_rate as f32) / 30.0).max(1.0) as usize,
            started_at,
            level_tx,
            accum_sum_sq: 0.0,
            accum_peak: 0.0,
            accum_frames: 0,
        };
        let stream = start_input_stream(
            &device,
            &stream_config,
            sample_format,
            Arc::clone(&stream_errors),
            callback,
        )?;

        Ok((
            Self {
                stream: Some(stream),
                samples,
                paused,
                limit_hit,
                first_audio_ms,
                source_sample_rate,
                target_sample_rate: if target_sample_rate == 0 {
                    16_000
                } else {
                    target_sample_rate.max(MIN_AUDIO_SAMPLE_RATE)
                },
                peak_rms,
                stream_errors,
                device_name,
            },
            level_rx,
        ))
    }

    /// A capture with no audio device behind it, holding `samples` as if they had been recorded.
    #[cfg(test)]
    pub(crate) fn without_device_for_tests(samples: Vec<f32>, sample_rate: u32) -> Self {
        Self {
            stream: None,
            samples: Arc::new(Mutex::new(samples)),
            paused: Arc::new(AtomicBool::new(false)),
            limit_hit: Arc::new(AtomicBool::new(false)),
            first_audio_ms: Arc::new(AtomicU64::new(u64::MAX)),
            source_sample_rate: sample_rate,
            target_sample_rate: sample_rate,
            peak_rms: Arc::new(Mutex::new(0.5)),
            stream_errors: Arc::new(StreamErrorState::default()),
            device_name: "Test Microphone".to_string(),
        }
    }

    /// Report `err` as `cpal`'s error callback would.
    #[cfg(test)]
    pub(crate) fn report_stream_error_for_tests(&self, err: cpal::StreamError) {
        self.stream_errors.record(&err);
    }

    pub fn set_paused(&self, is_paused: bool) {
        self.paused.store(is_paused, Ordering::Relaxed);
    }

    pub fn toggle_pause(&self) -> bool {
        let prev = self.paused.fetch_xor(true, Ordering::Relaxed);
        !prev
    }

    pub fn is_paused(&self) -> bool {
        self.paused.load(Ordering::Relaxed)
    }

    pub fn is_limit_hit(&self) -> bool {
        self.limit_hit.load(Ordering::Relaxed)
    }

    pub fn stream_error(&self) -> Option<String> {
        self.stream_errors.message()
    }

    /// The microphone stopped working; nothing more will be recorded.
    pub fn microphone_lost(&self) -> bool {
        self.stream_errors.microphone_lost()
    }

    /// Stop microphone capture and return the raw mono PCM, moving the buffer out without copying.
    pub fn stop_raw(mut self) -> Result<RawCapturedAudio, AudioError> {
        // Drop stream first so callback stops mutating buffer cleanly.
        self.stream.take();

        // Read `microphone_lost` (Acquire) before `stream_error` so a fatal error message stored
        // before Release is guaranteed visible.
        let microphone_lost = self.stream_errors.microphone_lost();
        let err_msg = self.stream_error();
        let mono_samples = {
            let mut guard = self
                .samples
                .lock()
                .map_err(|_| AudioError::EncodeError("audio buffer lock poisoned".into()))?;
            std::mem::take(&mut *guard)
        };

        let peak_rms = self.peak_rms.lock().map(|v| *v).unwrap_or(0.0);
        let raw_first = self.first_audio_ms.load(Ordering::Relaxed);
        let first_audio_ms = (raw_first != u64::MAX).then_some(raw_first);

        Ok(RawCapturedAudio {
            mono_samples,
            source_sample_rate: self.source_sample_rate,
            target_sample_rate: self.target_sample_rate,
            peak_rms,
            first_audio_ms,
            stream_error: err_msg,
            microphone_lost,
            truncated_by_limit: self.limit_hit.load(Ordering::Relaxed),
        })
    }

    /// Stop microphone capture and encode the samples as a mono 16-bit WAV at the target rate.
    pub fn stop(self) -> Result<AudioCaptureResult, AudioError> {
        self.stop_raw()?.into_wav_result()
    }

    /// Cancel capture without encoding audio.
    pub fn cancel(mut self) {
        self.stream.take();
    }
}

/// A stream invokes exactly one callback. The callback owns its metering state.
trait InputSink: Send + 'static {
    fn on_input<T: Copy>(&mut self, data: &[T], to_f32: impl Fn(T) -> f32);
}

impl InputSink for ChunkCallback {
    fn on_input<T: Copy>(&mut self, data: &[T], to_f32: impl Fn(T) -> f32) {
        self.ingest(data, to_f32);
    }
}

/// Both recording modes accept the same native formats and conversion scales.
fn start_input_stream(
    device: &cpal::Device,
    stream_config: &cpal::StreamConfig,
    sample_format: SampleFormat,
    err_state: Arc<StreamErrorState>,
    mut callback: impl InputSink,
) -> Result<Stream, AudioError> {
    let err_fn = move |err: cpal::StreamError| err_state.record(&err);

    macro_rules! for_sample {
        ($sample_ty:ty, $conv:expr) => {{
            device
                .build_input_stream(
                    stream_config,
                    move |data: &[$sample_ty], _| callback.on_input(data, $conv),
                    err_fn,
                    None,
                )
                .map_err(|e| AudioError::StreamError(e.to_string()))?
        }};
    }

    let stream = match sample_format {
        SampleFormat::F32 => for_sample!(f32, |s| s),
        SampleFormat::F64 => for_sample!(f64, |s| s as f32),
        SampleFormat::I16 => for_sample!(i16, |s| (s as f32) / (i16::MAX as f32)),
        SampleFormat::U16 => {
            for_sample!(u16, |s| ((s as f32) - 32768.0) / 32768.0)
        }
        SampleFormat::U8 => for_sample!(u8, |s| ((s as f32) - 128.0) / 128.0),
        SampleFormat::I24 => for_sample!(I24, |s: I24| s.to_sample::<f32>()),
        SampleFormat::I32 => for_sample!(i32, |s| (s as f32) / (i32::MAX as f32)),
        other => {
            return Err(AudioError::ConfigError(format!(
                "unsupported sample format: {other:?}"
            )));
        }
    };

    stream
        .play()
        .map_err(|e| AudioError::StreamError(e.to_string()))?;
    Ok(stream)
}

/// Append complete frames without creating a temporary channel buffer. Return the sum of
/// squares and peak for metering over the same samples that were accepted for recording.
fn append_mono<T: Copy>(
    output: &mut Vec<f32>,
    input: &[T],
    channels: usize,
    frames: usize,
    to_f32: impl Fn(T) -> f32,
) -> (f64, f32) {
    let mut sum_sq = 0.0_f64;
    let mut peak = 0.0_f32;
    output.reserve(frames);
    for frame in input.chunks_exact(channels).take(frames) {
        let sum: f32 = frame.iter().copied().map(&to_f32).sum();
        let mono = (sum / channels as f32).clamp(-1.0, 1.0);
        output.push(mono);
        sum_sq += f64::from(mono) * f64::from(mono);
        peak = peak.max(mono.abs());
    }
    (sum_sq, peak)
}

struct NoteCallback {
    channels: usize,
    max_samples: usize,
    samples: Arc<Mutex<Vec<f32>>>,
    paused: Arc<AtomicBool>,
    limit_hit: Arc<AtomicBool>,
    first_audio_ms: Arc<AtomicU64>,
    peak_rms: Arc<Mutex<f32>>,
    emit_interval_frames: usize,
    started_at: Instant,
    level_tx: mpsc::UnboundedSender<AudioLevel>,
    accum_sum_sq: f64,
    accum_peak: f32,
    accum_frames: usize,
}

impl InputSink for NoteCallback {
    fn on_input<T: Copy>(&mut self, data: &[T], to_f32: impl Fn(T) -> f32) {
        let channels = self.channels.max(1);
        let frames = data.len() / channels;
        if frames == 0 || self.limit_hit.load(Ordering::Relaxed) {
            return;
        }

        if self.first_audio_ms.load(Ordering::Relaxed) == u64::MAX {
            self.first_audio_ms.store(
                self.started_at.elapsed().as_millis() as u64,
                Ordering::Relaxed,
            );
        }

        let paused = self.paused.load(Ordering::Relaxed);
        if paused {
            self.accum_frames += frames;
        } else if let Ok(mut samples) = self.samples.try_lock() {
            let remaining = self.max_samples.saturating_sub(samples.len());
            let accepted = frames.min(remaining);
            let (sum_sq, peak) = append_mono(&mut samples, data, channels, accepted, to_f32);
            self.accum_sum_sq += sum_sq;
            self.accum_peak = self.accum_peak.max(peak);
            self.accum_frames += accepted;
            if accepted == remaining {
                self.limit_hit.store(true, Ordering::Relaxed);
            }
        }

        if self.accum_frames >= self.emit_interval_frames {
            let rms = if paused {
                0.0
            } else {
                (self.accum_sum_sq / self.accum_frames as f64).sqrt() as f32
            };
            let peak = if paused { 0.0 } else { self.accum_peak };
            self.accum_sum_sq = 0.0;
            self.accum_peak = 0.0;
            self.accum_frames = 0;

            if let Ok(mut global_peak) = self.peak_rms.try_lock() {
                *global_peak = global_peak.max(rms);
            }

            let _ = self.level_tx.send(AudioLevel {
                rms,
                peak,
                paused,
                elapsed: self.started_at.elapsed(),
            });
        }
    }
}

fn device_display_name(device: &cpal::Device) -> String {
    device
        .description()
        .map(|d| d.name().to_string())
        .unwrap_or_else(|_| "unknown-input".to_string())
}

/// Select an input device by exact match first, falling back to an unambiguous substring match.
fn select_input_device(
    host: &cpal::Host,
    preferred: Option<&str>,
) -> Result<(cpal::Device, String), AudioError> {
    if let Some(wanted) = preferred.map(str::trim).filter(|s| !s.is_empty()) {
        let wanted_lower = wanted.to_ascii_lowercase();
        let mut available = Vec::new();
        let mut substring_matches: Vec<(cpal::Device, String)> = Vec::new();

        if let Ok(devices) = host.input_devices() {
            for dev in devices {
                let name = device_display_name(&dev);
                if name.eq_ignore_ascii_case(wanted) {
                    return Ok((dev, name));
                }
                if name.to_ascii_lowercase().contains(&wanted_lower) {
                    substring_matches.push((dev, name.clone()));
                }
                available.push(name);
            }
        }
        if substring_matches.len() == 1 {
            return Ok(substring_matches.into_iter().next().unwrap());
        }
        return Err(AudioError::DeviceNotFound {
            name: wanted.to_string(),
            available: if available.is_empty() {
                "none".to_string()
            } else {
                available.join(", ")
            },
        });
    }

    let dev = host
        .default_input_device()
        .ok_or(AudioError::NoInputDevice)?;
    let name = device_display_name(&dev);
    Ok((dev, name))
}

/// Enumerate available microphone input device names for `taskvoice init` and `doctor`.
pub fn list_input_devices() -> Vec<String> {
    let host = cpal::default_host();
    let Ok(devices) = host.input_devices() else {
        return Vec::new();
    };
    devices.map(|d| device_display_name(&d)).collect()
}

/// What [`probe_microphone`] captured.
#[derive(Debug, Clone, PartialEq)]
pub struct MicProbe {
    pub device_name: String,
    /// Highest RMS level seen, in [0.0, 1.0].
    pub peak_rms: f32,
    /// Level updates received from the capture callback.
    pub ticks: usize,
    /// Mono samples captured.
    pub samples: usize,
    /// Every captured sample was exactly zero: what a muted input or a denied microphone
    /// permission delivers, as opposed to a quiet room, which is never exactly zero.
    pub all_zero: bool,
}

/// Probe microphone access and live signal amplitude adaptively (for `taskvoice doctor`).
///
/// Stops once at least 250 ms have passed and a level of RMS 0.002 or more was seen, otherwise
/// after `max_duration`. The longer bound gives Bluetooth headsets time to switch from playback
/// to their hands-free microphone profile, during which they deliver silence.
pub fn probe_microphone(
    preferred_device: Option<&str>,
    max_duration: Duration,
) -> Result<MicProbe, AudioError> {
    let (capture, mut rx) = AudioCapture::start(preferred_device, 16_000)?;
    let device_name = capture.device_name.clone();
    let started = Instant::now();
    let min_probe = Duration::from_millis(250).min(max_duration);
    let poll_step = Duration::from_millis(50);

    let mut max_rms = 0.0_f32;
    let mut frames_received = 0usize;

    loop {
        while let Ok(level) = rx.try_recv() {
            if level.rms > max_rms {
                max_rms = level.rms;
            }
            frames_received += 1;
        }

        let elapsed = started.elapsed();
        if elapsed >= max_duration {
            break;
        }
        if elapsed >= min_probe && max_rms >= 0.002 {
            break;
        }

        let remaining = max_duration.saturating_sub(elapsed);
        std::thread::sleep(poll_step.min(remaining));
    }

    while let Ok(level) = rx.try_recv() {
        if level.rms > max_rms {
            max_rms = level.rms;
        }
        frames_received += 1;
    }

    let raw = capture.stop_raw()?;
    Ok(MicProbe {
        device_name,
        peak_rms: max_rms.max(raw.peak_rms),
        ticks: frames_received,
        samples: raw.mono_samples.len(),
        all_zero: raw.mono_samples.iter().all(|&s| s == 0.0),
    })
}

/// Read an existing audio file from disk (supports `--file <path>`).
pub fn load_audio_file(path: &Path) -> Result<(Vec<u8>, String), AudioError> {
    let bytes = fs::read(path).map_err(|source| AudioError::ReadFile {
        path: path.display().to_string(),
        source,
    })?;
    if bytes.is_empty() {
        return Err(AudioError::EmptyCapture);
    }
    let filename = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("audio.wav")
        .to_string();
    Ok((bytes, filename))
}

/// Downmix interleaved multi-channel f32 samples to mono f32.
pub fn downmix_to_mono(interleaved: &[f32], channels: usize) -> Vec<f32> {
    let ch = channels.max(1);
    if ch == 1 {
        return interleaved.to_vec();
    }
    interleaved
        .chunks_exact(ch)
        .map(|frame| frame.iter().copied().sum::<f32>() / (ch as f32))
        .collect()
}

/// A mono 16-bit WAV must fit both the PCM byte rate and the RIFF size into 32 bits.
/// Check before allocating an output vector or converting a zero rate to a duration.
fn validate_wav_size(sample_rate: u32, frames: u64) -> Result<(), AudioError> {
    if sample_rate == 0 || sample_rate.checked_mul(2).is_none() {
        return Err(AudioError::EncodeError("invalid WAV sample rate".into()));
    }
    if frames > u64::from((u32::MAX - 44) / 2) {
        return Err(AudioError::EncodeError(
            "recording exceeds the WAV size limit".into(),
        ));
    }
    Ok(())
}

fn resample_for_wav(samples: &[f32], source: u32, target: u32) -> Result<Vec<f32>, AudioError> {
    if source == 0 || source > MAX_INPUT_SAMPLE_RATE {
        return Err(AudioError::EncodeError(format!(
            "input sample rate ({source} Hz) is outside the supported range"
        )));
    }
    let frames = (samples.len() as u64)
        .saturating_mul(u64::from(target))
        .div_ceil(u64::from(source));
    validate_wav_size(target, frames)?;
    Ok(resample_linear(samples, source, target))
}

/// Resample mono `f32` audio from `src_rate` to `dst_rate`.
///
/// Only upsampling interpolates linearly. Downsampling, the usual case (device rate to 16 kHz),
/// low-pass filters at the target Nyquist frequency with a 3-lobe Hann-windowed sinc, so
/// content above it does not alias into speech. The filter kernels are computed once per call:
/// one for integer ratios, 64 fractional phases otherwise. Near the edges the in-range taps are
/// renormalized. Downsampled output is clamped to [-1.0, 1.0].
pub fn resample_linear(input: &[f32], src_rate: u32, dst_rate: u32) -> Vec<f32> {
    if input.is_empty() || src_rate == 0 || dst_rate == 0 || src_rate == dst_rate {
        return input.to_vec();
    }

    let ratio = (src_rate as f64) / (dst_rate as f64);
    let out_len = ((input.len() as f64) / ratio).round().max(1.0) as usize;
    let mut out = Vec::with_capacity(out_len);

    if src_rate > dst_rate && ratio > 64.0 {
        // Extreme downsampling ratios (e.g. direct caller with unusual rates) use a box-average
        // decimator so kernel construction stays O(1) memory instead of allocating huge LUTs.
        let len = input.len();
        for i in 0..out_len {
            let start = (((i as f64) * ratio).floor() as usize).min(len - 1);
            let end = ((((i + 1) as f64) * ratio).ceil() as usize).clamp(start + 1, len);
            let sum: f64 = input[start..end].iter().map(|&s| f64::from(s)).sum();
            let avg = (sum / ((end - start) as f64)) as f32;
            out.push(avg.clamp(-1.0, 1.0));
        }
        return out;
    }

    if src_rate > dst_rate {
        let lobes = 3.0_f64;
        let radius = lobes * ratio;
        let half_taps = radius.ceil() as isize;
        let len_i = input.len() as isize;

        // Fast path for exact integer ratios (e.g. 48 kHz -> 16 kHz = 3:1, 32 kHz -> 16 kHz = 2:1):
        // every output sample shares one tiny precomputed FIR kernel.
        if src_rate.is_multiple_of(dst_rate) {
            let step = (src_rate / dst_rate) as isize;
            let kernel = build_sinc_hann_kernel(0.0, half_taps, ratio, radius);
            let tap_count = kernel.len();

            for i in 0..out_len {
                let center = (i as isize) * step;
                let base = center - half_taps;
                let mut acc = 0.0_f32;
                let mut w_sum = 0.0_f32;

                if base >= 0 && base + (tap_count as isize) <= len_i {
                    let slice = &input[(base as usize)..(base as usize + tap_count)];
                    for (&s, &w) in slice.iter().zip(&kernel) {
                        acc += s * w;
                    }
                    out.push(acc.clamp(-1.0, 1.0));
                } else {
                    for (t_idx, &w) in kernel.iter().enumerate() {
                        let k = base + (t_idx as isize);
                        if k >= 0 && k < len_i {
                            acc += input[k as usize] * w;
                            w_sum += w;
                        }
                    }
                    let sample = if w_sum.abs() > 1e-6 { acc / w_sum } else { 0.0 };
                    out.push(sample.clamp(-1.0, 1.0));
                }
            }
        } else {
            // Fractional ratios (e.g. 44.1 kHz -> 16 kHz): each output sample uses the kernel of
            // the nearest of `PHASES` fractional offsets.
            const PHASES: usize = 64;
            let lut: Vec<Vec<f32>> = (0..PHASES)
                .map(|p| {
                    let frac = (p as f64) / (PHASES as f64);
                    build_sinc_hann_kernel(frac, half_taps, ratio, radius)
                })
                .collect();

            for i in 0..out_len {
                let center = (i as f64) * ratio;
                let center_floor = center.floor();
                let frac = center - center_floor;
                let phase = ((frac * (PHASES as f64)).round() as usize).min(PHASES - 1);
                let kernel = &lut[phase];
                let base = (center_floor as isize) - half_taps;

                let mut acc = 0.0_f32;
                let mut w_sum = 0.0_f32;
                for (t_idx, &w) in kernel.iter().enumerate() {
                    let k = base + (t_idx as isize);
                    if k >= 0 && k < len_i {
                        acc += input[k as usize] * w;
                        w_sum += w;
                    }
                }
                let sample = if w_sum.abs() > 1e-6 { acc / w_sum } else { 0.0 };
                out.push(sample.clamp(-1.0, 1.0));
            }
        }
    } else {
        let last_idx = input.len() - 1;
        for i in 0..out_len {
            let src_pos = (i as f64) * ratio;
            let idx = (src_pos.floor() as usize).min(last_idx);
            let frac = (src_pos - (idx as f64)) as f32;
            let s0 = input[idx];
            let s1 = input[(idx + 1).min(last_idx)];
            out.push(s0 + (s1 - s0) * frac);
        }
    }

    out
}

fn build_sinc_hann_kernel(frac: f64, half_taps: isize, ratio: f64, radius: f64) -> Vec<f32> {
    let mut weights = Vec::with_capacity((2 * half_taps + 1) as usize);
    let mut sum = 0.0_f64;
    for offset in -half_taps..=half_taps {
        let d = (offset as f64) - frac;
        let w = if d.abs() >= radius {
            0.0
        } else {
            let x = d / ratio;
            let sinc = if x.abs() < 1e-9 {
                1.0
            } else {
                let px = PI * x;
                px.sin() / px
            };
            let window = 0.5 * (1.0 + (PI * d / radius).cos());
            sinc * window
        };
        weights.push(w);
        sum += w;
    }
    let norm = if sum.abs() > 1e-9 { sum } else { 1.0 };
    weights.into_iter().map(|w| (w / norm) as f32).collect()
}

/// Encode mono `f32` samples ([-1.0, 1.0]) into an in-memory 16-bit PCM WAV byte buffer.
pub fn encode_mono_wav_i16(samples: &[f32], sample_rate: u32) -> Result<Vec<u8>, AudioError> {
    validate_wav_size(sample_rate, samples.len() as u64)?;
    let spec = WavSpec {
        channels: 1,
        sample_rate,
        bits_per_sample: 16,
        sample_format: HoundSampleFormat::Int,
    };

    let mut cursor = Cursor::new(Vec::with_capacity(samples.len() * 2 + 64));
    {
        let mut writer = WavWriter::new(&mut cursor, spec)
            .map_err(|e| AudioError::EncodeError(e.to_string()))?;
        for &s in samples {
            let scaled = (s.clamp(-1.0, 1.0) * (i16::MAX as f32)).round() as i16;
            writer
                .write_sample(scaled)
                .map_err(|e| AudioError::EncodeError(e.to_string()))?;
        }
        writer
            .finalize()
            .map_err(|e| AudioError::EncodeError(e.to_string()))?;
    }
    Ok(cursor.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;
    use hound::WavReader;
    use std::f32::consts::TAU;

    #[test]
    fn downmix_and_resample_48k_stereo_to_16k_mono_wav() {
        let src_rate = 48_000_u32;
        let dst_rate = 16_000_u32;
        let frames = (src_rate / 2) as usize;
        let mut stereo = Vec::with_capacity(frames * 2);
        for i in 0..frames {
            let t = (i as f32) / (src_rate as f32);
            let sample = (TAU * 440.0 * t).sin() * 0.5;
            stereo.push(sample);
            stereo.push(sample);
        }

        let mono = downmix_to_mono(&stereo, 2);
        assert_eq!(mono.len(), frames);

        let resampled = resample_linear(&mono, src_rate, dst_rate);
        assert_eq!(resampled.len(), (dst_rate / 2) as usize);

        let wav = encode_mono_wav_i16(&resampled, dst_rate).unwrap();
        let mut reader = WavReader::new(Cursor::new(wav)).unwrap();
        let spec = reader.spec();
        assert_eq!(spec.channels, 1);
        assert_eq!(spec.sample_rate, 16_000);
        assert_eq!(spec.bits_per_sample, 16);
        assert_eq!(spec.sample_format, HoundSampleFormat::Int);

        let decoded: Vec<i16> = reader.samples::<i16>().map(|s| s.unwrap()).collect();
        assert_eq!(decoded.len(), 8_000);
        let max_amp = decoded.iter().map(|s| s.unsigned_abs()).max().unwrap();
        assert!(max_amp > 14_000 && max_amp < 18_500, "max_amp={max_amp}");
    }

    #[test]
    fn downsampler_attenuates_above_nyquist_for_both_integer_and_fractional_ratios() {
        for src_rate in [48_000_u32, 44_100_u32] {
            let dst_rate = 16_000_u32;
            let frames = (src_rate / 10) as usize;
            let tone: Vec<f32> = (0..frames)
                .map(|i| (TAU * 12_000.0 * (i as f32) / (src_rate as f32)).sin() * 0.8)
                .collect();

            let resampled = resample_linear(&tone, src_rate, dst_rate);
            let interior = &resampled[20..resampled.len() - 20];
            let rms = (interior
                .iter()
                .map(|&s| (s as f64) * (s as f64))
                .sum::<f64>()
                / (interior.len() as f64))
                .sqrt();
            assert!(
                rms < 0.03,
                "src_rate={src_rate}: expected >25 dB anti-aliasing attenuation, got rms={rms}"
            );
        }
    }

    #[test]
    fn resample_identity_preserves_samples() {
        let data = vec![0.1, -0.2, 0.3, -0.4];
        assert_eq!(resample_linear(&data, 16_000, 16_000), data);
    }

    #[test]
    fn split_wav_bytes_splits_long_audio_near_silence_boundary() {
        let sr = 16_000_u32;
        // Build a 36-second clip: 16s tone, 2s silence (16..18s), 18s tone.
        let total_samples = (sr as usize) * 36;
        let mut samples = vec![0.0_f32; total_samples];
        for (i, slot) in samples.iter_mut().enumerate() {
            let t = (i as f32) / (sr as f32);
            if !(16.0..18.0).contains(&t) {
                *slot = (TAU * 440.0 * t).sin() * 0.4;
            }
        }
        let wav = encode_mono_wav_i16(&samples, sr).unwrap();
        assert!(is_wav_bytes(&wav));
        assert!(!is_wav_bytes(b"ID3mp3data"));

        let (chunks, total_secs) = split_wav_bytes_into_chunks(&wav, 15, sr).unwrap();
        assert!((total_secs - 36.0).abs() < 0.1);
        assert_eq!(
            chunks.len(),
            2,
            "expected 2 chunks for 36s audio at 15s target"
        );
        // The split should land inside the 16..18 s silence gap.
        assert!(
            chunks[0].end_secs >= 15.8 && chunks[0].end_secs <= 18.2,
            "expected split in silence gap, got {:.2}s",
            chunks[0].end_secs
        );
        assert!(chunks[0].peak_rms > 0.2);
        assert!(chunks[1].peak_rms > 0.2);
    }

    #[test]
    fn streaming_split_wav_file_handles_24bit_stereo_and_enforces_max_duration() {
        let dir = tempfile::TempDir::new().unwrap();
        let wav_path = dir.path().join("stereo24.wav");
        let sr = 16_000_u32;
        let spec = WavSpec {
            channels: 2,
            sample_rate: sr,
            bits_per_sample: 24,
            sample_format: HoundSampleFormat::Int,
        };
        let mut writer = WavWriter::create(&wav_path, spec).unwrap();
        for i in 0..(sr as usize * 4) {
            let t = (i as f32) / (sr as f32);
            let s = ((TAU * 440.0 * t).sin() * 0.5 * 8_388_607.0) as i32;
            writer.write_sample(s).unwrap();
            writer.write_sample(s).unwrap();
        }
        writer.finalize().unwrap();
        assert!(is_wav_file(&wav_path));

        let mut chunks = Vec::new();
        let dur = split_wav_file_into_chunks(&wav_path, 15, sr, Some(60), |c| {
            chunks.push(c);
            Ok(())
        })
        .unwrap();
        assert!((dur - 4.0).abs() < 0.1);
        assert_eq!(chunks.len(), 1);
        assert!(chunks[0].peak_rms > 0.2);

        // Enforce max_duration_secs cap.
        let err = split_wav_file_into_chunks(&wav_path, 15, sr, Some(2), |_| Ok(())).unwrap_err();
        assert!(matches!(err, AudioError::ConfigError(_)));
    }

    /// A chunked capture at 1 kHz with 15 s chunks: chunks are handed over every 30 000 samples
    /// of continuous sound.
    fn test_chunked_capture() -> (
        ChunkedAudioCapture,
        ChunkCallback,
        mpsc::UnboundedReceiver<AudioLevel>,
        ChunkReceiver,
    ) {
        ChunkedAudioCapture::without_stream("Test Microphone".into(), 1, 1_000, 8_000, 15, None)
    }

    /// Feed `samples` of continuous sound to the callback in 100-sample blocks.
    fn feed_sound(callback: &ChunkCallback, samples: usize) {
        let block = [0.5_f32; 100];
        for _ in 0..samples / block.len() {
            callback.ingest(&block, |s| s);
        }
    }

    #[test]
    fn only_device_loss_and_invalidated_streams_are_fatal() {
        use cpal::{BackendSpecificError, StreamError};
        assert!(is_fatal_stream_error(&StreamError::DeviceNotAvailable));
        assert!(is_fatal_stream_error(&StreamError::StreamInvalidated));
        assert!(!is_fatal_stream_error(&StreamError::BufferUnderrun));
        let backend = |description: &str| StreamError::BackendSpecific {
            err: BackendSpecificError {
                description: description.to_string(),
            },
        };
        assert!(is_fatal_stream_error(&backend(
            "ALSA function 'snd_pcm_poll_descriptors_revents' failed with error 'ENODEV: No such device'"
        )));
        assert!(is_fatal_stream_error(&backend("audio device disconnected")));
        assert!(!is_fatal_stream_error(&backend(
            "unexpected number of frames written"
        )));
    }

    #[test]
    fn a_fatal_stream_error_marks_the_microphone_lost_and_keeps_its_message() {
        let state = StreamErrorState::default();
        state.record(&cpal::StreamError::BufferUnderrun);
        assert!(!state.microphone_lost());
        assert_eq!(
            state.message().as_deref(),
            Some("Buffer underrun/overrun occurred.")
        );

        state.record(&cpal::StreamError::DeviceNotAvailable);
        state.record(&cpal::StreamError::BufferUnderrun);
        assert!(state.microphone_lost());
        assert!(
            state.message().unwrap().contains("no longer available"),
            "a later glitch must not replace why the microphone was lost"
        );

        let capture = AudioCapture::without_device_for_tests(vec![0.1; 1_600], 16_000);
        capture.report_stream_error_for_tests(cpal::StreamError::StreamInvalidated);
        assert!(capture.microphone_lost());
        let raw = capture.stop_raw().unwrap();
        assert!(raw.microphone_lost);
        assert_eq!(raw.mono_samples.len(), 1_600);

        let empty = AudioCapture::without_device_for_tests(Vec::new(), 16_000);
        empty.report_stream_error_for_tests(cpal::StreamError::DeviceNotAvailable);
        let err = empty.stop_raw().unwrap().into_wav_result().unwrap_err();
        assert!(matches!(err, AudioError::MicrophoneLost(_)), "{err}");
    }

    #[test]
    fn a_full_chunk_queue_keeps_the_samples_and_raises_the_overrun_indicator() {
        let (capture, callback, _levels, mut chunks) = test_chunked_capture();
        let chunk_len = callback.params.hard_chunk_samples;
        assert_eq!(chunk_len, 30_000);
        assert!(!capture.handoff_overrun());

        // A temporary stall holds the next full chunk without stopping the stream.
        let fed = (CHUNK_HANDOFF_SLOTS + 1) * chunk_len;
        feed_sound(&callback, fed);
        assert!(capture.handoff_overrun());
        assert!(!capture.buffer_limit_hit());

        let mut emitted = Vec::new();
        while let Ok(chunk) = chunks.chunks.try_recv() {
            emitted.push(chunk);
        }
        assert_eq!(emitted.len(), CHUNK_HANDOFF_SLOTS);
        let emitted_samples: usize = emitted.iter().map(|c| c.mono_samples.len()).sum();
        let buffered = callback.state.lock().unwrap().buffer.len();
        assert_eq!(emitted_samples + buffered, fed, "no sample may be dropped");
        assert_eq!(capture.handoff.lost_samples.load(Ordering::Relaxed), 0);

        // Once the spooler has room again, the held-back run goes out whole, continuing where
        // the last chunk ended.
        feed_sound(&callback, 100);
        let backlog = chunks
            .chunks
            .try_recv()
            .expect("held-back samples handed over");
        assert_eq!(backlog.index, CHUNK_HANDOFF_SLOTS);
        assert_eq!(backlog.mono_samples.len(), buffered + 100);
        assert_eq!(backlog.start_secs, emitted.last().unwrap().end_secs);
        assert_eq!(backlog.end_secs, (fed + 100) as f64 / 1_000.0);

        drop(callback);
        let summary = capture.stop();
        assert!(summary.handoff_overrun);
        assert!(!summary.buffer_limit_hit);
        assert_eq!(summary.lost_secs, 0.0);
    }

    #[test]
    fn note_input_downmixes_active_frames_and_stops_at_the_exact_sample_limit() {
        let (level_tx, mut levels) = mpsc::unbounded_channel();
        let mut callback = NoteCallback {
            channels: 2,
            max_samples: 3,
            samples: Arc::new(Mutex::new(Vec::new())),
            paused: Arc::new(AtomicBool::new(true)),
            limit_hit: Arc::new(AtomicBool::new(false)),
            first_audio_ms: Arc::new(AtomicU64::new(u64::MAX)),
            peak_rms: Arc::new(Mutex::new(0.0)),
            emit_interval_frames: 2,
            started_at: Instant::now(),
            level_tx,
            accum_sum_sq: 0.0,
            accum_peak: 0.0,
            accum_frames: 0,
        };
        callback.on_input(&[1., 1., 1., 1.], |s| s);
        assert!(levels.try_recv().unwrap().paused);
        assert!(callback.samples.lock().unwrap().is_empty());
        callback.paused.store(false, Ordering::Relaxed);
        callback.on_input(&[1., 0., -1., 1., 2., 2.], |s| s);
        assert!(callback.limit_hit.load(Ordering::Relaxed));
        callback.on_input(&[1., 1.], |s| s);
        assert_eq!(*callback.samples.lock().unwrap(), [0.5, 0.0, 1.0]);
        let level = levels.try_recv().unwrap();
        assert!(!level.paused);
        assert_eq!(level.peak, 1.0);
        assert!((*callback.peak_rms.lock().unwrap() - (1.25_f32 / 3.0).sqrt()).abs() < 1e-6);
    }

    #[test]
    fn stalled_spooler_stops_capture_and_flushes_the_exact_prefix_without_blocking() {
        let (capture, callback, _levels, mut chunks) = test_chunked_capture();
        let chunk = callback.params.hard_chunk_samples;
        feed_sound(&callback, chunk);
        let in_progress = chunks.chunks.try_recv().unwrap();
        feed_sound(&callback, chunk * 40);
        assert!(capture.buffer_limit_hit());
        let expected = (1 + CHUNK_HANDOFF_SLOTS + 2) * chunk;
        assert_eq!(capture.active_recorded_secs(), expected as f64 / 1000.0);
        assert_eq!(callback.state.lock().unwrap().buffer.len(), 2 * chunk);
        feed_sound(&callback, chunk);
        drop(callback);
        // No consumer will run until stop returns.
        let summary = capture.stop();
        assert!(summary.buffer_limit_hit && summary.handoff_overrun);
        assert!(!summary.truncated_by_limit);
        assert_eq!(summary.lost_secs, 0.0);
        let mut received = in_progress.mono_samples.len();
        while let Some(next) = chunks.blocking_recv() {
            assert_eq!(next.start_secs, received as f64 / 1000.0);
            assert!(next.mono_samples.len() <= 2 * chunk);
            received += next.mono_samples.len();
        }
        assert_eq!(received, expected);
    }

    #[test]
    fn every_live_buffer_including_the_spooler_fits_the_sample_budget() {
        for (rate, output, seconds) in [
            (1_000, 8_000, 15),
            (48_000, 16_000, 120),
            (192_000, 16_000, 180),
            (8_000, 192_000, 180),
            (u32::MAX, 16_000, u64::MAX),
        ] {
            let limits = ChunkLimits::new(rate, output, seconds);
            assert!(limits.handoff_slots > 0 && limits.handoff_slots <= CHUNK_HANDOFF_SLOTS);
            assert!((limits.handoff_slots + 2) * 2 * limits.hard <= MAX_OUTSTANDING_SAMPLES);
            let resampled = 2 * limits.hard as u64 * u64::from(output) / u64::from(rate);
            assert!(resampled <= (MAX_OUTSTANDING_SAMPLES / 4) as u64);
            assert!(limits.soft <= limits.hard);
        }
    }

    #[test]
    fn impossible_wav_rates_fail_before_resampling_or_duration_conversion() {
        let chunk = RawAudioChunk {
            index: 0,
            start_secs: 0.0,
            end_secs: 1.0,
            mono_samples: vec![0.1; 1000],
            source_sample_rate: 1000,
            target_sample_rate: 0,
            peak_rms: 0.1,
        };
        assert!(matches!(
            chunk.encode_wav(),
            Err(AudioError::EncodeError(_))
        ));
        let huge_rate = RawAudioChunk {
            target_sample_rate: u32::MAX,
            ..chunk
        };
        assert!(matches!(
            huge_rate.encode_wav(),
            Err(AudioError::EncodeError(_))
        ));
        assert!(encode_mono_wav_i16(&[0.0], u32::MAX).is_err());
    }

    #[test]
    fn disconnected_spooler_stops_capture_and_reports_unwritten_audio() {
        let (capture, callback, _levels, chunks) = test_chunked_capture();
        feed_sound(&callback, 1_000);
        drop(chunks);
        feed_sound(&callback, 2 * callback.params.hard_chunk_samples);
        assert!(capture.buffer_limit_hit());
        drop(callback);
        let summary = capture.stop();
        assert_eq!(summary.active_secs, 1.0);
        assert_eq!(summary.lost_secs, 1.0);
    }

    #[test]
    fn chunk_buffers_keep_their_capacity_and_are_reused_across_hand_overs() {
        let (capture, callback, _levels, mut chunks) = test_chunked_capture();
        let capacity = callback.params.buffer_capacity;
        let chunk_len = callback.params.hard_chunk_samples;
        assert!(capacity >= chunk_len);
        let active = |cb: &ChunkCallback| {
            let st = cb.state.lock().unwrap();
            (st.buffer.as_ptr() as usize, st.buffer.capacity())
        };

        // The spooler hands each emptied buffer back, as `spawn_live_chunk_pipeline` does.
        let mut active_buffers = std::collections::HashSet::new();
        for round in 0..5 {
            for _ in 0..chunk_len / 100 {
                callback.ingest(&[0.5_f32; 100], |s| s);
                assert!(active(&callback).1 >= capacity, "round {round}");
            }
            let chunk = chunks.chunks.try_recv().expect("one chunk per round");
            assert_eq!(chunk.mono_samples.len(), chunk_len);
            chunks.recycle(chunk.mono_samples);
            active_buffers.insert(active(&callback).0);
        }
        assert_eq!(
            active_buffers.len(),
            2,
            "the active buffer and the spare must alternate instead of new allocations"
        );

        // When the spooler has returned nothing, the replacement still starts at full capacity.
        for _ in 0..3 {
            feed_sound(&callback, chunk_len);
            assert!(chunks.chunks.try_recv().is_ok());
            assert!(active(&callback).1 >= capacity);
        }
        drop(callback);
        capture.cancel();
    }

    #[test]
    fn find_quietest_split_terminates_at_tiny_window() {
        let samples = vec![0.1_f32; 64];
        let idx = find_quietest_split(&samples, 10, 50, 1);
        assert!((10..=50).contains(&idx));
    }

    #[test]
    fn extreme_sample_rates_are_rejected_for_wav_and_bounded_in_resampler() {
        assert!(resample_for_wav(&[0.0; 8], u32::MAX, 16_000).is_err());
        let out = resample_linear(&[0.25_f32; 4], u32::MAX, 1);
        assert_eq!(out.len(), 1);
    }
}
