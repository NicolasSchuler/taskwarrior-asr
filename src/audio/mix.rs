//! What the computer plays, mixed into a meeting's microphone recording (`meeting
//! --system-audio`). Two input streams run side by side: the microphone and the system side (a
//! loopback of an output device, or a monitor input). Their clocks drift apart and either can
//! start late, go silent or deliver in uneven blocks, so the microphone is the clock:
//!
//! - [`SystemSink`] (the system stream's callback) downmixes to mono and appends to a shared
//!   buffer at the system side's own rate. It never waits: when the buffer is locked it keeps the
//!   samples for the next callback.
//! - [`MixingSink`] (the microphone stream's callback) downmixes the microphone to mono, takes as
//!   much of the system side as the microphone block lasts, resampled to the microphone's rate,
//!   adds it, and hands the mono mix to the recording's own sink. It never waits either: a locked
//!   buffer means no system sound for that block.
//! - [`Mixer`] does the arithmetic and holds the buffer near [`TARGET_SECS`] by stretching the
//!   resampling step by at most [`MAX_CORRECTION`], so a drift of a percent is followed smoothly.
//!   It waits until the target is buffered before mixing (a late or stalled side), and drops the
//!   oldest audio above [`HIGH_WATER`] times the target (a side that stalled and then caught up).
//!
//! Memory stays bounded: the buffer holds at most [`HIGH_WATER`] times the target, the pending
//! samples of a callback that found it locked the same. How long the system side has given no
//! sound is counted twice: in its own samples while it delivers nothing but exact zeros (what
//! macOS gives an app that may not record system audio), and in microphone time while it
//! delivers nothing at all (a stream that never started or stopped). The recording screen says
//! so.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use super::capture::{InputSink, StreamErrorState, append_mono};
use super::device::InputStream;

/// Seconds of system audio the mixer keeps buffered: enough to cover uneven callback blocks of
/// both streams.
const TARGET_SECS: f64 = 0.15;

/// The buffer may grow to this many times the target before the oldest audio is dropped.
const HIGH_WATER: usize = 4;

/// The most the resampling step is stretched or shrunk to follow the microphone's clock: twice
/// the drift seen between two consumer audio clocks.
const MAX_CORRECTION: f64 = 0.02;

/// Step correction per relative distance of the buffer from its target.
const CORRECTION_GAIN: f64 = 0.05;

/// The system side's buffer and what the recording screen reads about it.
pub(crate) struct SystemFeed {
    buffer: Mutex<VecDeque<f32>>,
    /// The system side's sample rate.
    rate: u32,
    /// Most samples held, in the buffer and in a callback's pending samples each.
    capacity: usize,
    /// System samples delivered so far.
    delivered: AtomicU64,
    /// System samples delivered since the last one that was not exactly zero.
    zero_run: AtomicU64,
    /// A sample that was not exactly zero has been delivered.
    heard: AtomicBool,
    /// Microphone time in microseconds since the system side last delivered anything.
    starved_micros: AtomicU64,
    /// System samples dropped because the buffer was full.
    dropped: AtomicU64,
}

impl SystemFeed {
    pub(crate) fn new(system_rate: u32) -> Arc<Self> {
        let rate = system_rate.max(1);
        let target = target_samples(rate);
        Arc::new(Self {
            buffer: Mutex::new(VecDeque::with_capacity(HIGH_WATER * target + 1)),
            rate,
            capacity: HIGH_WATER * target,
            delivered: AtomicU64::new(0),
            zero_run: AtomicU64::new(0),
            heard: AtomicBool::new(false),
            starved_micros: AtomicU64::new(0),
            dropped: AtomicU64::new(0),
        })
    }

    /// For how many seconds the system side has given no sound: nothing but exact zeros, or
    /// nothing at all while the microphone kept recording.
    pub(crate) fn silent_secs(&self) -> f64 {
        let zeros = self.zero_run.load(Ordering::Relaxed) as f64 / f64::from(self.rate);
        let starved = self.starved_micros.load(Ordering::Relaxed) as f64 / 1e6;
        zeros.max(starved)
    }

    /// Whether the system side has delivered any sound (a sample that was not exactly zero).
    pub(crate) fn heard(&self) -> bool {
        self.heard.load(Ordering::Relaxed)
    }

