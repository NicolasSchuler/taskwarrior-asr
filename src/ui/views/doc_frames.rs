//! Simulated screens for the documentation pictures that `demo/record-docs.sh` makes: the
//! recording, transcribing and structuring frames, drawn by the same view functions as a live
//! capture but fed with synthetic microphone levels. Nothing here opens a microphone, reads keys
//! or talks to a server. The meeting screens use the same helpers in `meeting::doc_frames`.
//!
//! The writing tests are ignored by default. With `DOC_FRAMES_DIR` set, they write asciicast v2
//! files there, which the script renders with `agg` like its live recordings.

use std::fmt::Write as _;
use std::path::Path;
use std::time::{Duration, Instant};

use chrono::Local;
use serde_json::{Value, json};

use super::{
    AfterRecording, CaptureInput, Progress, RecordingStatus, RenderEnv, render_processing_keys,
    render_recording_frame, render_structuring_frame, render_transcribing_frame,
    responsive_waveform_width,
};
use crate::ui::waveform::WaveformMeter;

/// The terminal width of every documentation recording.
pub(crate) const COLS: usize = 78;
/// The recording picture's height: the prompt and the four rows of the recording frame.
const ROWS: usize = 6;
/// The README's example sentence and the sandbox's repository.
const TRANSCRIPT: &str = "Send the draft tomorrow. The editor needs a PDF. I finished the figures.";
const REPO: &str = "paper";
/// One microphone level block lasts 1/30 s; a frame is drawn every 0.1 s.
const BLOCK: Duration = Duration::from_millis(33);
pub(crate) const FRAME_SECS: f64 = 0.1;

/// An asciicast v2 recording built frame by frame and redrawn in place the way the inline
/// renderer does it: back to the first row of the previous frame, clear below, draw.
pub(crate) struct Cast {
    rows: usize,
    t: f64,
    events: Vec<Value>,
    drawn_rows: usize,
}

impl Cast {
    /// An empty recording of a terminal `rows` high.
    pub(crate) fn new(rows: usize) -> Self {
        Self {
            rows,
            t: 0.0,
            events: Vec::new(),
            drawn_rows: 0,
        }
    }

    /// Write `data` `after` seconds after the previous event.
    pub(crate) fn out(&mut self, after: f64, data: &str) {
        self.t += after;
        let t = (self.t * 1000.0).round() / 1000.0;
        self.events.push(json!([t, "o", data]));
    }

    /// Replace the previous frame with `rows`, `after` seconds after the previous event.
    pub(crate) fn frame(&mut self, after: f64, rows: &[String]) {
        let mut data = String::new();
        if self.drawn_rows > 1 {
            let _ = write!(data, "\x1b[{}A", self.drawn_rows - 1);
        }
        data.push_str("\r\x1b[J");
        data.push_str(&rows.join("\r\n"));
        self.drawn_rows = rows.len();
        self.out(after, &data);
    }

    /// Print `text` where the cursor is and end the line: what a command prints to the
    /// scrollback. The next frame starts below it.
    pub(crate) fn print(&mut self, after: f64, text: &str) {
        self.drawn_rows = 0;
        self.out(after, &format!("{}\r\n", text.replace('\n', "\r\n")));
    }

    /// Erase the current frame, leaving the cursor where it started.
    pub(crate) fn clear(&mut self, after: f64) {
        self.frame(after, &[]);
    }

    /// Everything the recording prints, escape sequences included.
    pub(crate) fn text(&self) -> String {
        self.events
            .iter()
            .filter_map(|event| event[2].as_str())
            .collect()
    }

    /// Write the recording as `name` in `DOC_FRAMES_DIR`; without that variable, do nothing.
    pub(crate) fn write_to_doc_frames_dir(&self, name: &str) -> std::io::Result<()> {
        match std::env::var_os("DOC_FRAMES_DIR") {
            Some(dir) => self.write(&Path::new(&dir).join(name)),
            None => Ok(()),
        }
    }

    fn write(&self, path: &Path) -> std::io::Result<()> {
        let header = json!({"version": 2, "width": COLS, "height": self.rows});
        let mut text = format!("{header}\n");
        for event in &self.events {
            let _ = writeln!(text, "{event}");
        }
        std::fs::write(path, text)
    }
}

