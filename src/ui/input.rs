//! Terminal input for interactive screens: keyboard events, cancellation and repeated-key
//! handling, and reading a line at a prompt ([`read_prompt_line`]). Every read goes through
//! [`crate::tty`], which notices a terminal that hung up.

use crate::shutdown::termination_requested;
use crate::tty;
use crate::ui::UiContext;
use crate::ui::views::{LeavingReview, render_processing_keys};
use crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use std::io;
use std::time::{Duration, Instant};

/// Poll keyboard events briefly during async stages so `Esc` / `Ctrl+C` (or SIGTERM / SIGHUP)
/// cancels cleanly. Callers that must tell the two apart check [`termination_requested`].
pub(crate) fn poll_cancel_key(ui: UiContext) -> bool {
    if termination_requested() {
        return true;
    }
    if !ui.is_tty {
        return false;
    }
    while let Ok(true) = tty::poll_event(Duration::ZERO) {
        if let Ok(Event::Key(key)) = tty::read_event()
            && matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat)
            && matches!(
                (key.code, key.modifiers),
                (KeyCode::Esc, _)
                    | (KeyCode::Char('c'), KeyModifiers::CONTROL)
                    | (KeyCode::Char('q'), KeyModifiers::NONE)
            )
        {
            return true;
        }
    }
    false
}

/// Drain any queued key events before entering interactive Review or after mutations so
/// accidental type-ahead can never auto-commit or trigger extra actions.
pub(crate) fn drain_pending_key_events(ui: UiContext) {
    if !ui.is_tty {
        return;
    }
    while let Ok(true) = tty::poll_event(Duration::ZERO) {
        let _ = tty::read_event();
    }
}

/// Recordings longer than this ask ("Discard this recording? \[y\] yes") before they are discarded;
/// shorter ones, most likely started by accident, are discarded at once.
pub(crate) const RECORDING_DISCARD_CONFIRM_AFTER: Duration = Duration::from_secs(5);

/// Two cancel-key presses count as separate presses only when more than this apart.
///
/// Without the keyboard protocol's event types (which taskvoice does not request), terminals
/// deliver a held key's auto-repeats as ordinary presses, so "pressed twice" and "held down" look
/// the same except for timing. A held key repeats first after the keyboard's initial repeat
/// delay and then every few tens of milliseconds. Initial repeat delays are typically well under
/// a second, so one second stays above them. While the discard question is open
/// ([`answer_discard_question`]), a cancel key inside this gap is taken for the key that opened
/// it, still held down, and changes nothing; only a separate press closes the question. Holding
/// the key can never discard: that takes `y`.
pub(crate) const HELD_KEY_GAP: Duration = Duration::from_secs(1);

/// When the last cancel-key event arrived, so a held key can be told from a new press.
#[derive(Debug, Default)]
pub(crate) struct LastCancelKey(Option<Instant>);

impl LastCancelKey {
    /// Time since the previous cancel-key event (`None` before the first one); when `cancel_key`
    /// is true, remember `now` as the latest such event.
    pub(crate) fn since_previous(&mut self, cancel_key: bool, now: Instant) -> Option<Duration> {
        let since = self.0.map(|at| now.saturating_duration_since(at));
        if cancel_key {
            self.0 = Some(now);
        }
        since
    }
}

/// When a held key's presses arrive, from the first: the first auto-repeat after `initial_delay`,
/// then one every `interval`, for `held` in total. Terminals without key event types report every
/// one of them as a press.
#[cfg(test)]
pub(crate) fn held_key_press_times(
    initial_delay: Duration,
    interval: Duration,
    held: Duration,
) -> Vec<Duration> {
    let mut times = vec![Duration::ZERO];
    let mut at = initial_delay;
    while at <= held {
        times.push(at);
        at += interval;
    }
    times
}

/// Key repeat timings to test against: (initial delay, interval), held for five seconds.
#[cfg(test)]
pub(crate) const HELD_KEY_TIMINGS: [(u64, u64); 4] = [(400, 30), (500, 50), (600, 100), (900, 33)];

/// Whether `key` is Esc or plain `q` (the keys that ask before discarding), other than its
/// release. Modified `q` chords (`Ctrl+q`, `Alt+q`) are ignored.
pub(crate) fn is_discard_key(key: &KeyEvent) -> bool {
    if key.kind == KeyEventKind::Release {
        return false;
    }
    match key.code {
        KeyCode::Esc => true,
        KeyCode::Char('q') => !key.modifiers.intersects(
            KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER | KeyModifiers::META,
        ),
        _ => false,
    }
}