    /// Seconds of system audio dropped because it came faster than it could be mixed.
    #[cfg(test)]
    pub(crate) fn dropped_secs(&self) -> f64 {
        self.dropped.load(Ordering::Relaxed) as f64 / f64::from(self.rate)
    }

    #[cfg(test)]
    pub(crate) fn buffered(&self) -> usize {
        self.buffer.lock().map(|b| b.len()).unwrap_or(0)
    }
}

/// System samples making up [`TARGET_SECS`].
fn target_samples(rate: u32) -> usize {
    ((f64::from(rate) * TARGET_SECS) as usize).max(1)
}

/// The system stream's callback: downmix and buffer.
pub(crate) struct SystemSink {
    feed: Arc<SystemFeed>,
    channels: usize,
    /// Samples of callbacks that found the buffer locked.
    pending: Vec<f32>,
}

impl SystemSink {
    pub(crate) fn new(feed: Arc<SystemFeed>, channels: usize) -> Self {
        Self {
            pending: Vec::with_capacity(feed.capacity),
            feed,
            channels: channels.max(1),
        }
    }
}

impl InputSink for SystemSink {
    fn on_input<T: Copy>(&mut self, data: &[T], to_f32: impl Fn(T) -> f32) {
        let frames = data.len() / self.channels;
        if frames == 0 {
            return;
        }
        let silent = data.iter().all(|&s| to_f32(s) == 0.0);
        let feed = &self.feed;
        feed.delivered.fetch_add(frames as u64, Ordering::Relaxed);
        if silent {
            feed.zero_run.fetch_add(frames as u64, Ordering::Relaxed);
        } else {
            feed.zero_run.store(0, Ordering::Relaxed);
            feed.heard.store(true, Ordering::Relaxed);
        }
        append_mono(&mut self.pending, data, self.channels, frames, to_f32);
        let Ok(mut buffer) = feed.buffer.try_lock() else {
            // Keep the newest samples; the buffer takes them next time.
            let excess = self.pending.len().saturating_sub(feed.capacity);
            if excess > 0 {
                self.pending.drain(..excess);
                feed.dropped.fetch_add(excess as u64, Ordering::Relaxed);
            }
            return;
        };
        buffer.extend(self.pending.drain(..));
        let excess = buffer.len().saturating_sub(feed.capacity);
        if excess > 0 {
            buffer.drain(..excess);
            feed.dropped.fetch_add(excess as u64, Ordering::Relaxed);
        }
    }
}

/// Resamples the system side to the microphone's rate and adds it to microphone blocks,
/// following the microphone's clock (see the module documentation).
pub(crate) struct Mixer {
    /// System samples per microphone sample at the nominal rates.
    ratio: f64,
    /// Read position in the system buffer, in system samples.
    pos: f64,
    target: usize,
    base_target: usize,
    max_target: usize,
    /// The buffer reached the target since it last ran dry.
    mixing: bool,
}

/// What mixing one block did.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct MixStats {
    /// System samples dropped because the buffer was above its high water mark.
    pub(crate) dropped: usize,
    /// The buffer ran dry during the block; the rest of it got no system sound.
    pub(crate) ran_dry: bool,
}

impl Mixer {
    pub(crate) fn new(system_rate: u32, microphone_rate: u32) -> Self {
        let base = target_samples(system_rate.max(1));
        Self {
            ratio: f64::from(system_rate.max(1)) / f64::from(microphone_rate.max(1)),
            pos: 0.0,
            target: base,
            base_target: base,
            max_target: HIGH_WATER * base,
            mixing: false,
        }
    }

