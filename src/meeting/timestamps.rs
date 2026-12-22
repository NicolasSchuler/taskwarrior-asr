//! Recording times in a meeting's decisions. The model may start a decision with the time it was
//! made (`[12:30] ...`); the time is kept only where the transcript or a bookmark shows it, so a
//! decision never points at a moment the transcript does not mark.

use crate::llm::{MeetingAnalysis, MeetingBookmark};

/// How far, in seconds, a cited time may be from a time the transcript or a bookmark shows; both
/// are written in whole seconds.
const SLACK_SECS: f64 = 1.0;

/// The recording times a transcript and its bookmarks show: each `[12:30]`, both ends of each
/// `[02:00 – 04:00]` (a recording's transcript marks each chunk so), and each bookmark. A time
/// between two of them is not shown, so a decision cannot claim more precision than the
/// transcript has.
#[derive(Debug, Default)]
pub(super) struct KnownTimes {
    points: Vec<f64>,
}

impl KnownTimes {
    pub(super) fn of(transcript: &str, bookmarks: &[MeetingBookmark]) -> Self {
        let mut points: Vec<f64> = bookmarks.iter().map(|b| b.offset_secs).collect();
        let mut rest = transcript;
        while let Some(open) = rest.find('[') {
            rest = &rest[open + 1..];
            let Some(close) = rest.find(']') else { break };
            if let Some((start, end)) = parse_bracket(&rest[..close]) {
                points.push(start);
                points.push(end);
            }
            rest = &rest[close + 1..];
        }
        Self { points }
    }

    fn contains(&self, secs: f64) -> bool {
        self.points.iter().any(|p| (p - secs).abs() <= SLACK_SECS)
    }
}

/// Take a leading time off each decision of `analysis` and record it in `decision_times` where
/// `known` has it. A time `known` lacks is dropped with its prefix; without any time the list
/// stays empty.
pub(super) fn attach_decision_times(analysis: &mut MeetingAnalysis, known: &KnownTimes) {
    let mut times = Vec::with_capacity(analysis.key_decisions.len());
    for decision in &mut analysis.key_decisions {
        let (time, text) = split_leading_time(decision);
        if text.is_empty() {
            // Nothing but a time: keep it as the text.
            times.push(None);
            continue;
        }
        let time = time
            .filter(|secs| known.contains(*secs))
            .map(|secs| secs.round() as u32);
        *decision = text.to_string();
        times.push(time);
    }
    analysis.decision_times = if times.iter().any(Option::is_some) {
        times
    } else {
        Vec::new()
    };
}

/// A leading `[12:30]`, `` `[1:02:03]` `` or `[02:00 – 04:00]` (its start) and the text after it.
fn split_leading_time(text: &str) -> (Option<f64>, &str) {
    let trimmed = text.trim_start();
    let (ticked, inner) = match trimmed.strip_prefix('`') {
        Some(rest) => (true, rest),
        None => (false, trimmed),
    };
    let Some(inner) = inner.strip_prefix('[') else {
        return (None, text);
    };
    let Some(close) = inner.find(']') else {
        return (None, text);
    };
    let Some((start, _)) = parse_bracket(&inner[..close]) else {
        return (None, text);
    };
    let mut after = &inner[close + 1..];
    if ticked {
        after = after.strip_prefix('`').unwrap_or(after);
    }
    let after = after.trim_start_matches([' ', ':', '-', '–', '—']);
    (Some(start), after)
}

/// `12:30`, `1:02:03` or a range of two such times separated by a dash.
fn parse_bracket(inner: &str) -> Option<(f64, f64)> {
    let inner = inner.trim();
    if let Some(time) = parse_time(inner) {
        return Some((time, time));
    }
    let (start, end) = inner.split_once(['–', '—', '-'])?;
    let (start, end) = (parse_time(start.trim())?, parse_time(end.trim())?);
    (start <= end).then_some((start, end))
}