/// A speech-like level for block `i`: about four syllables per second, louder and quieter
/// phrases, and short pauses between the three sentences. Deterministic, so every run draws the
/// same picture.
fn speech_level(i: usize) -> f32 {
    let t = i as f32 * BLOCK.as_secs_f32();
    let pause = [(1.55, 1.85), (3.1, 3.4)]
        .iter()
        .any(|&(from, to)| (from..to).contains(&t));
    if t < 0.25 || pause {
        return 0.001;
    }
    let syllable = (t * 2.0 * std::f32::consts::TAU).sin().powi(2);
    let phrase = 0.45 + 0.55 * (t * 1.3).sin().abs();
    let jitter = ((i * 7919) % 17) as f32 / 17.0;
    0.003 + 0.08 * syllable * phrase * (0.5 + 0.5 * jitter)
}

/// Feed `meter` the three level blocks of frame `frame` (0.1 s) of simulated speech, timed from
/// `start`.
pub(crate) fn push_speech(meter: &mut WaveformMeter, start: Instant, frame: usize) {
    for block in 0..3 {
        let i = frame * 3 + block;
        let rms = speech_level(i);
        let at = start + BLOCK * u32::try_from(i).unwrap_or(u32::MAX);
        meter.push_at(rms, (rms * 4.0).min(0.6), false, at);
    }
}

pub(crate) fn env() -> RenderEnv {
    RenderEnv {
        now: Local::now(),
        width: COLS,
        color: true,
        animations: true,
    }
}

/// Type `command` after a `$ ` prompt and press Enter; the cursor is hidden from then on.
pub(crate) fn type_command(cast: &mut Cast, command: &str) {
    cast.out(0.0, "$ ");
    for (i, ch) in command.chars().enumerate() {
        cast.out(if i == 0 { 0.6 } else { 0.07 }, &ch.to_string());
    }
    cast.out(0.4, "\r\n\x1b[?25l");
}

/// `taskvoice` in the `paper` repository: five seconds of simulated speech, then transcribing
/// and structuring until Review would open.
fn recording_cast() -> Cast {
    let mut cast = Cast::new(ROWS);
    type_command(&mut cast, "taskvoice");

    let mut meter = WaveformMeter::new(responsive_waveform_width(COLS));
    let start = Instant::now();
    let frames = 48;
    for frame in 0..=frames {
        push_speech(&mut meter, start, frame);
        let status = RecordingStatus {
            elapsed: Duration::from_secs_f64(frame as f64 * FRAME_SECS),
            paused: false,
            microphone: "MacBook Pro Microphone",
            stream_warning: None,
            confirm_discard: false,
            stopping_in_secs: None,
            then: AfterRecording::Review,
        };
        let rows = render_recording_frame(&meter, &status, Some(REPO), env());
        cast.frame(if frame == 0 { 0.05 } else { FRAME_SECS }, &rows);
    }

    let ticks = |n: usize, model: &'static str| {
        (0..n).map(move |tick| Progress {
            tick,
            model,
            elapsed: Duration::from_secs_f64(tick as f64 * FRAME_SECS),
        })
    };
    let RenderEnv { width, color, .. } = env();
    let keys = render_processing_keys(false, "discard", width, color);
    for progress in ticks(14, "whisper-large-v3") {
        let mut rows =
            render_transcribing_frame(progress, Some(REPO), CaptureInput::Microphone, env());
        rows.push(keys.clone());
        cast.frame(FRAME_SECS, &rows);
    }
    for progress in ticks(18, "qwen3-8b") {
        let mut rows = render_structuring_frame(
            progress,
            TRANSCRIPT,
            Some(REPO),
            CaptureInput::Microphone,
            env(),
        );
        rows.push(keys.clone());
        cast.frame(FRAME_SECS, &rows);
    }
    cast
}

#[test]
#[ignore = "writes the simulated documentation recording; run by demo/record-docs.sh"]
fn write_simulated_recording_cast() {
    recording_cast()
        .write_to_doc_frames_dir("recording.cast")
        .expect("write the recording cast");
}

#[test]
fn the_simulated_recording_shows_every_stage_before_review() {
    let cast = recording_cast();
    assert!(cast.events.len() > 60, "{} events", cast.events.len());
    assert!(cast.drawn_rows <= ROWS);
    let text = cast.text();
    for stage in [
        "Recording",
        "Transcribing",
        "Sorting into tasks",
        "editor needs a PDF",
    ] {
        assert!(text.contains(stage), "missing {stage}");
    }
    assert!(
        !text.contains("No sound"),
        "the simulated speech must not look quiet"
    );
}