    /// Add the system audio in `system` (at the system rate, oldest first) to `mic` (mono, at
    /// the microphone rate) and remove what was used from `system`.
    pub(crate) fn mix(&mut self, mic: &mut [f32], system: &mut VecDeque<f32>) -> MixStats {
        let mut stats = MixStats::default();
        // Grow target dynamically when the audio backend delivers callback periods larger than
        // half `TARGET_SECS` (e.g. 200 ms ALSA/PulseAudio periods), so steady-state buffer depth
        // before mixing holds one full callback plus the jitter margin without pitch drift.
        let block_sys = (mic.len() as f64 * self.ratio).ceil() as usize;
        if block_sys > self.base_target / 2 {
            let needed = block_sys + self.base_target;
            if needed > self.target {
                self.target = needed.min(self.max_target);
            }
        }
        let high_water = (HIGH_WATER * self.base_target).max(self.target * 2);
        if system.len() >= high_water {
            stats.dropped = system.len() - self.target;
            system.drain(..stats.dropped);
            self.pos = 0.0;
        }
        if !self.mixing {
            if system.len() < self.target {
                return stats;
            }
            self.mixing = true;
            self.pos = 0.0;
        }
        let distance = (system.len() as f64 - self.target as f64) / self.target as f64;
        let step = self.ratio
            * (1.0 + (distance * CORRECTION_GAIN).clamp(-MAX_CORRECTION, MAX_CORRECTION));
        for sample in mic.iter_mut() {
            let at = self.pos as usize;
            if at + 1 >= system.len() {
                stats.ran_dry = true;
                self.mixing = false;
                break;
            }
            let played = if step > 1.5 {
                // Boxcar low-pass average over spanned samples to suppress aliasing when
                // downsampling (e.g. 48 kHz system audio into an 8 or 16 kHz HFP mic).
                let end = ((self.pos + step) as usize).min(system.len() - 1);
                let count = (end - at + 1) as f32;
                let sum: f32 = (at..=end).map(|i| system[i]).sum();
                sum / count
            } else {
                let frac = (self.pos - at as f64) as f32;
                system[at] * (1.0 - frac) + system[at + 1] * frac
            };
            *sample = (*sample + played).clamp(-1.0, 1.0);
            self.pos += step;
        }
        let used = (self.pos as usize).min(system.len());
        system.drain(..used);
        self.pos -= used as f64;
        stats
    }
}

/// The microphone stream's callback when system audio is mixed in: downmix the microphone, mix
/// in the system side, and hand mono samples to `inner`.
pub(crate) struct MixingSink<S> {
    inner: S,
    feed: Arc<SystemFeed>,
    mixer: Mixer,
    channels: usize,
    rate: u32,
    /// System samples delivered as of the previous microphone block.
    last_delivered: u64,
    mono: Vec<f32>,
}

impl<S: InputSink> MixingSink<S> {
    /// `inner` must expect mono input at `microphone_rate`.
    pub(crate) fn new(
        inner: S,
        feed: Arc<SystemFeed>,
        microphone_channels: usize,
        microphone_rate: u32,
    ) -> Self {
        Self {
            mixer: Mixer::new(feed.rate, microphone_rate),
            inner,
            feed,
            channels: microphone_channels.max(1),
            rate: microphone_rate.max(1),
            last_delivered: 0,
            mono: Vec::new(),
        }
    }
}

impl<S: InputSink> InputSink for MixingSink<S> {
    fn on_input<T: Copy>(&mut self, data: &[T], to_f32: impl Fn(T) -> f32) {
        let frames = data.len() / self.channels;
        // Microphone time without any delivery from the system side.
        let delivered = self.feed.delivered.load(Ordering::Relaxed);
        if delivered == self.last_delivered {
            let micros = frames as u64 * 1_000_000 / u64::from(self.rate);
            self.feed
                .starved_micros
                .fetch_add(micros, Ordering::Relaxed);
        } else {
            self.last_delivered = delivered;
            self.feed.starved_micros.store(0, Ordering::Relaxed);
        }
        self.mono.clear();
        append_mono(&mut self.mono, data, self.channels, frames, to_f32);
        if let Ok(mut system) = self.feed.buffer.try_lock() {
            let stats = self.mixer.mix(&mut self.mono, &mut system);
            self.feed
                .dropped
                .fetch_add(stats.dropped as u64, Ordering::Relaxed);
        }
        self.inner.on_input(&self.mono, |s| s);
    }
}

/// The running system side of a mixed recording: its stream (dropping it stops the callback),
/// its buffer and the errors it reported, which never end the recording.
pub(crate) struct SystemAudio {
    /// Kept only to be dropped with the rest.
    pub(crate) _stream: InputStream,
    /// Where the sound comes from, for the user (`the output \`Speakers\``).
    pub(crate) source: String,
    pub(crate) feed: Arc<SystemFeed>,
    pub(crate) errors: Arc<StreamErrorState>,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Collects what the microphone side hands on.
    #[derive(Default, Clone)]
    struct Recorded(Arc<Mutex<Vec<f32>>>);

