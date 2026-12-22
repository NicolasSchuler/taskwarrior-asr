//! Microphone capture, resampling, and WAV encoding, decoding and chunking.
//!
//! - `device` (private) is the only code that talks to `cpal`, compiled with the default
//!   `microphone` feature. Without it every recording fails with
//!   [`AudioError::NoMicrophoneSupport`] and files and typed text still work.
//! - [`AudioCapture`] keeps the whole recording in memory, for single captures (interactive
//!   and hotkey); `max_duration` bounds its memory.
//! - [`ChunkedAudioCapture`] is for meetings: it cuts the stream into silence-aligned chunks and
//!   hands each to a consumer (the meeting spooler) through a bounded channel, so memory stays
//!   bounded however long the meeting runs. With `meeting --system-audio`, `mix` (private) adds
//!   what the computer plays from a second stream, with the microphone as the clock.
//! - The WAV and DSP helpers ([`encode_mono_wav_i16`], [`wav::resample_linear`],
//!   [`split_wav_file_into_chunks`], ...) are pure functions on samples and bytes.
//!
//! All audio leaves this module as mono 16-bit PCM WAV at the configured target rate (16 kHz
//! when unset, never below [`crate::config::MIN_AUDIO_SAMPLE_RATE`]). Both captures report
//! levels over an unbounded channel; a dropped receiver is fine. The chunked capture's callback
//! never blocks: it skips a block when its state is locked and never waits for the consumer.
//! This module writes no files and makes no network requests.

use thiserror::Error;

mod capture;
mod chunks;
#[cfg(feature = "microphone")]
mod device;
#[cfg(not(feature = "microphone"))]
#[path = "audio/no_device.rs"]
mod device;
pub(crate) mod endpoint;
mod mix;
pub(crate) mod speech;
mod wav;

pub use capture::{
    AudioCapture, AudioCaptureResult, AudioLevel, MicProbe, RawCapturedAudio, probe_microphone,
};
#[cfg(test)]
pub(crate) use chunks::chunk_channel;
pub use chunks::{ChunkReceiver, ChunkedAudioCapture, ChunkedCaptureSummary, RawAudioChunk};
pub use device::list_input_devices;
pub use wav::{
    encode_mono_wav_i16, is_wav_bytes, is_wav_file, load_audio_file, load_speech_file,
    prepare_for_speech, split_wav_file_into_chunks,
};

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

    /// The device's input configuration could not be read or uses an unsupported sample format.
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

    /// The device disappeared before a single sample arrived.
    #[error("the microphone stopped working before any audio was recorded: {0}")]
    MicrophoneLost(String),

    /// A WAV that would convert to more than two hours of speech audio (by its header, or found
    /// while converting): see `prepare_for_speech`.
    #[error(
        "the WAV file holds about {} minutes of audio by its header, more than the {} minutes taskvoice converts for speech-to-text in one piece; transcribe a long recording with `taskvoice meeting --file`",
        secs.div_ceil(60),
        limit_secs / 60
    )]
    TooLongToConvert { secs: u64, limit_secs: u64 },

    /// A meeting's WAV file is longer than `meeting.max_duration_secs`, by its header.
    #[error(
        "the WAV file is {secs} seconds long, more than the {limit_secs} seconds `meeting.max_duration_secs` allows"
    )]
    LongerThanMeetingLimit { secs: u64, limit_secs: u64 },

    /// This build has no microphone support (built without the `microphone` feature).
    #[error("this taskvoice was built without microphone support")]
    NoMicrophoneSupport,

    /// What the computer plays cannot be recorded with the device chosen or found
    /// (`meeting --system-audio`).
    #[error("cannot record what the computer plays: {0}")]
    SystemAudio(String),
}
