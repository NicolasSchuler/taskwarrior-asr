//! Pure WAV and DSP helpers: recognizing, decoding, splitting, downmixing, resampling and
//! encoding audio held in memory or read from a file. No device, no network.

use std::f64::consts::PI;
use std::fs;
use std::io::{Cursor, Read};
use std::path::Path;

use hound::{SampleFormat as HoundSampleFormat, WavReader, WavSpec, WavWriter};

use super::AudioError;
use super::chunks::ChunkLimits;
use crate::config::MIN_AUDIO_SAMPLE_RATE;

/// Highest plausible input sample rate (768 kHz studio DXD PCM). Rejecting bogus header rates
/// prevents tiny malformed WAV files from allocating gigabytes for a sinc filter LUT.
pub(super) const MAX_INPUT_SAMPLE_RATE: u32 = 768_000;

/// Mono 16-bit WAV chunk at the target sample rate, produced by splitting a long WAV file.
#[derive(Debug, Clone)]
pub struct EncodedAudioChunk {
    pub index: usize,
    pub start_secs: f64,
    pub end_secs: f64,
    pub peak_rms: f32,
    pub wav_bytes: Vec<u8>,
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
    let src_rate = spec.sample_rate;
    if src_rate == 0 || src_rate > MAX_INPUT_SAMPLE_RATE {
        return Err(AudioError::EncodeError(format!(
            "WAV input sample rate ({src_rate} Hz) is outside the supported range"
        )));
    }
    let dst_rate = if target_sample_rate == 0 {
        16_000
    } else {
        target_sample_rate.max(MIN_AUDIO_SAMPLE_RATE)
    };

    if let Some(max_secs) = max_duration_secs.filter(|&s| s > 0) {
        let header_secs = (reader.duration() as f64) / (src_rate as f64);
        if header_secs > (max_secs as f64) + 1.0 {
            return Err(AudioError::LongerThanMeetingLimit {
                secs: header_secs.ceil() as u64,
                limit_secs: max_secs,
            });
        }
    }

    let limits = ChunkLimits::new(src_rate, dst_rate, target_chunk_secs);
    let src_soft_len = limits.soft;
    let src_flush_threshold = limits.hard;
    let src_window_len = src_flush_threshold - src_soft_len;
    let src_step = ((src_rate as usize) / 5).max(1);

    let mut mono_buf: Vec<f32> =
        Vec::with_capacity(src_flush_threshold.min(reader.duration() as usize));
    let mut total_src_frames: u64 = 0;
    let mut chunk_start_frame: u64 = 0;
    let mut chunk_index: usize = 0;