    impl InputSink for Recorded {
        fn on_input<T: Copy>(&mut self, data: &[T], to_f32: impl Fn(T) -> f32) {
            self.0
                .lock()
                .unwrap()
                .extend(data.iter().map(|&s| to_f32(s)));
        }
    }

    /// `frames` of a sine at `hz` sampled at `rate`, starting at frame `from`, repeated over
    /// `channels`, as i16 like many devices deliver.
    fn sine(hz: f64, rate: f64, from: usize, frames: usize, channels: usize, amp: f64) -> Vec<i16> {
        (from..from + frames)
            .flat_map(|i| {
                let v = (amp
                    * (2.0 * std::f64::consts::PI * hz * i as f64 / rate).sin()
                    * f64::from(i16::MAX)) as i16;
                std::iter::repeat_n(v, channels)
            })
            .collect()
    }

    fn i16_to_f32(s: i16) -> f32 {
        f32::from(s) / f32::from(i16::MAX)
    }

    /// Run `secs` of audio through both sides in 10 ms blocks: the microphone at `mic_rate`
    /// with `mic_channels`, playing `mic_hz` (0 for silence); the system side at
    /// `system_rate * (1 + drift)` real samples per second with `system_channels`, playing
    /// `system_hz`, starting after `system_late` seconds. Returns what was recorded and the feed.
    struct Run {
        mic_rate: u32,
        mic_channels: usize,
        mic_hz: f64,
        system_rate: u32,
        system_channels: usize,
        system_hz: f64,
        drift: f64,
        system_late: f64,
        secs: f64,
    }

    impl Run {
        fn go(&self) -> (Vec<f32>, Arc<SystemFeed>, usize) {
            let feed = SystemFeed::new(self.system_rate);
            let recorded = Recorded::default();
            let mut mic = MixingSink::new(
                recorded.clone(),
                Arc::clone(&feed),
                self.mic_channels,
                self.mic_rate,
            );
            let mut system = SystemSink::new(Arc::clone(&feed), self.system_channels);
            let blocks = (self.secs * 100.0) as usize;
            let mic_block = self.mic_rate as usize / 100;
            let system_per_sec = f64::from(self.system_rate) * (1.0 + self.drift);
            let (mut system_sent, mut most_buffered) = (0usize, 0usize);
            for block in 0..blocks {
                let now = (block + 1) as f64 / 100.0;
                if now > self.system_late {
                    let due = ((now - self.system_late) * system_per_sec) as usize;
                    let data = sine(
                        self.system_hz,
                        f64::from(self.system_rate),
                        system_sent,
                        due - system_sent,
                        self.system_channels,
                        if self.system_hz > 0.0 { 0.3 } else { 0.0 },
                    );
                    system.on_input(&data, i16_to_f32);
                    system_sent = due;
                }
                let data = sine(
                    self.mic_hz,
                    f64::from(self.mic_rate),
                    block * mic_block,
                    mic_block,
                    self.mic_channels,
                    if self.mic_hz > 0.0 { 0.3 } else { 0.0 },
                );
                mic.on_input(&data, i16_to_f32);
                most_buffered = most_buffered.max(feed.buffered());
            }
            let out = recorded.0.lock().unwrap().clone();
            (out, feed, most_buffered)
        }
    }

    /// How strongly `samples` (at `rate`) contain a sine at `hz`: its amplitude.
    fn tone(samples: &[f32], rate: f64, hz: f64) -> f64 {
        let (mut re, mut im) = (0.0, 0.0);
        for (i, &s) in samples.iter().enumerate() {
            let phase = 2.0 * std::f64::consts::PI * hz * i as f64 / rate;
            re += f64::from(s) * phase.cos();
            im += f64::from(s) * phase.sin();
        }
        2.0 * (re * re + im * im).sqrt() / samples.len() as f64
    }

    fn base() -> Run {
        Run {
            mic_rate: 16_000,
            mic_channels: 1,
            mic_hz: 300.0,
            system_rate: 48_000,
            system_channels: 2,
            system_hz: 700.0,
            drift: 0.0,
            system_late: 0.0,
            secs: 20.0,
        }
    }