/// `mm:ss` or `h:mm:ss` in seconds; minutes and seconds below 60 except a leading minute count.
fn parse_time(text: &str) -> Option<f64> {
    let parts: Vec<&str> = text.split(':').collect();
    if !(2..=3).contains(&parts.len())
        || parts
            .iter()
            .any(|p| p.is_empty() || p.len() > 3 || !p.bytes().all(|b| b.is_ascii_digit()))
    {
        return None;
    }
    let numbers: Vec<u64> = parts
        .iter()
        .map(|p| p.parse().ok())
        .collect::<Option<_>>()?;
    let (h, m, s) = match numbers[..] {
        [m, s] => (0, m, s),
        [h, m, s] if m < 60 => (h, m, s),
        _ => return None,
    };
    (s < 60).then(|| (h * 3600 + m * 60 + s) as f64)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn analysis(decisions: &[&str]) -> MeetingAnalysis {
        MeetingAnalysis {
            key_decisions: decisions.iter().map(ToString::to_string).collect(),
            ..MeetingAnalysis::default()
        }
    }

    #[test]
    fn a_time_stays_only_where_the_transcript_or_a_bookmark_shows_it() {
        let transcript = "[00:00 – 02:00] We start.\n\n[02:00 – 04:00] Ship on Friday.";
        let bookmarks = [MeetingBookmark {
            offset_secs: 301.4,
            note: None,
        }];
        let known = KnownTimes::of(transcript, &bookmarks);
        let mut a = analysis(&[
            "[02:00] Ship on Friday",
            "`[02:00]`: Ticked, with a colon",
            "[03:10] Between two marks",
            "[05:01] At the bookmark",
            "[09:00] Not in the recording",
            "[1:00:00 – 1:01:00] Not either",
            "No time given",
            "[later] Not a time",
        ]);
        attach_decision_times(&mut a, &known);
        assert_eq!(
            a.key_decisions,
            [
                "Ship on Friday",
                "Ticked, with a colon",
                "Between two marks",
                "At the bookmark",
                "Not in the recording",
                "Not either",
                "No time given",
                "[later] Not a time",
            ]
        );
        assert_eq!(
            a.decision_times,
            [
                Some(120),
                Some(120),
                None,
                Some(301),
                None,
                None,
                None,
                None
            ]
        );
    }

    #[test]
    fn without_times_in_the_transcript_no_decision_gets_one() {
        let known = KnownTimes::of("We agreed to ship on Friday at 12:30.", &[]);
        let mut a = analysis(&["[12:30] Ship on Friday", "Hire a tester"]);
        attach_decision_times(&mut a, &known);
        assert_eq!(a.key_decisions, ["Ship on Friday", "Hire a tester"]);
        assert!(a.decision_times.is_empty());
    }

    #[test]
    fn times_written_in_the_transcript_count() {
        let known = KnownTimes::of("[1:02:03] Ana: ship it\n[01:02:30] Ben: agreed", &[]);
        let mut a = analysis(&["[1:02:03] Ship it", "[1:02:31] Agreed", "[1:03:00] Later"]);
        attach_decision_times(&mut a, &known);
        assert_eq!(a.decision_times, [Some(3723), Some(3751), None]);
        // A prefix with nothing after it stays the text, without a time.
        let mut a = analysis(&["[1:02:03]"]);
        attach_decision_times(&mut a, &known);
        assert_eq!(a.key_decisions, ["[1:02:03]"]);
        assert!(a.decision_times.is_empty());
    }

    #[test]
    fn only_well_formed_times_parse() {
        for (text, secs) in [
            ("00:00", Some(0.0)),
            ("12:30", Some(750.0)),
            ("125:00", Some(7500.0)),
            ("1:02:03", Some(3723.0)),
            ("1:60:00", None),
            ("12:60", None),
            ("12", None),
            ("a:30", None),
            ("1:2:3:4", None),
            (":30", None),
        ] {
            assert_eq!(parse_time(text), secs, "{text}");
        }
    }
}
