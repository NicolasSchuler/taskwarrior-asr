//! The live input-level display shown while recording: a scrolling bar waveform, and whether the
//! microphone gives no sound. It only turns the RMS and peak values from the audio
//! callback into text; it never touches the audio stream. Red means the input is close to
//! clipping (a sample peak near full scale), never just loud speech.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use crate::ui::style;

const BARS: [char; 8] = ['▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];
/// The fewest and most bars the waveform shows.
const MIN_BARS: usize = 4;
const MAX_BARS: usize = 64;
/// RMS (linear, full scale 1.0) below which unpaused input counts as quiet.
const QUIET_RMS_THRESHOLD: f32 = 0.004;
/// How long a microphone that has given no sound yet may stay quiet before
/// [`WaveformMeter::is_quiet_warning`] reports it.
const QUIET_WARNING_AFTER: Duration = Duration::from_secs(2);
/// The same once it was heard: it works, so a pause to think must not raise a warning.
const QUIET_WARNING_AFTER_SPEECH: Duration = Duration::from_secs(30);
/// Sample peak (full scale 1.0, about -1 dBFS) from which a level block counts as close to
/// clipping and is drawn red.
const NEAR_CLIP_PEAK: f32 = 0.89;

/// Rolling waveform fed with microphone RMS values. Holds between 4 and 64
/// samples, one per bar.
#[derive(Debug, Clone)]
pub struct WaveformMeter {
    width: usize,
    /// Per bar: the normalized level, and whether that block came close to clipping.
    samples: VecDeque<(f32, bool)>,
    quiet_since: Option<Instant>,
    heard_signal: bool,
}

impl WaveformMeter {
    pub fn new(width: usize) -> Self {
        let cap = width.clamp(MIN_BARS, MAX_BARS);
        let mut samples = VecDeque::with_capacity(cap);
        for _ in 0..cap {
            samples.push_back((0.0, false));
        }
        Self {
            width: cap,
            samples,
            quiet_since: Some(Instant::now()),
            heard_signal: false,
        }
    }

    /// Change how many bars the waveform shows (after a terminal resize), keeping the most
    /// recent samples and the quiet-microphone state.
    pub fn set_width(&mut self, width: usize) {
        let cap = width.clamp(MIN_BARS, MAX_BARS);
        while self.samples.len() > cap {
            self.samples.pop_front();
        }
        while self.samples.len() < cap {
            self.samples.push_front((0.0, false));
        }
        self.width = cap;
    }

    /// Push one level block: its RMS amplitude and sample peak (both in `[0.0, 1.0]`).
    pub fn push(&mut self, rms: f32, peak: f32, paused: bool) {
        self.push_at(rms, peak, paused, Instant::now());
    }

    pub fn push_at(&mut self, rms: f32, peak: f32, paused: bool, now: Instant) {
        let normalized = if paused {
            0.0
        } else {
            // Square-root curve so quiet input stays visible: an RMS of 0.02 reaches about half
            // height and 1/12 (about 0.083) or more fills the bar.
            (rms.clamp(0.0, 1.0) * 12.0).sqrt().clamp(0.0, 1.0)
        };

        let near_clip = !paused && peak >= NEAR_CLIP_PEAK;
        if self.samples.len() >= self.width {
            self.samples.pop_front();
        }
        self.samples.push_back((normalized, near_clip));

        if paused {
            self.quiet_since = None;
        } else if rms >= QUIET_RMS_THRESHOLD {
            self.heard_signal = true;
            self.quiet_since = None;
        } else if self.quiet_since.is_none() {
            self.quiet_since = Some(now);
        }
    }

    /// Returns true if unpaused input has stayed below `QUIET_RMS_THRESHOLD` for at least
    /// `QUIET_WARNING_AFTER`, or for `QUIET_WARNING_AFTER_SPEECH` once something was heard.
    pub fn is_quiet_warning(&self) -> bool {
        self.is_quiet_warning_at(Instant::now())
    }

    pub fn is_quiet_warning_at(&self, now: Instant) -> bool {
        let allowed = if self.heard_signal {
            QUIET_WARNING_AFTER_SPEECH
        } else {
            QUIET_WARNING_AFTER
        };
        self.quiet_since
            .is_some_and(|since| now.saturating_duration_since(since) >= allowed)
    }

    /// Render the rolling bar waveform as a Unicode string (e.g. `▁▂▄▆█▅▃▂▁`): red where the
    /// input came close to clipping, cyan for speech, dim for quiet.
    pub fn render_bars(&self, color: bool, paused: bool) -> String {
        if !color {
            return self.samples.iter().map(|&(v, _)| level_to_bar(v)).collect();
        }

        let mut out = String::with_capacity(self.width * 12);
        for &(v, near_clip) in &self.samples {
            let ch = level_to_bar(v);
            let s = ch.to_string();
            if paused {
                out.push_str(&style::dim(true, &s));
            } else if near_clip {
                out.push_str(&style::red(true, &s));
            } else if v >= 0.14 {
                out.push_str(&style::cyan(true, &s));
            } else {
                out.push_str(&style::dim(true, &s));
            }
        }
        out
    }
}

pub fn level_to_bar(level: f32) -> char {
    let clamped = level.clamp(0.0, 1.0);
    let idx = ((clamped * ((BARS.len() - 1) as f32)).round() as usize).min(BARS.len() - 1);
    BARS[idx]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_waveform_bars_with_expected_width_and_levels() {
        let mut meter = WaveformMeter::new(16);
        let t0 = Instant::now();
        meter.push_at(0.0, 0.0, false, t0);
        meter.push_at(0.02, 0.0, false, t0 + Duration::from_millis(33));
        meter.push_at(0.15, 0.0, false, t0 + Duration::from_millis(66));

        let bars = meter.render_bars(false, false);
        assert_eq!(bars.chars().count(), 16);
        assert_eq!(bars.chars().last().unwrap(), '█');
    }

    #[test]
    fn set_width_resizes_the_waveform_and_keeps_the_latest_samples() {
        let mut meter = WaveformMeter::new(16);
        let t0 = Instant::now();
        meter.push_at(0.15, 0.0, false, t0);
        meter.set_width(30);
        let bars = meter.render_bars(false, false);
        assert_eq!(bars.chars().count(), 30);
        assert_eq!(bars.chars().last().unwrap(), '█');
        meter.set_width(12);
        let bars = meter.render_bars(false, false);
        assert_eq!(bars.chars().count(), 12);
        assert_eq!(bars.chars().last().unwrap(), '█');
        meter.push_at(0.0, 0.0, false, t0);
        assert_eq!(meter.render_bars(false, false).chars().count(), 12);
    }

    /// Loud speech stays cyan; only a block whose peak nears full scale is red.
    #[test]
    fn only_input_close_to_clipping_is_red() {
        let t0 = Instant::now();
        let mut meter = WaveformMeter::new(4);
        let red = style::red(true, "█");
        for i in 0..20 {
            meter.push_at(0.2, 0.6, false, t0 + Duration::from_millis(33 * i));
        }
        assert!(!meter.render_bars(true, false).contains(&red));
        meter.push_at(0.3, 0.95, false, t0 + Duration::from_secs(1));
        assert!(meter.render_bars(true, false).ends_with(&red));
        // A near-full peak while paused is not shown as clipping.
        meter.push_at(0.3, 0.95, true, t0 + Duration::from_secs(3));
        assert!(!meter.render_bars(true, false).ends_with(&red));
    }

    #[test]
    fn triggers_quiet_warning_after_two_seconds_of_silence() {
        let t0 = Instant::now();
        let mut meter = WaveformMeter::new(16);
        meter.quiet_since = Some(t0);

        meter.push_at(0.001, 0.0, false, t0 + Duration::from_millis(500));
        assert!(!meter.is_quiet_warning_at(t0 + Duration::from_millis(1500)));
        assert!(meter.is_quiet_warning_at(t0 + Duration::from_millis(2100)));

        // Speech clears warning immediately.
        meter.push_at(0.05, 0.0, false, t0 + Duration::from_millis(2200));
        assert!(!meter.is_quiet_warning_at(t0 + Duration::from_millis(2200)));

        // Once heard, the microphone works: only a long silence is worth a warning.
        meter.push_at(0.001, 0.0, false, t0 + Duration::from_secs(3));
        assert!(!meter.is_quiet_warning_at(t0 + Duration::from_secs(20)));
        assert!(meter.is_quiet_warning_at(t0 + Duration::from_secs(34)));

        // Paused state never triggers quiet mic warning.
        meter.push_at(0.0, 0.0, true, t0 + Duration::from_millis(5000));
        assert!(!meter.is_quiet_warning_at(t0 + Duration::from_millis(5000)));
    }
}