/// Whether a cancel-key press `since_previous` the last cancel-key event is a separate press
/// rather than the auto-repeat of a held key (see [`HELD_KEY_GAP`]).
fn is_separate_press(since_previous: Option<Duration>) -> bool {
    since_previous.is_none_or(|gap| gap > HELD_KEY_GAP)
}

/// What a key means for discarding a recording or a capture in Review.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DiscardKey {
    /// Discard now.
    Discard,
    /// Open the "Discard …? \[y\] yes · \[Esc\] keep …" question.
    Ask,
    /// The question was open and this key closed it: keep going. The key does nothing else.
    Keep,
    /// The question is open and stays open; the key does nothing (the cancel key that opened it
    /// still held down, or a key the question does not take).
    Ignore,
    /// Nothing to do with discarding: the view handles the key as usual.
    Other,
}

/// What a key does while a "Discard …?" question is open. `cancel_key`: whether the key is one
/// of the screen's cancel keys (those that open the question); `since_previous_cancel_key` is the
/// time since the previous cancel-key event ([`LastCancelKey`]).
///
/// - `y` discards at once.
/// - `n`, or a cancel key pressed separately (more than [`HELD_KEY_GAP`] after the previous
///   cancel-key event), keeps going and closes the question.
/// - A cancel key inside the gap is the key that opened the question, still held down (or a quick
///   double tap): the question stays open.
/// - Every other key, and every release or reported auto-repeat, is ignored: while the question is
///   open no key acts on the screen behind it. Screens that take more keys here (Enter finishing a
///   recording, Ctrl-C discarding) check them first.
pub(crate) fn answer_discard_question(
    key: &KeyEvent,
    cancel_key: bool,
    since_previous_cancel_key: Option<Duration>,
) -> DiscardKey {
    if key.kind != KeyEventKind::Press {
        return DiscardKey::Ignore;
    }
    if cancel_key {
        return if is_separate_press(since_previous_cancel_key) {
            DiscardKey::Keep
        } else {
            DiscardKey::Ignore
        };
    }
    if key
        .modifiers
        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER)
    {
        return DiscardKey::Ignore;
    }
    match key.code {
        KeyCode::Char('y' | 'Y') => DiscardKey::Discard,
        KeyCode::Char('n' | 'N') => DiscardKey::Keep,
        _ => DiscardKey::Ignore,
    }
}

/// Decide what `key` does about discarding; `question_open`: the "Discard …?" question shows;
/// `since_previous_cancel_key` is the time since the previous Esc / q event ([`LastCancelKey`]).
///
/// - Ctrl-C discards at once.
/// - While the question is open, [`answer_discard_question`] decides, with Esc and q as the
///   cancel keys.
/// - Otherwise Esc and q discard at once when `confirm` is false, and open the question when it
///   is true. Auto-repeats reported as such (`KeyEventKind::Repeat`) do neither.
pub(crate) fn discard_key(
    key: &KeyEvent,
    question_open: bool,
    confirm: bool,
    since_previous_cancel_key: Option<Duration>,
) -> DiscardKey {
    if key.kind != KeyEventKind::Release
        && key.code == KeyCode::Char('c')
        && key.modifiers.contains(KeyModifiers::CONTROL)
    {
        return DiscardKey::Discard;
    }
    if question_open {
        return answer_discard_question(key, is_discard_key(key), since_previous_cancel_key);
    }
    match key.kind {
        KeyEventKind::Press if is_discard_key(key) && confirm => DiscardKey::Ask,
        KeyEventKind::Press if is_discard_key(key) => DiscardKey::Discard,
        _ => DiscardKey::Other,
    }
}

/// [`discard_key`] for the recording view: only a recording longer than
/// [`RECORDING_DISCARD_CONFIRM_AFTER`] asks first, and Enter still sends the recording while the
/// question is open (as in meeting recording).
pub(crate) fn recording_discard_key(
    key: &KeyEvent,
    question_open: bool,
    recorded: Duration,
    since_previous_cancel_key: Option<Duration>,
) -> DiscardKey {
    if question_open && key.code == KeyCode::Enter && key.kind == KeyEventKind::Press {
        return DiscardKey::Other;
    }
    discard_key(
        key,
        question_open,
        recorded > RECORDING_DISCARD_CONFIRM_AFTER,
        since_previous_cancel_key,
    )
}

