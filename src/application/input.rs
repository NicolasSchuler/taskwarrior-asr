//! Keyboard events, cancellation and repeated-key handling for interactive workflows.

use crate::termination_requested;
use crate::ui::views::render_processing_discard_notice;
use crate::ui::{UiContext, tty};
use crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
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
                (KeyCode::Esc, _) | (KeyCode::Char('c'), KeyModifiers::CONTROL)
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

/// Recordings longer than this ask for a second Esc / q before they are discarded; shorter ones,
/// most likely started by accident, are discarded at once.
pub(super) const RECORDING_DISCARD_CONFIRM_AFTER: Duration = Duration::from_secs(5);

/// Two cancel-key presses count as separate presses only when more than this apart.
///
/// Without the keyboard protocol's event types (which taskvoice does not request), terminals
/// deliver a held key's auto-repeats as ordinary presses, so "pressed twice" and "held down" look
/// the same except for timing. A held key repeats first after the keyboard's initial repeat
/// delay and then every few tens of milliseconds. Initial repeat delays are typically well under
/// a second, so one second stays above them, while a deliberate second press after reading the
/// notice still comes naturally. A keyboard set to an initial delay longer than this could still
/// confirm by holding.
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

/// Whether `key` is Esc or q (the keys that ask before discarding), other than its release.
pub(crate) fn is_discard_key(key: &KeyEvent) -> bool {
    key.kind != KeyEventKind::Release && matches!(key.code, KeyCode::Esc | KeyCode::Char('q'))
}

/// Whether a cancel-key press `since_previous` the last cancel-key event is a separate press
/// rather than the auto-repeat of a held key (see [`super::input::HELD_KEY_GAP`]).
pub(crate) fn is_separate_press(since_previous: Option<Duration>) -> bool {
    since_previous.is_none_or(|gap| gap > HELD_KEY_GAP)
}

/// What a key means for discarding a recording or a capture in Review.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DiscardKey {
    /// Discard now.
    Discard,
    /// Show the "press again to discard" notice, or keep it showing.
    AskAgain,
    /// The notice was showing and this key dismissed it; the key does nothing else.
    Dismiss,
    /// Nothing to do with discarding: the view handles the key as usual.
    Other,
}

/// Decide what `key` does about discarding; `since_previous_cancel_key` is the time since the
/// previous Esc / q event ([`LastCancelKey`]).
///
/// - Ctrl-C discards at once.
/// - Esc and q discard at once when `confirm` is false. Otherwise the first press shows the
///   notice, and a press while it shows discards only when it is a separate press, more than
///   [`super::input::HELD_KEY_GAP`] after the previous Esc / q event. A press inside that gap is taken for the
///   same key held down and keeps the notice showing. Holding Esc or q therefore never confirms
///   as long as the keyboard's initial repeat delay is below [`super::input::HELD_KEY_GAP`]. Auto-repeats
///   reported as such (`KeyEventKind::Repeat`) neither show nor confirm the notice.
/// - Any other key dismisses a showing notice.
pub(crate) fn discard_key(
    key: &KeyEvent,
    notice_showing: bool,
    confirm: bool,
    since_previous_cancel_key: Option<Duration>,
) -> DiscardKey {
    if key.kind == KeyEventKind::Release {
        return DiscardKey::Other;
    }
    if key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL) {
        return DiscardKey::Discard;
    }
    if is_discard_key(key) {
        return match key.kind {
            KeyEventKind::Press if !confirm => DiscardKey::Discard,
            KeyEventKind::Press
                if notice_showing && is_separate_press(since_previous_cancel_key) =>
            {
                DiscardKey::Discard
            }
            KeyEventKind::Press => DiscardKey::AskAgain,
            _ => DiscardKey::Other,
        };
    }
    if notice_showing {
        DiscardKey::Dismiss
    } else {
        DiscardKey::Other
    }
}

