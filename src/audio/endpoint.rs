//! Stop after silence (`audio.stop_after_silence_secs`, off by default): decides from the level
//! blocks a recording sends (about one per 1/30 s, each with its own length, see
//! [`super::AudioLevel`]) when it has been quiet for long enough after speech.
//!
//! It never ends a recording before speech was heard, and it judges quiet against the room's own
//! noise floor rather than a fixed level: a block is quiet only when it is close to that floor, it
//! is speech when it is well above it, and anything in between (a quiet speaker, a soft syllable)
//! restarts the countdown instead of counting towards it. In a room as loud as the speaker it
//! never stops, which is the safe way to fail.

use std::time::Duration;

use super::AudioLevel;

/// Speech heard in total before the countdown can start.
const MIN_SPEECH: Duration = Duration::from_millis(300);
/// Block RMS that is never counted as quiet: the meeting chunker's pause level.
const QUIET_CEILING_RMS: f32 = 0.012;
/// Block RMS below which nothing counts as speech: the recording screen's "quiet mic?" level.
const SPEECH_MIN_RMS: f32 = 0.004;
/// A block within this factor of the noise floor is quiet (6 dB, more than steady noise varies).
const QUIET_OVER_FLOOR: f32 = 2.0;
/// A block this many times the noise floor is speech (12 dB).
const SPEECH_OVER_FLOOR: f32 = 4.0;
/// Quiet threshold for a floor of digital silence (a muted or gated input).
const QUIET_MIN_RMS: f32 = 0.000_2;
/// Per block, the floor moves this share of the way down to a quieter block, and rises by
/// [`FLOOR_RISE`] otherwise (about 6 % a second), so it follows a room that gets louder.
const FLOOR_FALL: f32 = 0.2;
const FLOOR_RISE: f32 = 1.002;
/// Shortest silence the setting accepts; smaller values are raised to it.
pub const MIN_STOP_AFTER_SILENCE: Duration = Duration::from_secs(2);
/// The countdown is shown from this much quiet on, so a pause between sentences does not flash it.
const COUNTDOWN_FROM: Duration = Duration::from_secs(1);

/// Where a recording stands with respect to stopping after silence.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SilenceState {
    /// Keep recording, nothing to show.
    Listening,
    /// Quiet after speech: the recording stops when this much more stays quiet.
    StoppingIn(Duration),
    /// Quiet for the whole configured time after speech: stop now.
    Stop,
}

/// Tracks the level blocks of one recording; see the module documentation.
#[derive(Debug, Clone)]
pub struct SilenceStop {
    after: Duration,
    floor: Option<f32>,
    speech: Duration,
    quiet: Duration,
}

impl SilenceStop {
    /// Stop after `after` of quiet (at least [`MIN_STOP_AFTER_SILENCE`]) once speech was heard.
    pub fn new(after: Duration) -> Self {
        Self {
            after: after.max(MIN_STOP_AFTER_SILENCE),
            floor: None,
            speech: Duration::ZERO,
            quiet: Duration::ZERO,
        }
    }

    /// From the `audio.stop_after_silence_secs` setting: `None` when it is 0 (off).
    pub fn from_setting(secs: u64) -> Option<Self> {
        (secs > 0).then(|| Self::new(Duration::from_secs(secs)))
    }

