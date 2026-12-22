//! Stands in for `device.rs` in builds without the `microphone` feature: there is no input
//! device, so every recording fails with [`AudioError::NoMicrophoneSupport`] before it starts.
//! Files, typed text and the MCP server work as usual.

use std::sync::Arc;

use super::AudioError;
use super::capture::{InputSink, StreamErrorState};

/// No device can be opened in this build.
pub(super) enum InputDevice {}

/// No stream can run in this build.
pub(super) enum InputStream {}

impl InputDevice {
    pub(super) fn open(_preferred: Option<&str>) -> Result<Self, AudioError> {
        Err(AudioError::NoMicrophoneSupport)
    }

    pub(super) fn open_system_output(
        _preferred: Option<&str>,
        _microphone: &str,
    ) -> Result<(Self, String), AudioError> {
        Err(AudioError::NoMicrophoneSupport)
    }

    pub(super) fn name(&self) -> &str {
        match *self {}
    }

    pub(super) fn channels(&self) -> usize {
        match *self {}
    }

    pub(super) fn sample_rate(&self) -> u32 {
        match *self {}
    }

    pub(super) fn start(
        self,
        _errors: Arc<StreamErrorState>,
        _sink: impl InputSink,
    ) -> Result<InputStream, AudioError> {
        match self {}
    }
}

/// No input devices exist in this build.
pub fn list_input_devices() -> Vec<String> {
    Vec::new()
}
