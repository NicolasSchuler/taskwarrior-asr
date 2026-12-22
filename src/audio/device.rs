//! The microphone through `cpal`: choosing the input device, reading its default configuration
//! and running its input stream. The only file that uses `cpal`; the `microphone` feature (on by
//! default) compiles it, and `no_device.rs` stands in without it.

use std::sync::Arc;

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{I24, Sample, SampleFormat};

use super::AudioError;
use super::capture::{InputSink, StreamErrorState};

/// An input device chosen for recording, with its default configuration.
pub(super) struct InputDevice {
    device: cpal::Device,
    config: cpal::SupportedStreamConfig,
    name: String,
}

/// A running input stream. Dropping it stops the callback.
pub(super) struct InputStream {
    _stream: cpal::Stream,
}

impl InputDevice {
    /// The configured device (see `select_input_device`), else the system's default input.
    pub(super) fn open(preferred: Option<&str>) -> Result<Self, AudioError> {
        let host = cpal::default_host();
        let (device, name) = select_input_device(&host, preferred)?;
        let config = device
            .default_input_config()
            .map_err(|e| AudioError::ConfigError(e.to_string()))?;
        Ok(Self {
            device,
            config,
            name,
        })
    }

    pub(super) fn name(&self) -> &str {
        &self.name
    }

    pub(super) fn channels(&self) -> usize {
        self.config.channels() as usize
    }

    pub(super) fn sample_rate(&self) -> u32 {
        self.config.sample_rate()
    }

    /// Start delivering input to `sink`; errors the stream reports go to `errors`.
    pub(super) fn start(
        self,
        errors: Arc<StreamErrorState>,
        sink: impl InputSink,
    ) -> Result<InputStream, AudioError> {
        let sample_format = self.config.sample_format();
        let stream_config: cpal::StreamConfig = self.config.into();
        start_input_stream(&self.device, &stream_config, sample_format, errors, sink)
            .map(|stream| InputStream { _stream: stream })
    }
}

/// Whether an error reported by a running input stream means the microphone is gone, so that
/// nothing more will be recorded and the recording should end with what it has.
///
/// `cpal` names the two fatal cases: the device disappeared (`DeviceNotAvailable`, e.g. a headset
/// was unplugged) or the stream must be rebuilt (`StreamInvalidated`). An overrun is a glitch the
/// stream recovers from. Backend-specific errors carry only a description, so for those the text
/// decides (ALSA reports an unplugged USB microphone as `ENODEV: No such device`).
pub fn is_fatal_stream_error(err: &cpal::StreamError) -> bool {
    match err {
        cpal::StreamError::DeviceNotAvailable | cpal::StreamError::StreamInvalidated => true,
        cpal::StreamError::BufferUnderrun => false,
        cpal::StreamError::BackendSpecific { err } => {
            let lower = err.description.to_ascii_lowercase();
            [
                "no such device",
                "no longer available",
                "disconnected",
                "unplugged",
                "device not found",
                "invalidated",
            ]
            .iter()
            .any(|needle| lower.contains(needle))
        }
    }
}

/// Both recording modes accept the same native formats and conversion scales.
fn start_input_stream(
    device: &cpal::Device,
    stream_config: &cpal::StreamConfig,
    sample_format: SampleFormat,
    err_state: Arc<StreamErrorState>,
    mut callback: impl InputSink,
) -> Result<cpal::Stream, AudioError> {
    let err_fn = move |err: cpal::StreamError| {
        err_state.record(err.to_string(), is_fatal_stream_error(&err))
    };

    macro_rules! for_sample {
        ($sample_ty:ty, $conv:expr) => {{
            device
                .build_input_stream(
                    stream_config,
                    move |data: &[$sample_ty], _| callback.on_input(data, $conv),
                    err_fn,
                    None,
                )
                .map_err(|e| AudioError::StreamError(e.to_string()))?
        }};
    }

    let stream = match sample_format {
        SampleFormat::F32 => for_sample!(f32, |s| s),
        SampleFormat::F64 => for_sample!(f64, |s| s as f32),
        SampleFormat::I16 => for_sample!(i16, |s| (s as f32) / (i16::MAX as f32)),
        SampleFormat::U16 => {
            for_sample!(u16, |s| ((s as f32) - 32768.0) / 32768.0)
        }
        SampleFormat::U8 => for_sample!(u8, |s| ((s as f32) - 128.0) / 128.0),
        SampleFormat::I24 => for_sample!(I24, |s: I24| s.to_sample::<f32>()),
        SampleFormat::I32 => for_sample!(i32, |s| (s as f32) / (i32::MAX as f32)),
        other => {
            return Err(AudioError::ConfigError(format!(
                "unsupported sample format: {other:?}"
            )));
        }
    };

    stream
        .play()
        .map_err(|e| AudioError::StreamError(e.to_string()))?;
    Ok(stream)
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_device_loss_and_invalidated_streams_are_fatal() {
        use cpal::{BackendSpecificError, StreamError};
        assert!(is_fatal_stream_error(&StreamError::DeviceNotAvailable));
        assert!(is_fatal_stream_error(&StreamError::StreamInvalidated));
        assert!(!is_fatal_stream_error(&StreamError::BufferUnderrun));
        let backend = |description: &str| StreamError::BackendSpecific {
            err: BackendSpecificError {
                description: description.to_string(),
            },
        };
        assert!(is_fatal_stream_error(&backend(
            "ALSA function 'snd_pcm_poll_descriptors_revents' failed with error 'ENODEV: No such device'"
        )));
        assert!(is_fatal_stream_error(&backend("audio device disconnected")));
        assert!(!is_fatal_stream_error(&backend(
            "unexpected number of frames written"
        )));
    }
}