/// [`discard_key`] for the recording view: only a recording longer than
/// [`RECORDING_DISCARD_CONFIRM_AFTER`] asks first, and Enter still sends the recording while the
/// notice shows (as in meeting recording).
pub(crate) fn recording_discard_key(
    key: &KeyEvent,
    notice_showing: bool,
    recorded: Duration,
    since_previous_cancel_key: Option<Duration>,
) -> DiscardKey {
    match discard_key(
        key,
        notice_showing,
        recorded > RECORDING_DISCARD_CONFIRM_AFTER,
        since_previous_cancel_key,
    ) {
        DiscardKey::Dismiss if key.code == KeyCode::Enter => DiscardKey::Other,
        step => step,
    }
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
    /// Whether cancelling asks for a second, separate Esc first: only for a microphone recording
    /// longer than [`RECORDING_DISCARD_CONFIRM_AFTER`], as during the recording itself.
    fn asks_before_discard(self) -> bool {
        matches!(self, Self::Microphone(recorded) if recorded > RECORDING_DISCARD_CONFIRM_AFTER)
    }
}

/// [`discard_key`] while a capture is transcribed or structured. The cancel keys are Esc and
/// Ctrl-C; q is an ordinary key here and only dismisses a showing notice. Ctrl-C discards at once.
/// Esc discards at once unless `input` [asks first](ProcessingInput::asks_before_discard), in
/// which case it follows the recording rule: the first press shows the notice and a second,
/// separate press (more than [`super::input::HELD_KEY_GAP`] after the previous Esc) discards.
/// `since_previous_esc` is the time since the previous Esc event ([`LastCancelKey`]).
pub(crate) fn processing_discard_key(
    key: &KeyEvent,
    notice_showing: bool,
    input: ProcessingInput,
    since_previous_esc: Option<Duration>,
) -> DiscardKey {
    if key.code == KeyCode::Char('q') {
        return if notice_showing && key.kind != KeyEventKind::Release {
            DiscardKey::Dismiss
        } else {
            DiscardKey::Other
        };
    }
    let confirm = input.asks_before_discard();
    // Without the notice, an Esc reported as an auto-repeat cancels like a press.
    if !confirm && key.code == KeyCode::Esc && key.kind == KeyEventKind::Repeat {
        return DiscardKey::Discard;
    }
    discard_key(key, notice_showing, confirm, since_previous_esc)
}

/// The cancel keys while a capture is transcribed or structured (see
/// [`processing_discard_key`]): whether the "press Esc again" notice shows and when the last Esc
/// arrived. One value spans transcription and structuring, so a notice shown during one stage
/// can be confirmed or dismissed in the next.
#[derive(Debug)]
pub(crate) struct ProcessingCancel {
    input: ProcessingInput,
    pub(super) notice_showing: bool,
    last_esc: LastCancelKey,
}

/// What [`ProcessingCancel::poll`] found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ProcessingPoll {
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
            notice_showing: false,
            last_esc: LastCancelKey::default(),
        }
    }

    /// Apply one key event that arrived at `now`, updating the notice.
    pub(super) fn on_key(&mut self, key: &KeyEvent, now: Instant) -> DiscardKey {
        let is_esc = key.code == KeyCode::Esc && key.kind != KeyEventKind::Release;
        let since_previous = self.last_esc.since_previous(is_esc, now);
        let step = processing_discard_key(key, self.notice_showing, self.input, since_previous);
        match step {
            DiscardKey::AskAgain => self.notice_showing = true,
            DiscardKey::Dismiss => self.notice_showing = false,
            DiscardKey::Discard | DiscardKey::Other => {}
        }
        step
    }

    /// Check for a termination signal and read the queued key events (only on a terminal), as
    /// [`poll_cancel_key`] does for flows without the notice.
    pub(super) fn poll(&mut self, ui: UiContext) -> ProcessingPoll {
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

    /// `frame` with the discard notice below it while the notice shows, fitted to the terminal.
    pub(super) fn with_notice(&self, mut frame: Vec<String>, ui: UiContext) -> Vec<String> {
        if self.notice_showing {
            frame.push(render_processing_discard_notice(
                ui.current_size().0,
                ui.color,
            ));
        }
        frame
    }
}