    #[test]
    fn both_sides_are_heard_at_the_microphones_rate_and_length() {
        for (mic_rate, mic_channels, system_rate, system_channels) in [
            (16_000, 1, 48_000, 2),
            (48_000, 2, 16_000, 1),
            (44_100, 1, 48_000, 2),
            (48_000, 1, 48_000, 1),
        ] {
            let run = Run {
                mic_rate,
                mic_channels,
                system_rate,
                system_channels,
                ..base()
            };
            let (out, feed, _) = run.go();
            assert_eq!(
                out.len(),
                mic_rate as usize * 20,
                "{mic_rate} {system_rate}"
            );
            let tail = &out[out.len() - mic_rate as usize * 5..];
            let rate = f64::from(mic_rate);
            assert!(
                (tone(tail, rate, 300.0) - 0.3).abs() < 0.03,
                "{mic_rate} microphone"
            );
            assert!(
                (tone(tail, rate, 700.0) - 0.3).abs() < 0.03,
                "{mic_rate} system"
            );
            assert_eq!(feed.dropped_secs(), 0.0);
            assert!(out.iter().all(|s| s.abs() <= 1.0));
        }
    }

    #[test]
    fn a_drifting_clock_is_followed_without_dropping_audio_or_growing_the_buffer() {
        for drift in [-0.01, 0.01] {
            let run = Run {
                drift,
                secs: 120.0,
                ..base()
            };
            let (out, feed, most_buffered) = run.go();
            let target = target_samples(48_000);
            assert!(
                most_buffered <= 3 * target,
                "{drift}: {most_buffered} buffered"
            );
            assert_eq!(feed.dropped_secs(), 0.0, "{drift}");
            assert!(feed.silent_secs() < 0.02, "{drift}: {}", feed.silent_secs());
            // The system tone keeps its pitch within the drift and its level all along.
            let last = &out[out.len() - 16_000 * 5..];
            let heard = tone(last, 16_000.0, 700.0 * (1.0 + drift));
            assert!(heard > 0.25, "{drift}: {heard}");
        }
    }

    #[test]
    fn a_side_that_starts_late_or_stays_silent_leaves_the_other_as_it_was() {
        // The system side starts after 3 s: until then the microphone alone.
        let (out, _, _) = Run {
            system_late: 3.0,
            ..base()
        }
        .go();
        let early = &out[..16_000 * 3];
        assert!(tone(early, 16_000.0, 700.0) < 0.01);
        assert!((tone(early, 16_000.0, 300.0) - 0.3).abs() < 0.01);
        // Once the buffer has settled (a few seconds), the system side is heard in full.
        assert!(tone(&out[16_000 * 15..], 16_000.0, 700.0) > 0.25);

        // A silent microphone: the system side alone.
        let (out, _, _) = Run {
            mic_hz: 0.0,
            ..base()
        }
        .go();
        assert!((tone(&out[16_000 * 10..], 16_000.0, 700.0) - 0.3).abs() < 0.03);

        // A system side that never delivers: the microphone exactly.
        let (out, feed, _) = Run {
            system_late: 100.0,
            ..base()
        }
        .go();
        let alone = sine(300.0, 16_000.0, 0, 16_000 * 20, 1, 0.3);
        assert!(out.iter().zip(&alone).all(|(o, a)| *o == i16_to_f32(*a)));
        assert!(
            (feed.silent_secs() - 20.0).abs() < 0.02,
            "{}",
            feed.silent_secs()
        );
    }

    #[test]
    fn a_system_side_that_stops_delivering_is_silent_in_microphone_time() {
        let feed = SystemFeed::new(48_000);
        let mut system = SystemSink::new(Arc::clone(&feed), 2);
        let recorded = Recorded::default();
        let mut mic = MixingSink::new(recorded, Arc::clone(&feed), 1, 16_000);
        let block = |i: usize| sine(300.0, 16_000.0, i * 160, 160, 1, 0.3);
        // Two seconds of both sides, then fifteen of the microphone alone.
        for i in 0..200 {
            system.on_input(&sine(700.0, 48_000.0, i * 480, 480, 2, 0.3), i16_to_f32);
            mic.on_input(&block(i), i16_to_f32);
        }
        assert!(feed.silent_secs() < 0.02, "{}", feed.silent_secs());
        for i in 200..1700 {
            mic.on_input(&block(i), i16_to_f32);
        }
        assert!(
            (feed.silent_secs() - 15.0).abs() < 0.02,
            "{}",
            feed.silent_secs()
        );
        // Sound again: the silence is over.
        system.on_input(&sine(700.0, 48_000.0, 0, 480, 2, 0.3), i16_to_f32);
        mic.on_input(&block(1700), i16_to_f32);
        assert_eq!(feed.silent_secs(), 0.0);
    }