/// What is being transcribed or structured, which decides whether cancelling asks first.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ProcessingInput {
    /// A microphone recording of this length. Its only copy is the in-flight spool (or memory,
    /// when the spool could not be written), so cancelling deletes it for good.
    Microphone(Duration),
    /// An audio file passed with `--file`, or a saved capture `retry` runs again; the file stays
    /// where it is when processing is cancelled.
    File,
    /// Typed or piped text (`taskvoice text`), still on the user's screen or in their shell.
    Text,
    /// A question for `taskvoice ask`; nothing is saved from it on cancel.
    Question,
}

impl ProcessingInput {
    /// Whether cancelling asks first ("Discard the recording? \[y\] yes"): only for a microphone
    /// recording longer than [`RECORDING_DISCARD_CONFIRM_AFTER`], as during the recording itself.
    fn asks_before_discard(self) -> bool {
        matches!(self, Self::Microphone(recorded) if recorded > RECORDING_DISCARD_CONFIRM_AFTER)
    }
}

/// [`discard_key`] while a capture is transcribed or structured. Ctrl-C discards at once. Esc
/// and q discard at once unless `input` [asks first](ProcessingInput::asks_before_discard),
/// in which case it opens the question as during the recording. `since_previous_esc` is the time
/// since the previous Esc event ([`LastCancelKey`]).
pub(crate) fn processing_discard_key(
    key: &KeyEvent,
    question_open: bool,
    input: ProcessingInput,
    since_previous_esc: Option<Duration>,
) -> DiscardKey {
    let confirm = input.asks_before_discard();
    // Without the question, an Esc or q reported as an auto-repeat cancels like a press.
    if !confirm && is_discard_key(key) && key.kind == KeyEventKind::Repeat {
        return DiscardKey::Discard;
    }
    discard_key(key, question_open, confirm, since_previous_esc)
}

/// The cancel keys while a capture is transcribed or structured (see
/// [`processing_discard_key`]): whether the "Discard the recording?" question shows and when the
/// last Esc arrived. One value spans transcription and structuring, so a question shown during
/// one stage can be answered in the next.
#[derive(Debug)]
pub(crate) struct ProcessingCancel {
    input: ProcessingInput,
    /// What becomes of the capture when it is stopped now.
    leaving: LeavingReview,
    pub(crate) notice_showing: bool,
    last_esc: LastCancelKey,
}

/// What [`ProcessingCancel::poll`] found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ProcessingPoll {
    /// Keep processing; the frame is unchanged.
    Continue,
    /// Keep processing; the notice appeared or went away, so the frame must be drawn again.
    NoticeChanged,
    /// Stop: the user discarded the capture, or a termination signal arrived (callers tell the
    /// two apart with [`termination_requested`]).
    Cancel,
}

impl ProcessingCancel {
    pub(crate) fn new(input: ProcessingInput) -> Self {
        Self {
            input,
            leaving: LeavingReview::default(),
            notice_showing: false,
            last_esc: LastCancelKey::default(),
        }
    }

    /// Say what becomes of the capture when it is stopped now, which names the key.
    pub(crate) fn leaving(mut self, leaving: LeavingReview) -> Self {
        self.leaving = leaving;
        self
    }

    /// What is being processed.
    pub(crate) fn input(&self) -> ProcessingInput {
        self.input
    }

    /// Clear any open discard prompt before starting another processing attempt.
    pub(crate) fn clear_notice(&mut self) {
        self.notice_showing = false;
    }

    /// Apply one key event that arrived at `now`, updating the notice.
    pub(crate) fn on_key(&mut self, key: &KeyEvent, now: Instant) -> DiscardKey {
        let cancel_key = is_discard_key(key);
        let since_previous = self.last_esc.since_previous(cancel_key, now);
        let step = processing_discard_key(key, self.notice_showing, self.input, since_previous);
        match step {
            DiscardKey::Ask => self.notice_showing = true,
            DiscardKey::Keep => self.notice_showing = false,
            DiscardKey::Discard | DiscardKey::Ignore | DiscardKey::Other => {}
        }
        step
    }

