//! Meeting capture in bounded memory: the audio callback cuts the stream into silence-aligned
//! chunks and hands each to the spooler through a bounded channel, reusing spent buffers.

// Without the `microphone` feature no stream ever calls the recording callbacks.
#![cfg_attr(not(feature = "microphone"), allow(dead_code))]

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::sync::mpsc;

use super::AudioError;
use super::capture::{AudioCaptureResult, AudioLevel, InputSink, StreamErrorState, append_mono};
use super::device::{InputDevice, InputStream};
use super::mix::{MixingSink, SystemAudio, SystemFeed, SystemSink};
use super::wav::{encode_mono_wav_i16, resample_for_wav};
use crate::config::MIN_AUDIO_SAMPLE_RATE;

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
            peak_rms: self.peak_rms,
            first_audio_ms: None,
            stream_error: None,
            microphone_lost: false,
            truncated_by_limit: false,
        })
    }
}

/// Maximum queue depth. Large chunks use fewer slots to stay within the PCM budget.
const CHUNK_HANDOFF_SLOTS: usize = 16;

/// At most 512 MiB of live mono f32 samples across the active buffer, queued chunks and
/// the chunk being written by the spooler. Encoding and transcription have separate buffers.
const MAX_OUTSTANDING_SAMPLES: usize = 512 * 1024 * 1024 / size_of::<f32>();

pub(super) struct ChunkLimits {
    pub(super) soft: usize,
    pub(super) hard: usize,
    handoff_slots: usize,
}

impl ChunkLimits {
    pub(super) fn new(rate: u32, output_rate: u32, chunk_secs: u64) -> Self {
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
    /// The microphone stopped working, ending the recording early.
    pub microphone_lost: bool,
    /// The spooler fell behind at least once; audio was held in memory until it caught up.
    pub handoff_overrun: bool,
    /// Recording stopped early because the disk spooler could not accept more audio.
    pub buffer_limit_hit: bool,
    /// Seconds of audio that could not be handed to the spooler at all.
    pub lost_secs: f64,
    /// With system audio mixed in: whether any sound came from the computer.
    pub system_audio_heard: Option<bool>,
    /// With system audio mixed in: the last error its stream reported.
    pub system_audio_error: Option<String>,
}

/// Bounded-memory streaming microphone capture for long meetings.
///
/// A chunk is handed over once it is at least `chunk_secs` (minimum 15) long and the input has
/// been quiet for 0.35 s, or at `chunk_secs + 15` s, subject to the live PCM budget.
/// A temporary disk stall may extend a chunk up to twice that length. An [`AudioLevel`] is sent for
/// every 1/30 s of input frames (at most one per callback).
pub struct ChunkedAudioCapture {
    /// The microphone's name, for the user.
    pub device_name: String,
    stream: Option<InputStream>,
    /// What the computer plays, mixed in (`meeting --system-audio`).
    system: Option<SystemAudio>,
    state: Arc<Mutex<ChunkIngestState>>,
    paused: Arc<AtomicBool>,
    limit_hit: Arc<AtomicBool>,
    handoff: Arc<HandoffStatus>,
    stream_errors: Arc<StreamErrorState>,
    chunk_tx: Option<mpsc::Sender<RawAudioChunk>>,
    source_sample_rate: u32,
    target_sample_rate: u32,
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
        let device = InputDevice::open(preferred_device)?;
        let (mut capture, callback, level_rx, chunks) = Self::without_stream(
            device.channels(),
            device.sample_rate(),
            target_sample_rate,
            chunk_secs,
            max_duration,
        );

        capture.device_name = device.name().to_string();
        let stream = device.start(Arc::clone(&capture.stream_errors), callback)?;
        capture.stream = Some(stream);

        Ok((capture, level_rx, chunks))
    }

