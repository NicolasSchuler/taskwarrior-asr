//! The live input-level display shown while recording: a scrolling bar waveform, a VU meter, and
//! the "microphone seems quiet" warning. It only turns RMS values from the audio callback into
//! text; it never touches the audio stream.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use crate::ui::style;

const BARS: [char; 8] = ['▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];
/// RMS (linear, full scale 1.0) below which unpaused input counts as quiet.
/// The fewest and most bars the waveform shows.
const MIN_BARS: usize = 4;
const MAX_BARS: usize = 64;
const QUIET_RMS_THRESHOLD: f32 = 0.004;
/// How long input must stay quiet before [`WaveformMeter::is_quiet_warning`] reports it.
const QUIET_WARNING_AFTER: Duration = Duration::from_secs(2);

/// Rolling waveform and VU meter fed with microphone RMS values. Holds between 4 and 64
/// samples, one per bar.
#[derive(Debug, Clone)]
pub struct WaveformMeter {
    width: usize,
    samples: VecDeque<f32>,
    smoothed_vu: f32,
    peak_hold: f32,
    quiet_since: Option<Instant>,
    heard_signal: bool,
}

impl WaveformMeter {
    pub fn new(width: usize) -> Self {
        let cap = width.clamp(MIN_BARS, MAX_BARS);
        let mut samples = VecDeque::with_capacity(cap);
        for _ in 0..cap {
            samples.push_back(0.0);
        }
        Self {
            width: cap,
            samples,
            smoothed_vu: 0.0,
            peak_hold: 0.0,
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
            self.samples.push_front(0.0);
        }
        self.width = cap;
    }

    /// Push a new RMS amplitude observation (in `[0.0, 1.0]`).
    pub fn push(&mut self, rms: f32, paused: bool) {
        self.push_at(rms, paused, Instant::now());
    }

    pub fn push_at(&mut self, rms: f32, paused: bool, now: Instant) {
        let normalized = if paused {
            0.0
        } else {
            // Square-root curve so quiet input stays visible: an RMS of 0.02 reaches about half
            // height and 1/12 (about 0.083) or more fills the bar.
            (rms.clamp(0.0, 1.0) * 12.0).sqrt().clamp(0.0, 1.0)
        };

        if self.samples.len() >= self.width {
            self.samples.pop_front();
        }
        self.samples.push_back(normalized);

        // Smooth attack / gentle release for VU indicator.
        if normalized > self.smoothed_vu {
            self.smoothed_vu = self.smoothed_vu * 0.35 + normalized * 0.65;
        } else {
            self.smoothed_vu = self.smoothed_vu * 0.78 + normalized * 0.22;
        }
        if normalized > self.peak_hold {
            self.peak_hold = normalized;
        } else {
            self.peak_hold = (self.peak_hold - 0.025).max(0.0);
        }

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
    /// `QUIET_WARNING_AFTER`.
    pub fn is_quiet_warning(&self) -> bool {
        self.is_quiet_warning_at(Instant::now())
    }

    pub fn is_quiet_warning_at(&self, now: Instant) -> bool {
        match self.quiet_since {
            Some(since) => now.saturating_duration_since(since) >= QUIET_WARNING_AFTER,
            None => false,
        }
    }

    /// Render the rolling bar waveform as a Unicode string (e.g. `▁▂▄▆█▅▃▂▁`).
    pub fn render_bars(&self, color: bool, paused: bool) -> String {
        if !color {
            return self.samples.iter().map(|&v| level_to_bar(v)).collect();
        }

        let mut out = String::with_capacity(self.width * 12);
        for &v in &self.samples {
            let ch = level_to_bar(v);
            let s = ch.to_string();
            if paused {
                out.push_str(&style::dim(true, &s));
            } else if v >= 0.78 {
                out.push_str(&style::red(true, &s));
            } else if v >= 0.42 {
                out.push_str(&style::cyan_bold(true, &s));
            } else if v >= 0.14 {
                out.push_str(&style::cyan(true, &s));
            } else {
                out.push_str(&style::dim(true, &s));
            }
        }
        out
    }

    /// Render a compact 8-slot VU meter bar (`▰▰▰▰▱▱▱▱`).
    pub fn render_vu(&self, color: bool, paused: bool) -> String {
        const SLOTS: usize = 8;
        let filled = ((self.smoothed_vu * (SLOTS as f32)).round() as usize).min(SLOTS);
        let mut out = String::new();
        for idx in 0..SLOTS {
            let glyph = if idx < filled { "▰" } else { "▱" };
            if !color {
                out.push_str(glyph);
            } else if paused || idx >= filled {
                out.push_str(&style::dim(true, glyph));
            } else if idx >= 6 {
                out.push_str(&style::red(true, glyph));
            } else if idx >= 4 {
                out.push_str(&style::amber(true, glyph));
            } else {
                out.push_str(&style::green(true, glyph));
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
        meter.push_at(0.0, false, t0);
        meter.push_at(0.02, false, t0 + Duration::from_millis(33));
        meter.push_at(0.15, false, t0 + Duration::from_millis(66));

        let bars = meter.render_bars(false, false);
        assert_eq!(bars.chars().count(), 16);
        assert_eq!(bars.chars().last().unwrap(), '█');

        let vu = meter.render_vu(false, false);
        assert_eq!(vu.chars().count(), 8);
        assert!(vu.contains('▰'));
    }

    #[test]
    fn set_width_resizes_the_waveform_and_keeps_the_latest_samples() {
        let mut meter = WaveformMeter::new(16);
        let t0 = Instant::now();
        meter.push_at(0.15, false, t0);
        meter.set_width(30);
        let bars = meter.render_bars(false, false);
        assert_eq!(bars.chars().count(), 30);
        assert_eq!(bars.chars().last().unwrap(), '█');
        meter.set_width(12);
        let bars = meter.render_bars(false, false);
        assert_eq!(bars.chars().count(), 12);
        assert_eq!(bars.chars().last().unwrap(), '█');
        meter.push_at(0.0, false, t0);
        assert_eq!(meter.render_bars(false, false).chars().count(), 12);
    }

    #[test]
    fn triggers_quiet_warning_after_two_seconds_of_silence() {
        let t0 = Instant::now();
        let mut meter = WaveformMeter::new(16);
        meter.quiet_since = Some(t0);

        meter.push_at(0.001, false, t0 + Duration::from_millis(500));
        assert!(!meter.is_quiet_warning_at(t0 + Duration::from_millis(1500)));
        assert!(meter.is_quiet_warning_at(t0 + Duration::from_millis(2100)));

        // Speech clears warning immediately.
        meter.push_at(0.05, false, t0 + Duration::from_millis(2200));
        assert!(!meter.is_quiet_warning_at(t0 + Duration::from_millis(2200)));

        // Paused state never triggers quiet mic warning.
        meter.push_at(0.0, true, t0 + Duration::from_millis(5000));
        assert!(!meter.is_quiet_warning_at(t0 + Duration::from_millis(5000)));
    }
}
