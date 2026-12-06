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

#[derive(Debug, Error)]
pub enum AudioError {
    #[error("no audio input device (microphone) found")]
    NoInputDevice,

    #[error("audio input device `{name}` not found (available: {available})")]
    DeviceNotFound { name: String, available: String },

    #[error("failed to query microphone configuration: {0}")]
    ConfigError(String),

    #[error("failed to open audio input stream: {0}")]
    StreamError(String),

    #[error("failed to encode WAV audio: {0}")]
    EncodeError(String),

    #[error("failed to read audio file {path}: {source}")]
    ReadFile {
        path: String,
        #[source]
        source: std::io::Error,
    },

    #[error("no audio samples were captured")]
    EmptyCapture,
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
    pub truncated_by_limit: bool,
}

impl RawCapturedAudio {
    pub fn into_wav_result(self) -> Result<AudioCaptureResult, AudioError> {
        if self.mono_samples.is_empty() {
            if let Some(msg) = self.stream_error {
                return Err(AudioError::StreamError(msg));
            }
            return Err(AudioError::EmptyCapture);
        }

        let resampled = resample_linear(
            &self.mono_samples,
            self.source_sample_rate,
            self.target_sample_rate,
        );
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
    pub fn into_wav_result(self) -> Result<AudioCaptureResult, AudioError> {
        if self.mono_samples.is_empty() {
            return Err(AudioError::EmptyCapture);
        }
        let resampled = resample_linear(
            &self.mono_samples,
            self.source_sample_rate,
            self.target_sample_rate,
        );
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
            truncated_by_limit: false,
        })
    }
}

/// Pre-encoded 16 kHz mono WAV chunk produced by splitting a long WAV audio file.
#[derive(Debug, Clone)]
pub struct EncodedAudioChunk {
    pub index: usize,
    pub start_secs: f64,
    pub end_secs: f64,
    pub peak_rms: f32,
    pub wav_bytes: Vec<u8>,
}

/// Bounded-memory streaming microphone capture for long meetings.
/// Emits silence-aligned `RawAudioChunk` segments while streaming live ~30 Hz `AudioLevel` telemetry.
pub struct ChunkedAudioCapture {
    stream: Option<Stream>,
    state: Arc<Mutex<ChunkIngestState>>,
    paused: Arc<AtomicBool>,
    limit_hit: Arc<AtomicBool>,
    stream_error: Arc<Mutex<Option<String>>>,
    chunk_tx: Option<mpsc::Sender<RawAudioChunk>>,
    source_sample_rate: u32,
    target_sample_rate: u32,
    pub device_name: String,
}