    #[test]
    fn exact_zeros_from_the_system_side_are_counted_as_silence() {
        let (_, feed, _) = Run {
            system_hz: 0.0,
            ..base()
        }
        .go();
        assert!(feed.silent_secs() > 19.9, "{}", feed.silent_secs());
        assert!(!feed.heard());
        // Quiet but not digital silence is sound.
        let feed = SystemFeed::new(48_000);
        let mut sink = SystemSink::new(Arc::clone(&feed), 1);
        sink.on_input(&[0_i16; 48_000], i16_to_f32);
        assert!((feed.silent_secs() - 1.0).abs() < 1e-9);
        sink.on_input(&[1_i16; 480], i16_to_f32);
        assert_eq!(feed.silent_secs(), 0.0);
        assert!(feed.heard());
        // Silence after sound counts again from its start; what was heard stays heard.
        sink.on_input(&[0_i16; 24_000], i16_to_f32);
        assert!((feed.silent_secs() - 0.5).abs() < 1e-9);
        assert!(feed.heard());
    }

    #[test]
    fn a_stalled_mixer_keeps_memory_bounded_and_drops_the_oldest_audio() {
        let feed = SystemFeed::new(48_000);
        let mut sink = SystemSink::new(Arc::clone(&feed), 2);
        // Ten seconds arrive while the microphone side is stalled.
        for i in 0..1000 {
            sink.on_input(&sine(700.0, 48_000.0, i * 480, 480, 2, 0.3), i16_to_f32);
        }
        assert_eq!(feed.buffered(), HIGH_WATER * target_samples(48_000));
        assert!(feed.dropped_secs() > 9.0);
        // The next microphone block drops down to the target and mixes from there.
        let recorded = Recorded::default();
        let mut mic = MixingSink::new(recorded.clone(), Arc::clone(&feed), 1, 16_000);
        mic.on_input(&[0_i16; 160], i16_to_f32);
        assert!(feed.buffered() <= target_samples(48_000));
        assert_eq!(recorded.0.lock().unwrap().len(), 160);
    }

    #[test]
    fn loud_sides_are_clipped_not_wrapped() {
        let mut mixer = Mixer::new(16_000, 16_000);
        let mut system: VecDeque<f32> = std::iter::repeat_n(0.9, 4_000).collect();
        let mut mic = vec![0.9_f32; 160];
        mixer.mix(&mut mic, &mut system);
        assert!(mic.iter().all(|&s| s == 1.0));
    }

    #[test]
    fn large_200ms_callback_blocks_keep_mixing_without_running_dry() {
        // 48 kHz system -> 16 kHz mic (3x downsampling with boxcar anti-aliasing) in 200 ms blocks.
        let mut mixer = Mixer::new(48_000, 16_000);
        let mut system: VecDeque<f32> = VecDeque::new();
        let mut out = Vec::new();
        // Run 40s (200 blocks) so the proportional clock loop settles cleanly to `target`.
        for block in 0..200 {
            let sys = sine(600.0, 48_000.0, block * 9_600, 9_600, 1, 0.4);
            system.extend(sys.into_iter().map(i16_to_f32));
            let mut mic = vec![0.0_f32; 3_200];
            let stats = mixer.mix(&mut mic, &mut system);
            if block >= 2 {
                assert!(!stats.ran_dry, "block {block} ran dry");
                assert_eq!(stats.dropped, 0, "block {block} dropped audio");
            }
            out.extend(mic);
        }
        assert!(out.iter().all(|s| s.is_finite()));
        let tail = &out[out.len() - 16_000 * 5..];
        let level = tone(tail, 16_000.0, 600.0);
        assert!((level - 0.4).abs() < 0.04, "tone={level}");
    }
}