    let mut flush_chunk = |slice: &[f32], start_frame: u64, idx: usize| -> Result<(), AudioError> {
        let resampled = resample_for_wav(slice, src_rate, dst_rate)?;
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
/// silence-aligned chunks. With `c = max(target_chunk_secs, 15)`, each chunk but the last is cut
/// at the quietest point between `c - 5` and `c + 15` seconds, subject to the PCM buffer cap.
#[cfg(test)]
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

/// The sample rate speech-to-text works at: Whisper, Parakeet and most hosted models resample
/// their input to it, and microphone captures are recorded at it unless configured otherwise.
pub const SPEECH_SAMPLE_RATE: u32 = 16_000;

/// Length of the pieces a long WAV is converted in; it bounds the memory the conversion needs
/// (see [`stream_wav_into_chunks`]). Pieces are joined at their quietest point.
const SPEECH_CONVERSION_CHUNK_SECS: u64 = 120;

/// The most audio a WAV is converted for speech-to-text in one piece: two hours, 230 MB at
/// 16 kHz. The converted samples are held in memory once, so this bounds what a file can make
/// taskvoice allocate, also a small one whose header claims a very low sample rate (a 1 Hz
/// header grows 16,000 times). A longer recording is a meeting: `taskvoice meeting --file`
/// transcribes it in chunks.
pub const MAX_SPEECH_CONVERSION_SECS: u64 = 2 * 60 * 60;

/// An audio file given on the command line, read for transcription: see [`load_audio_file`]
/// and [`prepare_for_speech`].
pub fn load_speech_file(path: &Path) -> Result<(Vec<u8>, String), AudioError> {
    let (bytes, filename) = load_audio_file(path)?;
    Ok((prepare_for_speech(bytes)?, filename))
}

/// `bytes` as 16 kHz mono 16-bit PCM WAV, the format speech servers work in, when they are a WAV
/// in another format: a 48 kHz stereo file shrinks to a sixth before upload. Anything else is
/// returned unchanged, as it was always sent: a WAV already in that format, other formats (MP3,
/// FLAC, ...), and WAV files the decoder cannot read.
///
/// # Errors
///
/// [`AudioError::TooLongToConvert`] for a WAV that would convert to more than
/// [`MAX_SPEECH_CONVERSION_SECS`] of audio, by its header or while converting. It is refused,
/// never sent unconverted: its header may lie about its rate.
pub fn prepare_for_speech(bytes: Vec<u8>) -> Result<Vec<u8>, AudioError> {
    let Ok(reader) = WavReader::new(Cursor::new(&bytes)) else {
        return Ok(bytes);
    };
    let spec = reader.spec();
    let speech_format = spec.channels == 1
        && spec.sample_rate == SPEECH_SAMPLE_RATE
        && spec.bits_per_sample == 16
        && spec.sample_format == HoundSampleFormat::Int;
    if speech_format {
        return Ok(bytes);
    }
    match convert_to_speech_wav(reader) {
        Ok(wav) => Ok(wav),
        Err(err @ AudioError::TooLongToConvert { .. }) => Err(err),
        Err(_) => Ok(bytes),
    }
}

/// Decode, downmix and resample in bounded pieces, writing one 16 kHz mono WAV as they come.
/// Refused before any work when the header promises more than [`MAX_SPEECH_CONVERSION_SECS`],
/// and stopped as soon as the output passes it.
fn convert_to_speech_wav<R: Read>(reader: WavReader<R>) -> Result<Vec<u8>, AudioError> {
    let max_frames = MAX_SPEECH_CONVERSION_SECS * u64::from(SPEECH_SAMPLE_RATE);
    let source_rate = u64::from(reader.spec().sample_rate.max(1));
    let promised =
        u64::from(reader.duration()).saturating_mul(u64::from(SPEECH_SAMPLE_RATE)) / source_rate;
    let too_long = |frames: u64| AudioError::TooLongToConvert {
        secs: frames / u64::from(SPEECH_SAMPLE_RATE),
        limit_secs: MAX_SPEECH_CONVERSION_SECS,
    };
    if promised > max_frames {
        return Err(too_long(promised));
    }
    let spec = WavSpec {
        channels: 1,
        sample_rate: SPEECH_SAMPLE_RATE,
        bits_per_sample: 16,
        sample_format: HoundSampleFormat::Int,
    };
    let capacity = usize::try_from(promised.saturating_mul(2).saturating_add(64)).unwrap_or(0);
    let mut cursor = Cursor::new(Vec::with_capacity(capacity));
    let mut writer =
        WavWriter::new(&mut cursor, spec).map_err(|e| AudioError::EncodeError(e.to_string()))?;
    let mut written: u64 = 0;
    stream_wav_into_chunks(
        reader,
        SPEECH_CONVERSION_CHUNK_SECS,
        SPEECH_SAMPLE_RATE,
        None,
        |chunk| {
            let piece = WavReader::new(Cursor::new(chunk.wav_bytes))
                .map_err(|e| AudioError::EncodeError(e.to_string()))?;
            written += u64::from(piece.duration());
            if written > max_frames {
                // The header understated the audio.
                return Err(too_long(written));
            }
            for sample in piece.into_samples::<i16>() {
                writer
                    .write_sample(sample.map_err(|e| AudioError::EncodeError(e.to_string()))?)
                    .map_err(|e| AudioError::EncodeError(e.to_string()))?;
            }
            Ok(())
        },
    )?;
    validate_wav_size(SPEECH_SAMPLE_RATE, written)?;
    writer
        .finalize()
        .map_err(|e| AudioError::EncodeError(e.to_string()))?;
    Ok(cursor.into_inner())
}

/// Downmix interleaved multi-channel f32 samples to mono f32.
#[cfg(test)]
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

/// A mono 16-bit WAV must fit both the PCM byte rate and the RIFF size into 32 bits.
/// Check before allocating an output vector or converting a zero rate to a duration.
fn validate_wav_size(sample_rate: u32, frames: u64) -> Result<(), AudioError> {
    if sample_rate == 0 || sample_rate.checked_mul(2).is_none() {
        return Err(AudioError::EncodeError("invalid WAV sample rate".into()));
    }
    if frames > u64::from((u32::MAX - 44) / 2) {
        return Err(AudioError::EncodeError(
            "recording exceeds the WAV size limit".into(),
        ));
    }
    Ok(())
}

pub(super) fn resample_for_wav(
    samples: &[f32],
    source: u32,
    target: u32,
) -> Result<Vec<f32>, AudioError> {
    if source == 0 || source > MAX_INPUT_SAMPLE_RATE {
        return Err(AudioError::EncodeError(format!(
            "input sample rate ({source} Hz) is outside the supported range"
        )));
    }
    let frames = (samples.len() as u64)
        .saturating_mul(u64::from(target))
        .div_ceil(u64::from(source));
    validate_wav_size(target, frames)?;
    Ok(resample_linear(samples, source, target))
}

/// Resample mono `f32` audio from `src_rate` to `dst_rate`.
///
/// Only upsampling interpolates linearly. Downsampling, the usual case (device rate to 16 kHz),
/// low-pass filters at the target Nyquist frequency with a 3-lobe Hann-windowed sinc, so
/// content above it does not alias into speech. The filter kernels are computed once per call:
/// one for integer ratios, 64 fractional phases otherwise. Near the edges the in-range taps are
/// renormalized. Downsampled output is clamped to [-1.0, 1.0].
pub fn resample_linear(input: &[f32], src_rate: u32, dst_rate: u32) -> Vec<f32> {
    if input.is_empty() || src_rate == 0 || dst_rate == 0 || src_rate == dst_rate {
        return input.to_vec();
    }

    let ratio = (src_rate as f64) / (dst_rate as f64);
    let out_len = ((input.len() as f64) / ratio).round().max(1.0) as usize;
    let mut out = Vec::with_capacity(out_len);

    if src_rate > dst_rate && ratio > 64.0 {
        // Extreme downsampling ratios (e.g. direct caller with unusual rates) use a box-average
        // decimator so kernel construction stays O(1) memory instead of allocating huge LUTs.
        let len = input.len();
        for i in 0..out_len {
            let start = (((i as f64) * ratio).floor() as usize).min(len - 1);
            let end = ((((i + 1) as f64) * ratio).ceil() as usize).clamp(start + 1, len);
            let sum: f64 = input[start..end].iter().map(|&s| f64::from(s)).sum();
            let avg = (sum / ((end - start) as f64)) as f32;
            out.push(avg.clamp(-1.0, 1.0));
        }
        return out;
    }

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
            // Fractional ratios (e.g. 44.1 kHz -> 16 kHz): each output sample uses the kernel of
            // the nearest of `PHASES` fractional offsets.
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
    validate_wav_size(sample_rate, samples.len() as u64)?;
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
    use crate::audio::RawAudioChunk;
    use std::f32::consts::TAU;

    fn spec_of(wav: &[u8]) -> (WavSpec, u32) {
        let reader = WavReader::new(Cursor::new(wav)).unwrap();
        (reader.spec(), reader.duration())
    }

    /// How the conversion worked before it wrote as it went: every sample collected, then
    /// encoded with their count known.
    fn collected_then_encoded(original: &[u8]) -> Vec<u8> {
        let mut samples: Vec<i16> = Vec::new();
        let reader = WavReader::new(Cursor::new(original)).unwrap();
        stream_wav_into_chunks(
            reader,
            SPEECH_CONVERSION_CHUNK_SECS,
            SPEECH_SAMPLE_RATE,
            None,
            |chunk| {
                let piece = WavReader::new(Cursor::new(chunk.wav_bytes)).unwrap();
                samples.extend(piece.into_samples::<i16>().map(Result::unwrap));
                Ok(())
            },
        )
        .unwrap();
        let spec = WavSpec {
            channels: 1,
            sample_rate: SPEECH_SAMPLE_RATE,
            bits_per_sample: 16,
            sample_format: HoundSampleFormat::Int,
        };
        let mut cursor = Cursor::new(Vec::new());
        let mut writer = WavWriter::new(&mut cursor, spec).unwrap();
        let mut ints = writer.get_i16_writer(u32::try_from(samples.len()).unwrap());
        for sample in samples {
            ints.write_sample(sample);
        }
        ints.flush().unwrap();
        writer.finalize().unwrap();
        cursor.into_inner()
    }

    /// A WAV of `frames` silent 16-bit mono samples whose header says `rate` Hz.
    fn wav_at_rate(rate: u32, frames: usize) -> Vec<u8> {
        let spec = WavSpec {
            channels: 1,
            sample_rate: rate,
            bits_per_sample: 16,
            sample_format: HoundSampleFormat::Int,
        };
        let mut cursor = Cursor::new(Vec::new());
        let mut writer = WavWriter::new(&mut cursor, spec).unwrap();
        for _ in 0..frames {
            writer.write_sample(0_i16).unwrap();
        }
        writer.finalize().unwrap();
        cursor.into_inner()
    }

    /// A small file whose header claims a very low rate would grow up to 16,000 times when
    /// converted: it is refused from the header, before anything is decoded or allocated, and
    /// never sent as it is. Within the limit, a low rate still converts.
    #[test]
    fn a_wav_converting_to_more_than_the_limit_is_refused_from_its_header() {
        let frames = usize::try_from(MAX_SPEECH_CONVERSION_SECS).unwrap() + 1;
        let tiny = wav_at_rate(1, frames);
        assert!(tiny.len() < 16 * 1024, "{}", tiny.len());
        let err = prepare_for_speech(tiny).unwrap_err();
        assert!(
            matches!(
                err,
                AudioError::TooLongToConvert {
                    limit_secs: MAX_SPEECH_CONVERSION_SECS,
                    ..
                }
            ),
            "{err:?}"
        );
        assert!(
            err.to_string().contains("taskvoice meeting --file"),
            "{err}"
        );

        let short = prepare_for_speech(wav_at_rate(100, 50)).unwrap();
        let (spec, duration) = spec_of(&short);
        assert_eq!((spec.sample_rate, duration), (16_000, 8_000));
    }

    #[test]
    fn speech_preparation_downmixes_and_resamples_other_wavs_only() {
        // 2.5 minutes of 48 kHz stereo crosses a conversion piece boundary.
        let frames = 48_000 * 150;
        let stereo: Vec<f32> = (0..frames)
            .flat_map(|i| {
                let s = (TAU * 300.0 * i as f32 / 48_000.0).sin() * 0.4;
                [s, -s * 0.5]
            })
            .collect();
        let spec = WavSpec {
            channels: 2,
            sample_rate: 48_000,
            bits_per_sample: 32,
            sample_format: HoundSampleFormat::Float,
        };
        let mut cursor = Cursor::new(Vec::new());
        let mut writer = WavWriter::new(&mut cursor, spec).unwrap();
        for s in &stereo {
            writer.write_sample(*s).unwrap();
        }
        writer.finalize().unwrap();
        let original = cursor.into_inner();

        let prepared = prepare_for_speech(original.clone()).unwrap();
        assert_eq!(
            prepared,
            collected_then_encoded(&original),
            "writing as it converts sends the same bytes as collecting first"
        );
        let (spec, duration) = spec_of(&prepared);
        assert_eq!(
            (spec.channels, spec.sample_rate, spec.bits_per_sample),
            (1, 16_000, 16)
        );
        assert!(
            (i64::from(duration) - 16_000 * 150).abs() <= 4,
            "{duration}"
        );
        assert!(prepared.len() * 11 < original.len());
        // The tone survives at the level of the mono mix: (0.4 - 0.2) / 2 = 0.1 peak.
        let reader = WavReader::new(Cursor::new(&prepared)).unwrap();
        let samples: Vec<f32> = reader
            .into_samples::<i16>()
            .map(|s| f32::from(s.unwrap()) / 32_767.0)
            .collect();
        let rms = (samples.iter().map(|s| s * s).sum::<f32>() / samples.len() as f32).sqrt();
        assert!((rms - 0.1 / 2f32.sqrt()).abs() < 0.005, "{rms}");

        let speech = encode_mono_wav_i16(&[0.1; 1_600], 16_000).unwrap();
        assert_eq!(prepare_for_speech(speech.clone()).unwrap(), speech);
        for other in [
            b"ID3 compressed".to_vec(),
            b"RIFF\0\0\0\0WAVEjunk".to_vec(),
            Vec::new(),
        ] {
            assert_eq!(prepare_for_speech(other.clone()).unwrap(), other);
        }
    }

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
        // The split should land inside the 16..18 s silence gap.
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
        assert!(matches!(
            err,
            AudioError::LongerThanMeetingLimit {
                secs: 4,
                limit_secs: 2
            }
        ));
    }

    #[test]
    fn impossible_wav_rates_fail_before_resampling_or_duration_conversion() {
        let chunk = RawAudioChunk {
            index: 0,
            start_secs: 0.0,
            end_secs: 1.0,
            mono_samples: vec![0.1; 1000],
            source_sample_rate: 1000,
            target_sample_rate: 0,
            peak_rms: 0.1,
        };
        assert!(matches!(
            chunk.encode_wav(),
            Err(AudioError::EncodeError(_))
        ));
        let huge_rate = RawAudioChunk {
            target_sample_rate: u32::MAX,
            ..chunk
        };
        assert!(matches!(
            huge_rate.encode_wav(),
            Err(AudioError::EncodeError(_))
        ));
        assert!(encode_mono_wav_i16(&[0.0], u32::MAX).is_err());
    }

    #[test]
    fn find_quietest_split_terminates_at_tiny_window() {
        let samples = vec![0.1_f32; 64];
        let idx = find_quietest_split(&samples, 10, 50, 1);
        assert!((10..=50).contains(&idx));
    }

    #[test]
    fn extreme_sample_rates_are_rejected_for_wav_and_bounded_in_resampler() {
        assert!(resample_for_wav(&[0.0; 8], u32::MAX, 16_000).is_err());
        let out = resample_linear(&[0.25_f32; 4], u32::MAX, 1);
        assert_eq!(out.len(), 1);
    }
}