struct ChunkIngestState {
    buffer: Vec<f32>,
    spare_buffer: Vec<f32>,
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
    ) -> Result<
        (
            Self,
            mpsc::UnboundedReceiver<AudioLevel>,
            mpsc::Receiver<RawAudioChunk>,
        ),
        AudioError,
    > {
        let host = cpal::default_host();
        let (device, device_name) = select_input_device(&host, preferred_device)?;

        let default_cfg = device
            .default_input_config()
            .map_err(|e| AudioError::ConfigError(e.to_string()))?;
        let sample_format = default_cfg.sample_format();
        let channels = default_cfg.channels() as usize;
        let source_sample_rate = default_cfg.sample_rate();
        let stream_config: cpal::StreamConfig = default_cfg.into();

        let effective_target_sr = if target_sample_rate == 0 {
            16_000
        } else {
            target_sample_rate.max(MIN_AUDIO_SAMPLE_RATE)
        };
        let clamped_chunk_secs = chunk_secs.max(15);
        let soft_chunk_samples =
            (source_sample_rate as usize).saturating_mul(clamped_chunk_secs as usize);
        let hard_chunk_samples =
            (source_sample_rate as usize).saturating_mul((clamped_chunk_secs + 15) as usize);
        let quiet_trigger_frames = ((source_sample_rate as f32) * 0.35).max(1.0) as usize;
        let max_total_samples = max_duration
            .map(|d| (source_sample_rate as u64).saturating_mul(d.as_secs().max(1)))
            .unwrap_or(u64::MAX);

        let initial_cap = hard_chunk_samples.min((source_sample_rate as usize).saturating_mul(195));
        let state = Arc::new(Mutex::new(ChunkIngestState {
            buffer: Vec::with_capacity(initial_cap),
            spare_buffer: Vec::with_capacity(initial_cap),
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
        let stream_error = Arc::new(Mutex::new(None::<String>));
        let started_at = Instant::now();
        let (level_tx, level_rx) = mpsc::unbounded_channel();
        let (chunk_tx, chunk_rx) = mpsc::channel(16);

        let err_slot = Arc::clone(&stream_error);
        let err_fn = move |err: cpal::StreamError| {
            if let Ok(mut guard) = err_slot.lock() {
                *guard = Some(err.to_string());
            }
        };

        let emit_interval_frames = ((source_sample_rate as f32) / 30.0).max(1.0) as usize;
        let params = ChunkCallbackParams {
            channels,
            source_sample_rate,
            target_sample_rate: effective_target_sr,
            soft_chunk_samples,
            hard_chunk_samples,
            quiet_trigger_frames,
            max_total_samples,
            emit_interval_frames,
            started_at,
        };

        macro_rules! build_chunk_stream {
            ($sample_ty:ty, $conv:expr) => {{
                let state_cb = Arc::clone(&state);
                let paused_cb = Arc::clone(&paused);
                let limit_cb = Arc::clone(&limit_hit);
                let level_cb = level_tx.clone();
                let chunk_cb = chunk_tx.clone();
                let params_cb = params;
                device
                    .build_input_stream(
                        &stream_config,
                        move |data: &[$sample_ty], _| {
                            ingest_chunked_interleaved(
                                data, $conv, &params_cb, &state_cb, &paused_cb, &limit_cb,
                                &level_cb, &chunk_cb,
                            );
                        },
                        err_fn,
                        None,
                    )
                    .map_err(|e| AudioError::StreamError(e.to_string()))?
            }};
        }

        let stream = match sample_format {
            SampleFormat::F32 => build_chunk_stream!(f32, |s| s),
            SampleFormat::F64 => build_chunk_stream!(f64, |s| s as f32),
            SampleFormat::I16 => build_chunk_stream!(i16, |s| (s as f32) / (i16::MAX as f32)),
            SampleFormat::U16 => {
                build_chunk_stream!(u16, |s| ((s as f32) - 32768.0) / 32768.0)
            }
            SampleFormat::U8 => build_chunk_stream!(u8, |s| ((s as f32) - 128.0) / 128.0),
            SampleFormat::I24 => build_chunk_stream!(I24, |s: I24| s.to_sample::<f32>()),
            SampleFormat::I32 => build_chunk_stream!(i32, |s| (s as f32) / (i32::MAX as f32)),
            other => {
                return Err(AudioError::ConfigError(format!(
                    "unsupported sample format: {other:?}"
                )));
            }
        };

        stream
            .play()
            .map_err(|e| AudioError::StreamError(e.to_string()))?;

        Ok((
            Self {
                stream: Some(stream),
                state,
                paused,
                limit_hit,
                stream_error,
                chunk_tx: Some(chunk_tx),
                source_sample_rate,
                target_sample_rate: effective_target_sr,
                device_name,
            },
            level_rx,
            chunk_rx,
        ))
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
        self.stream_error.lock().ok().and_then(|g| g.clone())
    }

    pub fn active_recorded_secs(&self) -> f64 {
        let samples = self
            .state
            .lock()
            .map(|s| s.total_active_samples)
            .unwrap_or(0);
        (samples as f64) / (self.source_sample_rate.max(1) as f64)
    }

    /// Stop recording, flush any remaining buffered samples into the chunk channel, and close it.
    /// Returns `(total_active_secs, truncated_by_limit, stream_error)`.
    pub fn stop(mut self) -> (f64, bool, Option<String>) {
        self.stream.take();
        let err = self.stream_error();
        let truncated = self.limit_hit.load(Ordering::Relaxed);
        let sr = self.source_sample_rate.max(1) as f64;
        let total_secs = if let Ok(mut st) = self.state.lock() {
            let secs = (st.total_active_samples as f64) / sr;
            if !st.buffer.is_empty() {
                let mono_samples = std::mem::take(&mut st.buffer);
                let start_secs = (st.chunk_start_samples as f64) / sr;
                let end_secs = (st.total_active_samples as f64) / sr;
                let index = st.chunk_index;
                let peak_rms = st.chunk_peak_rms;
                st.chunk_index += 1;
                st.chunk_start_samples = st.total_active_samples;
                st.chunk_peak_rms = 0.0;
                if let Some(ref tx) = self.chunk_tx {
                    let _ = tx.blocking_send(RawAudioChunk {
                        index,
                        start_secs,
                        end_secs,
                        mono_samples,
                        source_sample_rate: self.source_sample_rate,
                        target_sample_rate: self.target_sample_rate,
                        peak_rms,
                    });
                }
            }
            secs
        } else {
            0.0
        };
        // Drop sender so background chunk worker drains and exits cleanly.
        self.chunk_tx.take();
        (total_secs, truncated, err)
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
    quiet_trigger_frames: usize,
    max_total_samples: u64,
    emit_interval_frames: usize,
    started_at: Instant,
}

#[allow(clippy::too_many_arguments)]
fn ingest_chunked_interleaved<T: Copy>(
    interleaved: &[T],
    to_f32: impl Fn(T) -> f32,
    params: &ChunkCallbackParams,
    state: &Arc<Mutex<ChunkIngestState>>,
    paused: &Arc<AtomicBool>,
    limit_hit: &Arc<AtomicBool>,
    level_tx: &mpsc::UnboundedSender<AudioLevel>,
    chunk_tx: &mpsc::Sender<RawAudioChunk>,
) {
    let ch = params.channels.max(1);
    let frames = interleaved.len() / ch;
    if frames == 0 {
        return;
    }

    let is_paused = paused.load(Ordering::Relaxed);
    let Ok(mut st) = state.try_lock() else {
        return;
    };

    let mut sum_sq = 0.0_f64;
    let mut peak = 0.0_f32;

    if !is_paused && !limit_hit.load(Ordering::Relaxed) {
        let remaining = params
            .max_total_samples
            .saturating_sub(st.total_active_samples) as usize;
        let to_take = frames.min(remaining);
        if to_take < frames {
            limit_hit.store(true, Ordering::Relaxed);
        }
        st.buffer.reserve(to_take);
        for frame in interleaved.chunks_exact(ch).take(to_take) {
            let mut sum = 0.0_f32;
            for &sample in frame {
                sum += to_f32(sample);
            }
            let clamped = (sum / (ch as f32)).clamp(-1.0, 1.0);
            st.buffer.push(clamped);
            sum_sq += (clamped as f64) * (clamped as f64);
            let a = clamped.abs();
            if a > peak {
                peak = a;
            }
        }
        st.total_active_samples = st.total_active_samples.saturating_add(to_take as u64);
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

        let _ = level_tx.send(AudioLevel {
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
        let sr = params.source_sample_rate.max(1) as f64;
        // Swap with preallocated spare buffer so the audio callback avoids multi-MB reallocs.
        let st_ref = &mut *st;
        let mut mono_samples = Vec::new();
        std::mem::swap(&mut mono_samples, &mut st_ref.buffer);
        std::mem::swap(&mut st_ref.buffer, &mut st_ref.spare_buffer);
        st_ref.buffer.clear();
        let start_secs = (st.chunk_start_samples as f64) / sr;
        let end_secs = (st.total_active_samples as f64) / sr;
        let index = st.chunk_index;
        let peak_rms = st.chunk_peak_rms;
        st.chunk_index += 1;
        st.chunk_start_samples = st.total_active_samples;
        st.chunk_peak_rms = 0.0;
        st.quiet_run_frames = 0;

        let _ = chunk_tx.try_send(RawAudioChunk {
            index,
            start_secs,
            end_secs,
            mono_samples,
            source_sample_rate: params.source_sample_rate,
            target_sample_rate: params.target_sample_rate,
            peak_rms,
        });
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
    let src_rate = spec.sample_rate.max(1);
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

    let chunk_secs = target_chunk_secs.max(15) as usize;
    let src_soft_len = (src_rate as usize).saturating_mul(chunk_secs);
    let src_window_len = (src_rate as usize).saturating_mul(15);
    let src_flush_threshold = src_soft_len.saturating_add(src_window_len);
    let src_step = ((src_rate as usize) / 5).max(1);

    let mut mono_buf: Vec<f32> =
        Vec::with_capacity(src_flush_threshold.min((src_rate as usize) * 200));
    let mut total_src_frames: u64 = 0;
    let mut chunk_start_frame: u64 = 0;
    let mut chunk_index: usize = 0;

    let mut flush_chunk = |slice: &[f32], start_frame: u64, idx: usize| -> Result<(), AudioError> {
        let resampled = resample_linear(slice, src_rate, dst_rate);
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
/// silence-aware chunks of approximately `target_chunk_secs` (capped at `+15s` search window).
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
    stream_error: Arc<Mutex<Option<String>>>,
    pub device_name: String,
}

impl AudioCapture {
    /// Start capturing audio immediately from the default (or configured) microphone.
    /// Streams live ~30 Hz RMS amplitude telemetry into the returned channel.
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
            .map(|d| (source_sample_rate as u64).saturating_mul(d.as_secs().max(1)) as usize)
            .unwrap_or(usize::MAX);

        let samples = Arc::new(Mutex::new(Vec::<f32>::with_capacity(
            initial_cap.min(max_samples),
        )));
        let paused = Arc::new(AtomicBool::new(false));
        let limit_hit = Arc::new(AtomicBool::new(false));
        let first_audio_ms = Arc::new(AtomicU64::new(u64::MAX));
        let peak_rms = Arc::new(Mutex::new(0.0_f32));
        let stream_error = Arc::new(Mutex::new(None::<String>));
        let started_at = Instant::now();
        let (level_tx, level_rx) = mpsc::unbounded_channel();

        let err_slot = Arc::clone(&stream_error);
        let err_fn = move |err: cpal::StreamError| {
            if let Ok(mut guard) = err_slot.lock() {
                *guard = Some(err.to_string());
            }
        };

        let samples_cb = Arc::clone(&samples);
        let paused_cb = Arc::clone(&paused);
        let limit_cb = Arc::clone(&limit_hit);
        let first_cb = Arc::clone(&first_audio_ms);
        let peak_cb = Arc::clone(&peak_rms);

        // Emit RMS telemetry roughly every 33ms (~30 Hz).
        let emit_interval_frames = ((source_sample_rate as f32) / 30.0).max(1.0) as usize;
        let accum = Arc::new(Mutex::new((0.0_f64, 0.0_f32, 0usize)));

        let stream = match sample_format {
            SampleFormat::F32 => {
                let accum_cb = Arc::clone(&accum);
                device
                    .build_input_stream(
                        &stream_config,
                        move |data: &[f32], _| {
                            ingest_interleaved(
                                data,
                                |s| s,
                                channels,
                                max_samples,
                                &samples_cb,
                                &paused_cb,
                                &limit_cb,
                                &first_cb,
                                &peak_cb,
                                &accum_cb,
                                emit_interval_frames,
                                started_at,
                                &level_tx,
                            );
                        },
                        err_fn,
                        None,
                    )
                    .map_err(|e| AudioError::StreamError(e.to_string()))?
            }
            SampleFormat::F64 => {
                let accum_cb = Arc::clone(&accum);
                device
                    .build_input_stream(
                        &stream_config,
                        move |data: &[f64], _| {
                            ingest_interleaved(
                                data,
                                |s| s as f32,
                                channels,
                                max_samples,
                                &samples_cb,
                                &paused_cb,
                                &limit_cb,
                                &first_cb,
                                &peak_cb,
                                &accum_cb,
                                emit_interval_frames,
                                started_at,
                                &level_tx,
                            );
                        },
                        err_fn,
                        None,
                    )
                    .map_err(|e| AudioError::StreamError(e.to_string()))?
            }
            SampleFormat::I16 => {
                let accum_cb = Arc::clone(&accum);
                device
                    .build_input_stream(
                        &stream_config,
                        move |data: &[i16], _| {
                            ingest_interleaved(
                                data,
                                |s| (s as f32) / (i16::MAX as f32),
                                channels,
                                max_samples,
                                &samples_cb,
                                &paused_cb,
                                &limit_cb,
                                &first_cb,
                                &peak_cb,
                                &accum_cb,
                                emit_interval_frames,
                                started_at,
                                &level_tx,
                            );
                        },
                        err_fn,
                        None,
                    )
                    .map_err(|e| AudioError::StreamError(e.to_string()))?
            }
            SampleFormat::U16 => {
                let accum_cb = Arc::clone(&accum);
                device
                    .build_input_stream(
                        &stream_config,
                        move |data: &[u16], _| {
                            ingest_interleaved(
                                data,
                                |s| ((s as f32) - 32768.0) / 32768.0,
                                channels,
                                max_samples,
                                &samples_cb,
                                &paused_cb,
                                &limit_cb,
                                &first_cb,
                                &peak_cb,
                                &accum_cb,
                                emit_interval_frames,
                                started_at,
                                &level_tx,
                            );
                        },
                        err_fn,
                        None,
                    )
                    .map_err(|e| AudioError::StreamError(e.to_string()))?
            }
            SampleFormat::U8 => {
                let accum_cb = Arc::clone(&accum);
                device
                    .build_input_stream(
                        &stream_config,
                        move |data: &[u8], _| {
                            ingest_interleaved(
                                data,
                                |s| ((s as f32) - 128.0) / 128.0,
                                channels,
                                max_samples,
                                &samples_cb,
                                &paused_cb,
                                &limit_cb,
                                &first_cb,
                                &peak_cb,
                                &accum_cb,
                                emit_interval_frames,
                                started_at,
                                &level_tx,
                            );
                        },
                        err_fn,
                        None,
                    )
                    .map_err(|e| AudioError::StreamError(e.to_string()))?
            }
            SampleFormat::I24 => {
                let accum_cb = Arc::clone(&accum);
                device
                    .build_input_stream(
                        &stream_config,
                        move |data: &[I24], _| {
                            ingest_interleaved(
                                data,
                                |s: I24| s.to_sample::<f32>(),
                                channels,
                                max_samples,
                                &samples_cb,
                                &paused_cb,
                                &limit_cb,
                                &first_cb,
                                &peak_cb,
                                &accum_cb,
                                emit_interval_frames,
                                started_at,
                                &level_tx,
                            );
                        },
                        err_fn,
                        None,
                    )
                    .map_err(|e| AudioError::StreamError(e.to_string()))?
            }
            SampleFormat::I32 => {
                let accum_cb = Arc::clone(&accum);
                device
                    .build_input_stream(
                        &stream_config,
                        move |data: &[i32], _| {
                            ingest_interleaved(
                                data,
                                |s| (s as f32) / (i32::MAX as f32),
                                channels,
                                max_samples,
                                &samples_cb,
                                &paused_cb,
                                &limit_cb,
                                &first_cb,
                                &peak_cb,
                                &accum_cb,
                                emit_interval_frames,
                                started_at,
                                &level_tx,
                            );
                        },
                        err_fn,
                        None,
                    )
                    .map_err(|e| AudioError::StreamError(e.to_string()))?
            }
            other => {
                return Err(AudioError::ConfigError(format!(
                    "unsupported sample format: {other:?}"
                )));
            }
        };

        stream
            .play()
            .map_err(|e| AudioError::StreamError(e.to_string()))?;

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
                stream_error,
                device_name,
            },
            level_rx,
        ))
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
        self.stream_error.lock().ok().and_then(|g| g.clone())
    }

    /// Stop microphone capture and return raw mono PCM with zero buffer copy (`mem::take`).
    pub fn stop_raw(mut self) -> Result<RawCapturedAudio, AudioError> {
        // Drop stream first so callback stops mutating buffer cleanly.
        self.stream.take();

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
            truncated_by_limit: self.limit_hit.load(Ordering::Relaxed),
        })
    }

    /// Stop microphone capture and encode buffered PCM samples into a 16 kHz mono 16-bit WAV.
    pub fn stop(self) -> Result<AudioCaptureResult, AudioError> {
        self.stop_raw()?.into_wav_result()
    }

    /// Cancel capture without encoding audio.
    pub fn cancel(mut self) {
        self.stream.take();
    }
}

/// Convert, downmix, and append interleaved samples directly without intermediate Vec allocation.
#[allow(clippy::too_many_arguments)]
fn ingest_interleaved<T: Copy>(
    interleaved: &[T],
    to_f32: impl Fn(T) -> f32,
    channels: usize,
    max_samples: usize,
    samples_buf: &Arc<Mutex<Vec<f32>>>,
    paused: &Arc<AtomicBool>,
    limit_hit: &Arc<AtomicBool>,
    first_audio_ms: &Arc<AtomicU64>,
    peak_rms_global: &Arc<Mutex<f32>>,
    accum: &Arc<Mutex<(f64, f32, usize)>>,
    emit_interval_frames: usize,
    started_at: Instant,
    level_tx: &mpsc::UnboundedSender<AudioLevel>,
) {
    let ch = channels.max(1);
    let frames = interleaved.len() / ch;
    if frames == 0 {
        return;
    }

    if first_audio_ms.load(Ordering::Relaxed) == u64::MAX {
        let elapsed_ms = started_at.elapsed().as_millis() as u64;
        let _ = first_audio_ms.compare_exchange(
            u64::MAX,
            elapsed_ms,
            Ordering::Relaxed,
            Ordering::Relaxed,
        );
    }

    let is_paused = paused.load(Ordering::Relaxed);
    let mut sum_sq = 0.0_f64;
    let mut peak = 0.0_f32;

    if !is_paused
        && !limit_hit.load(Ordering::Relaxed)
        && let Ok(mut guard) = samples_buf.lock()
    {
        let remaining = max_samples.saturating_sub(guard.len());
        let to_take = frames.min(remaining);
        if to_take < frames {
            limit_hit.store(true, Ordering::Relaxed);
        }
        guard.reserve(to_take);
        for frame in interleaved.chunks_exact(ch).take(to_take) {
            let mut sum = 0.0_f32;
            for &sample in frame {
                sum += to_f32(sample);
            }
            let clamped = (sum / (ch as f32)).clamp(-1.0, 1.0);
            guard.push(clamped);
            sum_sq += (clamped as f64) * (clamped as f64);
            let a = clamped.abs();
            if a > peak {
                peak = a;
            }
        }
    }

    if let Ok(mut acc) = accum.lock() {
        acc.0 += sum_sq;
        if peak > acc.1 {
            acc.1 = peak;
        }
        acc.2 += frames;
        if acc.2 >= emit_interval_frames {
            let rms = if is_paused || acc.2 == 0 {
                0.0
            } else {
                (acc.0 / (acc.2 as f64)).sqrt() as f32
            };
            let chunk_peak = if is_paused { 0.0 } else { acc.1 };
            acc.0 = 0.0;
            acc.1 = 0.0;
            acc.2 = 0;

            if let Ok(mut global_peak) = peak_rms_global.lock()
                && rms > *global_peak
            {
                *global_peak = rms;
            }

            // If the receiver was dropped (headless toggle mode), send() is an instant no-op.
            let _ = level_tx.send(AudioLevel {
                rms,
                peak: chunk_peak,
                paused: is_paused,
                elapsed: started_at.elapsed(),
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

/// Probe microphone access and live signal amplitude adaptively (for `taskvoice doctor`).
///
/// Built-in / USB mics finish quickly (~250 ms once non-silent signal is detected), while
/// Bluetooth HFP headsets (e.g. WH-1000XM5, AirPods) are given up to `max_duration` to
/// finish switching from A2DP playback to active microphone capture.
pub fn probe_microphone(
    preferred_device: Option<&str>,
    max_duration: Duration,
) -> Result<(String, f32, usize), AudioError> {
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

    let result = capture.stop()?;
    if result.peak_rms > max_rms {
        max_rms = result.peak_rms;
    }
    Ok((device_name, max_rms, frames_received.max(1)))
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

/// Resample mono `f32` audio from `src_rate` to `dst_rate`.
///
/// Uses a precomputed 3-lobe Hann-windowed sinc FIR table when downsampling (`src_rate > dst_rate`)
/// — eliminating all runtime `sin`/`cos` calls from the inner loop while providing >25 dB
/// anti-aliasing attenuation above Nyquist — and linear interpolation when upsampling.
pub fn resample_linear(input: &[f32], src_rate: u32, dst_rate: u32) -> Vec<f32> {
    if input.is_empty() || src_rate == 0 || dst_rate == 0 || src_rate == dst_rate {
        return input.to_vec();
    }

    let ratio = (src_rate as f64) / (dst_rate as f64);
    let out_len = ((input.len() as f64) / ratio).round().max(1.0) as usize;
    let mut out = Vec::with_capacity(out_len);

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
            // Polyphase 64-entry LUT for fractional ratios (e.g. 44.1 kHz -> 16 kHz): zero inner trig.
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
        // Split should land inside the 16..18s silence gap!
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

    #[test]
    fn find_quietest_split_terminates_at_tiny_window() {
        let samples = vec![0.1_f32; 64];
        let idx = find_quietest_split(&samples, 10, 50, 1);
        assert!((10..=50).contains(&idx));
    }
}