    /// Take the next level block. A paused block restarts the countdown.
    pub fn observe(&mut self, level: &AudioLevel) -> SilenceState {
        if level.paused {
            self.quiet = Duration::ZERO;
            return SilenceState::Listening;
        }
        let rms = level.rms.max(0.0);
        let floor = match self.floor {
            None => rms,
            Some(floor) if rms < floor => floor + (rms - floor) * FLOOR_FALL,
            Some(floor) => floor * FLOOR_RISE,
        };
        self.floor = Some(floor);
        let quiet_below = (floor * QUIET_OVER_FLOOR).clamp(QUIET_MIN_RMS, QUIET_CEILING_RMS);
        let speech_from = (floor * SPEECH_OVER_FLOOR).max(SPEECH_MIN_RMS);
        if rms >= speech_from {
            self.speech += level.duration;
            self.quiet = Duration::ZERO;
        } else if rms <= quiet_below && self.speech >= MIN_SPEECH {
            self.quiet += level.duration;
        } else {
            self.quiet = Duration::ZERO;
        }
        if self.quiet >= self.after {
            SilenceState::Stop
        } else if self.quiet >= COUNTDOWN_FROM {
            SilenceState::StoppingIn(self.after - self.quiet)
        } else {
            SilenceState::Listening
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::capture::levels_for_tests;

    const RATE: u32 = 48_000;
    const BLOCK: Duration = Duration::from_nanos(1_000_000_000 / 30);

    /// Deterministic noise in `[-1, 1]` (xorshift), so the tests need no random crate.
    struct Noise(u32);

    impl Noise {
        fn next(&mut self) -> f32 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 17;
            self.0 ^= self.0 << 5;
            (self.0 as f32 / u32::MAX as f32) * 2.0 - 1.0
        }
    }

    /// `secs` of room noise at about `rms`, plus a voice-like tone at about `voice_rms` whose
    /// loudness swings with syllables four times a second (dipping to a fifth of the peak).
    fn audio(secs: f32, noise_rms: f32, voice_rms: f32, noise: &mut Noise) -> Vec<f32> {
        let n = (secs * RATE as f32) as usize;
        (0..n)
            .map(|i| {
                let t = i as f32 / RATE as f32;
                let syllables = 0.6 + 0.4 * (std::f32::consts::TAU * 4.0 * t).sin();
                let voice = (std::f32::consts::TAU * 220.0 * t).sin() * voice_rms * 1.41;
                noise.next() * noise_rms * 1.73 + voice * syllables
            })
            .collect()
    }

    /// Feed `samples` through the recording's input callback and then `stop`; the seconds into
    /// the recording at which it said to stop, and the longest countdown it showed.
    fn run(samples: &[f32], stop: &mut SilenceStop) -> (Option<f32>, Option<Duration>) {
        let mut longest = None;
        let mut elapsed = Duration::ZERO;
        for level in &levels_for_tests(samples, RATE) {
            elapsed += level.duration;
            match stop.observe(level) {
                SilenceState::Stop => return (Some(elapsed.as_secs_f32()), longest),
                SilenceState::StoppingIn(left) => longest = longest.max(Some(left)),
                SilenceState::Listening => {}
            }
        }
        (None, longest)
    }

    #[test]
    fn stops_the_set_time_after_speech_ends_and_counts_down_first() {
        let mut noise = Noise(7);
        let mut samples = audio(1.0, 0.002, 0.0, &mut noise);
        samples.extend(audio(3.0, 0.002, 0.08, &mut noise));
        samples.extend(audio(6.0, 0.002, 0.0, &mut noise));
        let mut stop = SilenceStop::new(Duration::from_secs(3));
        let (stopped_at, countdown) = run(&samples, &mut stop);
        let stopped_at = stopped_at.expect("never stopped");
        assert!((6.9..=7.3).contains(&stopped_at), "{stopped_at}");
        let countdown = countdown.expect("no countdown shown");
        assert!(countdown <= Duration::from_secs(2), "{countdown:?}");
    }

    #[test]
    fn never_stops_before_speech_was_heard() {
        let mut noise = Noise(11);
        for noise_rms in [0.0, 0.000_5, 0.003, 0.02] {
            let samples = audio(20.0, noise_rms, 0.0, &mut noise);
            let (stopped_at, countdown) =
                run(&samples, &mut SilenceStop::new(MIN_STOP_AFTER_SILENCE));
            assert_eq!((stopped_at, countdown), (None, None), "{noise_rms}");
        }
    }

    /// A speaker barely above a quiet room, with syllables dipping close to it, talks for 20 s
    /// without being cut off, and the recording still stops once they are done.
    #[test]
    fn a_quiet_speaker_is_never_cut_off() {
        let mut noise = Noise(3);
        let mut samples = audio(1.0, 0.001, 0.0, &mut noise);
        samples.extend(audio(20.0, 0.001, 0.006, &mut noise));
        let speaking = samples.len() as f32 / RATE as f32;
        samples.extend(audio(4.0, 0.001, 0.0, &mut noise));
        let (stopped_at, _) = run(&samples, &mut SilenceStop::new(MIN_STOP_AFTER_SILENCE));
        let stopped_at = stopped_at.expect("never stopped after the speaker finished");
        // A final soft syllable may already count towards the silence after it.
        assert!(
            (speaking + 1.7..=speaking + 2.5).contains(&stopped_at),
            "stopped at {stopped_at}s, speech ended at {speaking}s"
        );
    }

    /// In a room as loud as the voice, nothing counts as quiet: it records on.
    #[test]
    fn a_room_as_loud_as_the_speaker_never_stops() {
        let mut noise = Noise(5);
        let mut samples = audio(5.0, 0.01, 0.012, &mut noise);
        samples.extend(audio(10.0, 0.01, 0.0, &mut noise));
        let (stopped_at, _) = run(&samples, &mut SilenceStop::new(MIN_STOP_AFTER_SILENCE));
        assert_eq!(stopped_at, None);
    }

    #[test]
    fn a_pause_restarts_the_countdown_and_the_setting_has_a_minimum() {
        let mut stop = SilenceStop::new(Duration::from_millis(500));
        let speech = AudioLevel {
            rms: 0.1,
            peak: 0.3,
            paused: false,
            duration: BLOCK,
        };
        let quiet = AudioLevel {
            rms: 0.000_5,
            peak: 0.001,
            paused: false,
            duration: BLOCK,
        };
        let paused = AudioLevel {
            rms: 0.0,
            peak: 0.0,
            paused: true,
            duration: BLOCK,
        };
        for _ in 0..30 {
            stop.observe(&quiet);
        }
        for _ in 0..30 {
            stop.observe(&speech);
        }
        // 1.9 s of quiet, a pause, then 1.9 s again: below the 2 s minimum both times.
        for round in 0..2 {
            for _ in 0..57 {
                assert_ne!(stop.observe(&quiet), SilenceState::Stop, "round {round}");
            }
            assert_eq!(stop.observe(&paused), SilenceState::Listening);
        }
        let states: Vec<_> = (0..61).map(|_| stop.observe(&quiet)).collect();
        assert_eq!(states.last(), Some(&SilenceState::Stop));
        assert!(SilenceStop::from_setting(0).is_none());
    }
}