    /// [`Self::start`], mixing in what the computer plays (see `mix`): on macOS the output
    /// `system_device` names (else the default output) through a loopback, or the input of a
    /// named device that has one (a loopback device such as BlackHole); elsewhere the input
    /// `system_device` names (a monitor of the output). The microphone is the clock; the system
    /// side's errors never end the recording.
    pub fn start_with_system_audio(
        preferred_device: Option<&str>,
        system_device: Option<&str>,
        target_sample_rate: u32,
        chunk_secs: u64,
        max_duration: Option<Duration>,
    ) -> Result<(Self, mpsc::UnboundedReceiver<AudioLevel>, ChunkReceiver), AudioError> {
        let device = InputDevice::open(preferred_device)?;
        let (system, source) = InputDevice::open_system_output(system_device, device.name())?;
        let (mut capture, callback, level_rx, chunks) = Self::without_stream(
            1,
            device.sample_rate(),
            target_sample_rate,
            chunk_secs,
            max_duration,
        );
        let feed = SystemFeed::new(system.sample_rate());
        let errors = Arc::new(StreamErrorState::default());
        let sink = SystemSink::new(Arc::clone(&feed), system.channels());
        let system_stream = system
            .start(Arc::clone(&errors), sink)
            .map_err(|err| AudioError::SystemAudio(err.to_string()))?;
        let mixing = MixingSink::new(
            callback,
            Arc::clone(&feed),
            device.channels(),
            device.sample_rate(),
        );
        capture.device_name = device.name().to_string();
        let stream = device.start(Arc::clone(&capture.stream_errors), mixing)?;
        capture.stream = Some(stream);
        capture.system = Some(SystemAudio {
            _stream: system_stream,
            source,
            feed,
            errors,
        });
        Ok((capture, level_rx, chunks))
    }

    /// With system audio mixed in, for how many seconds it has been silent: nothing but exact
    /// zeros (what an app gets that may not record it), or nothing at all.
    pub fn system_audio_silent_secs(&self) -> Option<f64> {
        self.system.as_ref().map(|system| system.feed.silent_secs())
    }

    /// Where the system audio comes from, for the user (`the output \`Speakers\``).
    pub fn system_audio_source(&self) -> Option<&str> {
        self.system.as_ref().map(|system| system.source.as_str())
    }

    /// The last error the system audio stream reported, if any.
    pub fn system_audio_error(&self) -> Option<String> {
        self.system
            .as_ref()
            .and_then(|system| system.errors.message())
    }

    /// The capture's state, channels and audio callback without an audio device: [`Self::start`]
    /// attaches the callback to the input stream, tests feed it samples directly.
    pub(crate) fn without_stream(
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
            },
            state: Arc::clone(&state),
            paused: Arc::clone(&paused),
            limit_hit: Arc::clone(&limit_hit),
            handoff: Arc::clone(&handoff),
            level_tx,
            chunk_tx: chunk_tx.clone(),
        };
        let capture = Self {
            device_name: "the microphone".to_string(),
            stream: None,
            system: None,
            state,
            paused,
            limit_hit,
            handoff,
            stream_errors: Arc::new(StreamErrorState::default()),
            chunk_tx: Some(chunk_tx),
            source_sample_rate,
            target_sample_rate: effective_target_sr,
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

    /// Report that the microphone disappeared, as the input stream's error callback would.
    #[cfg(test)]
    pub(crate) fn report_microphone_lost_for_tests(&self) {
        self.stream_errors
            .record(super::capture::LOST_FOR_TESTS.to_string(), true);
    }

    #[cfg(test)]
    pub fn active_recorded_secs(&self) -> f64 {
        let samples = self.handoff.recorded_samples.load(Ordering::Relaxed);
        (samples as f64) / (self.source_sample_rate.max(1) as f64)
    }

    /// Stop recording, hand the remaining samples to the spooler as the last chunk, and close the
    /// chunk channel. The last slot is reserved so stopping never waits for disk space.
    pub fn stop(mut self) -> ChunkedCaptureSummary {
        self.stream.take();
        // The system side stops when its stream is dropped, at the end of the closure.
        let system = self
            .system
            .take()
            .map(|system| (system.feed.heard(), system.errors.message()));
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
            system_audio_heard: system.as_ref().map(|(heard, _)| *heard),
            system_audio_error: system.and_then(|(_, error)| error),
        }
    }

    /// Cancel capture without emitting the remaining tail.
    pub fn cancel(mut self) {
        self.stream.take();
        self.system.take();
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
                duration: super::capture::frames_duration(
                    interval_frames,
                    params.source_sample_rate,
                ),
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

impl InputSink for ChunkCallback {
    fn on_input<T: Copy>(&mut self, data: &[T], to_f32: impl Fn(T) -> f32) {
        self.ingest(data, to_f32);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A chunked capture at 1 kHz with 15 s chunks: chunks are handed over every 30 000 samples
    /// of continuous sound.
    fn test_chunked_capture() -> (
        ChunkedAudioCapture,
        ChunkCallback,
        mpsc::UnboundedReceiver<AudioLevel>,
        ChunkReceiver,
    ) {
        ChunkedAudioCapture::without_stream(1, 1_000, 8_000, 15, None)
    }

    /// Feed `samples` of continuous sound to the callback in 100-sample blocks.
    fn feed_sound(callback: &ChunkCallback, samples: usize) {
        let block = [0.5_f32; 100];
        for _ in 0..samples / block.len() {
            callback.ingest(&block, |s| s);
        }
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
}