    /// Check for a termination signal and read the queued key events (only on a terminal), as
    /// [`poll_cancel_key`] does for flows without the notice.
    pub(crate) fn poll(&mut self, ui: UiContext) -> ProcessingPoll {
        if termination_requested() {
            return ProcessingPoll::Cancel;
        }
        if !ui.is_tty {
            return ProcessingPoll::Continue;
        }
        let showing_before = self.notice_showing;
        while let Ok(true) = tty::poll_event(Duration::ZERO) {
            let Ok(Event::Key(key)) = tty::read_event() else {
                continue;
            };
            if !matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat) {
                continue;
            }
            if self.on_key(&key, Instant::now()) == DiscardKey::Discard {
                return ProcessingPoll::Cancel;
            }
        }
        if self.notice_showing == showing_before {
            ProcessingPoll::Continue
        } else {
            ProcessingPoll::NoticeChanged
        }
    }

    /// `frame` with the row below it that says how to stop, or asks whether to discard the
    /// recording, fitted to the terminal.
    pub(crate) fn with_keys(&self, mut frame: Vec<String>, ui: UiContext) -> Vec<String> {
        // A question is not kept, but neither is anything of it lost.
        let verb = match self.input {
            ProcessingInput::Question => "leave",
            _ => self.leaving.verb(),
        };
        frame.push(render_processing_keys(
            self.notice_showing,
            verb,
            ui.current_size().0,
            ui.color,
        ));
        frame
    }
}

// ---- Line input -------------------------------------------------------------------------------
// Poll canonical terminal input on the thread that owns the prompt. A detached reader could
// outlive a recording and consume the next confirmation instead.

pub(crate) fn poll_prompt_line() -> io::Result<bool> {
    poll_prompt_input(libc::STDIN_FILENO)
}

fn poll_prompt_input(input: libc::c_int) -> io::Result<bool> {
    let mut fd = libc::pollfd {
        fd: input,
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: fd is one initialized pollfd, writable for the entire call.
    let ready = unsafe { libc::poll(&mut fd, 1, 50) };
    if ready < 0 {
        let err = io::Error::last_os_error();
        if err.kind() != io::ErrorKind::Interrupted {
            return Err(err);
        }
    }
    // A closed terminal ends the command as a SIGHUP would ([`crate::shutdown::termination_requested`]),
    // so the caller keeps its capture instead of reading end-of-file as "no". The end of piped
    // input still wakes us so read_line can report EOF.
    if ready > 0 && crate::tty::note_poll_result(fd.revents) {
        return Ok(false);
    }
    Ok(ready > 0)
}

/// EOF and termination both decline a prompt, even when Enter arrived with the signal.
/// Reads directly from `STDIN_FILENO` on Unix without userspace lookahead so consecutive
/// prompts never strand bytes in `io::stdin()`'s buffer and partial lines without `\n` never
/// block signal handling.
/// A line longer than [`PROMPT_LINE_LIMIT`] bytes keeps its start; the rest is read and dropped,
/// so piped input without line breaks cannot grow memory without bound.
pub(crate) fn read_prompt_line() -> io::Result<String> {
    read_prompt_line_from(libc::STDIN_FILENO)
}

/// The most of one answer [`read_prompt_line`] keeps, in bytes: far more than any prompt needs.
const PROMPT_LINE_LIMIT: usize = 4096;

fn read_prompt_line_from(input: libc::c_int) -> io::Result<String> {
    let mut bytes = Vec::new();
    while !termination_requested() {
        if !poll_prompt_input(input)? {
            continue;
        }
        let mut byte = [0u8; 1];
        // SAFETY: reading one byte into an initialized stack buffer from an open descriptor.
        let n = unsafe { libc::read(input, byte.as_mut_ptr().cast(), 1) };
        if n < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
        if n == 0 {
            break;
        }
        if byte[0] == b'\n' {
            bytes.push(byte[0]);
            break;
        }
        if bytes.len() < PROMPT_LINE_LIMIT {
            bytes.push(byte[0]);
        }
    }
    if termination_requested() {
        return Ok(String::new());
    }
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write as _;
    use std::os::fd::AsRawFd;

    #[test]
    fn a_prompt_line_keeps_a_bounded_start_and_consumes_the_rest() {
        let (reader, mut writer) = io::pipe().unwrap();
        let long = "y".repeat(PROMPT_LINE_LIMIT * 3);
        writer
            .write_all(format!("{long}\nnext\n").as_bytes())
            .unwrap();
        let first = read_prompt_line_from(reader.as_raw_fd()).unwrap();
        assert_eq!(
            first.len(),
            PROMPT_LINE_LIMIT + 1,
            "the start and the line break"
        );
        assert!(first.ends_with("y\n"));
        assert_eq!(read_prompt_line_from(reader.as_raw_fd()).unwrap(), "next\n");
        drop(writer);
    }
}
