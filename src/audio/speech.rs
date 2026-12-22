//! Whether a recording can hold speech: the shortest duration and lowest peak level below which
//! a recording (or a meeting chunk) is dropped before transcription as "nothing heard".

use std::time::Duration;

/// Shortest recording, and lowest peak level, that can hold speech. Shorter or quieter
/// recordings are dropped before transcription as "nothing heard".
pub(crate) const MIN_SPEECH_DURATION_MS: u64 = 250;
/// Peak RMS level, on the 0.0–1.0 scale of normalized samples.
pub(crate) const MIN_SPEECH_PEAK_RMS: f32 = 0.0015;

/// Whether a recording is too short or too quiet to hold speech.
pub(crate) fn heard_nothing(duration: Duration, peak_rms: f32) -> bool {
    duration < Duration::from_millis(MIN_SPEECH_DURATION_MS) || peak_rms < MIN_SPEECH_PEAK_RMS
}
