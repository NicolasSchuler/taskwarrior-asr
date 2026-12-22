//! Recording a single capture: the whole recording in memory, its levels for the waveform, and
//! the microphone probe `doctor` runs. The device itself is opened through `super::device`.

// Without the `microphone` feature no stream ever calls the recording callbacks.
#![cfg_attr(not(feature = "microphone"), allow(dead_code))]

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::sync::mpsc;

use super::AudioError;
use super::device::{InputDevice, InputStream};
use super::wav::{encode_mono_wav_i16, resample_for_wav};
use crate::config::MIN_AUDIO_SAMPLE_RATE;

/// The message the test hooks record for a lost microphone.
#[cfg(test)]
pub(super) const LOST_FOR_TESTS: &str = "The requested device is no longer available.";

/// Errors reported by a running input stream: the message to show, and whether any of them meant
/// the microphone is gone.
#[derive(Default)]
pub(super) struct StreamErrorState {
    message: Mutex<Option<String>>,
    microphone_lost: AtomicBool,
}

impl StreamErrorState {
    /// Called from the input stream's error callback with the error's text and whether it means
    /// the microphone is gone. Once the microphone is lost, later non-fatal errors do not replace
    /// the message that explains why.
    pub(super) fn record(&self, message: String, fatal: bool) {
        if !fatal && self.microphone_lost.load(Ordering::Acquire) {
            return;
        }
        if let Ok(mut guard) = self.message.lock() {
            *guard = Some(message);
        }
        if fatal {
            self.microphone_lost.store(true, Ordering::Release);
        }
    }

    pub(super) fn message(&self) -> Option<String> {
        self.message.lock().ok().and_then(|g| g.clone())
    }

    pub(super) fn microphone_lost(&self) -> bool {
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
    /// How much input this block covers (about 1/30 s, depending on the device's buffers).
    pub duration: Duration,
}

/// The length of `frames` frames at `rate` Hz.
pub(super) fn frames_duration(frames: usize, rate: u32) -> Duration {
    Duration::from_secs_f64(frames as f64 / f64::from(rate.max(1)))
}

#[derive(Debug, Clone)]
pub struct AudioCaptureResult {
    pub wav_bytes: Vec<u8>,
    pub duration: Duration,
    pub peak_rms: f32,
    pub first_audio_ms: Option<u64>,
    pub stream_error: Option<String>,
    /// The microphone stopped working, ending the recording early.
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
    /// The microphone stopped working during the recording, so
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
            peak_rms: self.peak_rms,
            first_audio_ms: self.first_audio_ms,
            stream_error: self.stream_error,
            microphone_lost: self.microphone_lost,
            truncated_by_limit: self.truncated_by_limit,
        })
    }
}

/// Active microphone capture handle. Drop or call `stop()` / `stop_raw()` to close the stream.
pub struct AudioCapture {
    stream: Option<InputStream>,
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
        let device = InputDevice::open(preferred_device)?;
        let device_name = device.name().to_string();
        let channels = device.channels();
        let source_sample_rate = device.sample_rate();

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
            sample_rate: source_sample_rate,
            emit_interval_frames: ((source_sample_rate as f32) / 30.0).max(1.0) as usize,
            started_at,
            level_tx,
            accum_sum_sq: 0.0,
            accum_peak: 0.0,
            accum_frames: 0,
        };
        let stream = device.start(Arc::clone(&stream_errors), callback)?;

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

    /// Report that the microphone disappeared, as the input stream's error callback would.
    #[cfg(test)]
    pub(crate) fn report_microphone_lost_for_tests(&self) {
        self.stream_errors.record(LOST_FOR_TESTS.to_string(), true);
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

    /// Cancel capture without encoding audio.
    pub fn cancel(mut self) {
        self.stream.take();
    }
}

/// A stream invokes exactly one callback. The callback owns its metering state.
pub(super) trait InputSink: Send + 'static {
    fn on_input<T: Copy>(&mut self, data: &[T], to_f32: impl Fn(T) -> f32);
}

/// Append complete frames without creating a temporary channel buffer. Return the sum of
/// squares and peak for metering over the same samples that were accepted for recording.
pub(super) fn append_mono<T: Copy>(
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
    /// The device's sample rate, for the length of each level block.
    sample_rate: u32,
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
            let duration = frames_duration(self.accum_frames, self.sample_rate);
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
                duration,
            });
        }
    }
}

/// The level blocks a recording at `rate` Hz would send for mono `samples`, fed through the
/// input callback ([`InputSink`]) in 10 ms buffers as a device delivers them.
#[cfg(test)]
pub(crate) fn levels_for_tests(samples: &[f32], rate: u32) -> Vec<AudioLevel> {
    let (level_tx, mut levels) = mpsc::unbounded_channel();
    let mut callback = NoteCallback {
        channels: 1,
        max_samples: usize::MAX,
        samples: Arc::new(Mutex::new(Vec::new())),
        paused: Arc::new(AtomicBool::new(false)),
        limit_hit: Arc::new(AtomicBool::new(false)),
        first_audio_ms: Arc::new(AtomicU64::new(u64::MAX)),
        peak_rms: Arc::new(Mutex::new(0.0)),
        sample_rate: rate,
        emit_interval_frames: ((rate as f32) / 30.0).max(1.0) as usize,
        started_at: Instant::now(),
        level_tx,
        accum_sum_sq: 0.0,
        accum_peak: 0.0,
        accum_frames: 0,
    };
    for buffer in samples.chunks((rate as usize / 100).max(1)) {
        callback.on_input(buffer, |s| s);
    }
    let mut out = Vec::new();
    while let Ok(level) = levels.try_recv() {
        out.push(level);
    }
    out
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_fatal_stream_error_marks_the_microphone_lost_and_keeps_its_message() {
        let state = StreamErrorState::default();
        state.record("Buffer underrun/overrun occurred.".into(), false);
        assert!(!state.microphone_lost());
        assert_eq!(
            state.message().as_deref(),
            Some("Buffer underrun/overrun occurred.")
        );

        state.record("The requested device is no longer available.".into(), true);
        state.record("Buffer underrun/overrun occurred.".into(), false);
        assert!(state.microphone_lost());
        assert!(
            state.message().unwrap().contains("no longer available"),
            "a later glitch must not replace why the microphone was lost"
        );

        let capture = AudioCapture::without_device_for_tests(vec![0.1; 1_600], 16_000);
        capture.report_microphone_lost_for_tests();
        assert!(capture.microphone_lost());
        let raw = capture.stop_raw().unwrap();
        assert!(raw.microphone_lost);
        assert_eq!(raw.mono_samples.len(), 1_600);

        let empty = AudioCapture::without_device_for_tests(Vec::new(), 16_000);
        empty.report_microphone_lost_for_tests();
        let err = empty.stop_raw().unwrap().into_wav_result().unwrap_err();
        assert!(matches!(err, AudioError::MicrophoneLost(_)), "{err}");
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
            sample_rate: 16_000,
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
}
