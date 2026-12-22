//! Exact, case-insensitive text search shared by `findings`, `done` and the MCP tools, so the
//! command line and coding agents find the same things.
//!
//! A query is split on whitespace into terms; text in double quotes is one phrase. Every term
//! must be found. Nothing is dropped: short words (`LR`), symbols (`C++`), values (`lr=1e-2`)
//! and flags (`--flag`) are searched exactly as typed, ignoring letter case. A term of one or
//! two characters must stand alone, so `LR` finds "LR 0.1" and "(LR)" but not "LRU"; longer
//! terms are found anywhere, so `token` finds "tokenizer".

use std::borrow::Cow;
use std::collections::HashSet;
use std::fmt;
use std::ops::Range;

use chrono::{Days, NaiveDate};

use crate::domain::{TwTask, clean_task_text};

/// Terms with fewer characters than this must not touch a letter or digit on either side.
const SHORT_TERM_CHARS: usize = 3;

/// A query with no search terms (empty, blank or only empty quotes). Searching for it would
/// match everything, so callers report it instead.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EmptyQuery;

impl fmt::Display for EmptyQuery {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("the search query has no words to look for; leave it out to list everything")
    }
}

impl std::error::Error for EmptyQuery {}

/// One search term: a word or a quoted phrase, as typed.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Term {
    text: String,
    folded: Vec<char>,
}

impl Term {
    /// `text` cleaned like the task text it is compared with ([`searchable_fields`]).
    fn new(text: &str) -> Option<Self> {
        let text = clean_task_text(text)
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        if text.is_empty() {
            return None;
        }
        let folded = text.chars().map(fold).collect();
        Some(Self { text, folded })
    }

    fn is_short(&self) -> bool {
        self.folded.len() < SHORT_TERM_CHARS
    }

    /// Byte ranges of every non-overlapping occurrence of the term in `haystack`.
    fn find_all(&self, haystack: &str) -> Vec<Range<usize>> {
        let chars: Vec<(usize, char)> = haystack.char_indices().collect();
        let mut out = Vec::new();
        let (Some(first), Some(last)) = (self.folded.first(), self.folded.last()) else {
            return out;
        };
        let check_start = self.is_short() && first.is_alphanumeric();
        let check_end = self.is_short() && last.is_alphanumeric();
        let mut i = 0;
        while i < chars.len() {
            let found = self.match_at(&chars, i).filter(|&end| {
                (!check_start || i == 0 || !chars[i - 1].1.is_alphanumeric())
                    && (!check_end || end == chars.len() || !chars[end].1.is_alphanumeric())
            });
            match found {
                Some(end) => {
                    let byte_end = chars.get(end).map_or(haystack.len(), |(b, _)| *b);
                    out.push(chars[i].0..byte_end);
                    i = end;
                }
                None => i += 1,
            }
        }
        out
    }

    /// The char index just past a match starting at `start`. A space in a phrase matches any
    /// run of whitespace.
    fn match_at(&self, chars: &[(usize, char)], start: usize) -> Option<usize> {
        let mut j = start;
        for &want in &self.folded {
            let &(_, have) = chars.get(j)?;
            if want == ' ' {
                if !have.is_whitespace() {
                    return None;
                }
                while chars.get(j).is_some_and(|(_, c)| c.is_whitespace()) {
                    j += 1;
                }
            } else if want == fold(have) {
                j += 1;
            } else {
                return None;
            }
        }
        Some(j)
    }

    fn is_in(&self, haystack: &str) -> bool {
        !self.find_all(haystack).is_empty()
    }
}

fn fold(c: char) -> char {
    c.to_lowercase().next().unwrap_or(c)
}

/// A parsed search query. Build it with [`SearchQuery::parse`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchQuery {
    terms: Vec<Term>,
    /// All terms joined by single spaces, so [`rank_task_matches`] can prefer an exact phrase.
    whole: Option<Term>,
}

impl SearchQuery {
    /// Split `input` into terms on whitespace, keeping text in double quotes together as one
    /// phrase (an unclosed quote runs to the end). Repeated terms count once.
    pub fn parse(input: &str) -> Result<Self, EmptyQuery> {
        let mut raw = Vec::new();
        let mut current = String::new();
        let mut quoted = false;
        for c in input.chars() {
            if c == '"' {
                raw.push(std::mem::take(&mut current));
                quoted = !quoted;
            } else if c.is_whitespace() && !quoted {
                raw.push(std::mem::take(&mut current));
            } else {
                current.push(c);
            }
        }
        raw.push(current);

        let mut seen = HashSet::new();
        let terms: Vec<Term> = raw
            .iter()
            .filter_map(|text| Term::new(text))
            .filter(|term| seen.insert(term.folded.clone()))
            .collect();
        if terms.is_empty() {
            return Err(EmptyQuery);
        }
        let whole = if terms.len() > 1 {
            let joined: Vec<&str> = terms.iter().map(|t| t.text.as_str()).collect();
            Term::new(&joined.join(" "))
        } else {
            None
        };
        Ok(Self { terms, whole })
    }

    /// The terms as typed (phrases without their quotes).
    #[cfg(test)]
    pub(crate) fn terms(&self) -> impl Iterator<Item = &str> {
        self.terms.iter().map(|t| t.text.as_str())
    }

    /// Whether every term is found in `text`.
    #[cfg(test)]
    pub(crate) fn matches_text(&self, text: &str) -> bool {
        self.terms.iter().all(|term| term.is_in(text))
    }

    /// Whether every term is found in at least one of `fields`. A term must lie within one
    /// field; fields are never joined, so a phrase cannot span two of them.
    pub fn matches_fields(&self, fields: &[&str]) -> bool {
        self.terms
            .iter()
            .all(|term| fields.iter().any(|field| term.is_in(field)))
    }

    /// Whether every term is found in the task's description, project, one of its tags or one
    /// of its annotations.
    pub fn matches_task(&self, task: &TwTask) -> bool {
        let fields: Vec<Cow<'_, str>> = searchable_fields(task).collect();
        let fields: Vec<&str> = fields.iter().map(AsRef::as_ref).collect();
        self.matches_fields(&fields)
    }

    /// Byte ranges of `text` to highlight: every occurrence of every term, sorted and merged.
    /// Compute them on the text exactly as it is displayed (after sanitizing).
    pub fn highlight_ranges(&self, text: &str) -> Vec<Range<usize>> {
        let mut ranges: Vec<Range<usize>> = self
            .terms
            .iter()
            .flat_map(|term| term.find_all(text))
            .collect();
        ranges.sort_by_key(|r| (r.start, r.end));
        let mut merged: Vec<Range<usize>> = Vec::with_capacity(ranges.len());
        for range in ranges {
            match merged.last_mut() {
                Some(last) if range.start <= last.end => last.end = last.end.max(range.end),
                _ => merged.push(range),
            }
        }
        merged
    }
}

/// The text fields of a task, cleaned like new task text, so that a task stored before control
/// characters were cleaned on the way in matches the same way (borrowed when already clean).
fn searchable_fields(task: &TwTask) -> impl Iterator<Item = Cow<'_, str>> {
    std::iter::once(task.description.as_str())
        .chain(task.project.as_deref())
        .chain(task.tags.iter().map(String::as_str))
        .chain(task.annotations.iter().map(|a| a.description.as_str()))
        .map(clean_task_text)
}

/// Filters for findings besides the text query. An empty filter matches everything.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FindingFilter {
    /// Every one of these tags must be on the finding (letter case ignored).
    pub tags: Vec<String>,
    /// Logged on or after this local date.
    pub since: Option<NaiveDate>,
    /// Logged on or before this local date.
    pub until: Option<NaiveDate>,
    /// Logged on this Git branch, read from the `git: <branch>@<sha>` annotation.
    pub branch: Option<String>,
}

impl FindingFilter {
    pub fn matches(&self, task: &TwTask) -> bool {
        let tags_ok = self
            .tags
            .iter()
            .all(|want| task.tags.iter().any(|t| t.eq_ignore_ascii_case(want)));
        let date = logged_date(task);
        let since_ok = self.since.is_none_or(|s| date.is_some_and(|d| d >= s));
        let until_ok = self.until.is_none_or(|u| date.is_some_and(|d| d <= u));
        let branch_ok = self
            .branch
            .as_deref()
            .is_none_or(|b| finding_branches(task).any(|have| have == b));
        tags_ok && since_ok && until_ok && branch_ok
    }
}

/// The local date a finding was logged: its completion, or its entry when it has none.
fn logged_date(task: &TwTask) -> Option<NaiveDate> {
    let iso = task.end_iso().or_else(|| task.entry_iso())?;
    NaiveDate::parse_from_str(iso.get(..10)?, "%Y-%m-%d").ok()
}

/// Branch names from `git: <branch>@<sha>` (or `git: <branch>`) annotations.
fn finding_branches(task: &TwTask) -> impl Iterator<Item = &str> {
    task.annotations
        .iter()
        .filter_map(|a| branch_of_git_ref(a.description.strip_prefix("git: ")?))
}

/// The branch part of a `branch@short-sha` reference (or the whole reference when it has no
/// `@`), as written into finding annotations.
pub fn branch_of_git_ref(reference: &str) -> Option<&str> {
    let reference = reference.trim();
    let branch = reference.rsplit_once('@').map_or(reference, |(b, _)| b);
    (!branch.is_empty()).then_some(branch)
}

/// The accepted forms of a date bound, for `findings --since` / `--until` and the MCP
/// `since` / `until` arguments.
pub const DATE_BOUND_FORMS: &str =
    "`YYYY-MM-DD`, `today`, `yesterday`, or a number of days back (`7` or `7d`)";

/// Read a past date bound relative to `today`: `YYYY-MM-DD`, `today`, `yesterday`, or `N` /
/// `Nd` for N days before today.
pub fn parse_date_bound(raw: &str, today: NaiveDate) -> Result<NaiveDate, String> {
    let trimmed = raw.trim();
    let lower = trimmed.to_ascii_lowercase();
    let digits = lower.strip_suffix('d').unwrap_or(&lower);
    let days_back = match lower.as_str() {
        "today" => Some(0),
        "yesterday" => Some(1),
        _ if !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) => {
            Some(digits.parse::<u64>().map_err(|_| too_far_back(trimmed))?)
        }
        _ => None,
    };
    match days_back {
        Some(days) => today
            .checked_sub_days(Days::new(days))
            .ok_or_else(|| too_far_back(trimmed)),
        None => NaiveDate::parse_from_str(trimmed, "%Y-%m-%d")
            .map_err(|_| format!("invalid date `{trimmed}`: expected {DATE_BOUND_FORMS}")),
    }
}

fn too_far_back(raw: &str) -> String {
    format!("invalid date `{raw}`: too far back")
}

/// How well a task matches a `done` query.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum MatchStrength {
    /// Some distinctive words were not found: ask before acting.
    Weak,
    /// The exact phrase, or every distinctive word, was found.
    Strong,
}

/// One candidate task for a `done` query, with the words that were and were not found.
#[derive(Debug, Clone)]
pub struct TaskMatch<'a> {
    pub task: &'a TwTask,
    pub strength: MatchStrength,
    /// Distinctive terms found in the description or tags.
    pub matched: Vec<String>,
    /// Distinctive terms not found.
    pub missing: Vec<String>,
    /// The whole query appears as a phrase in the description.
    pub exact_phrase: bool,
    score: f64,
}

/// English words too common to tell tasks apart (German, French and Spanish ones are in
/// `super::is_function_word`). They neither select nor reject a task, unless the query has
/// nothing else.
const COMMON_WORDS: &[&str] = &[
    "a", "an", "and", "at", "for", "from", "in", "into", "is", "it", "my", "of", "on", "or", "our",
    "the", "this", "that", "to", "with",
];

/// Open tasks matching a `done` query, best first. A task is a candidate when at least one
/// distinctive term is found in its description or tags. Strong matches come first, then exact
/// phrases, then words that occur in few tasks (so a shared word like "send" counts less than
/// "invoice"), then urgency.
pub fn rank_task_matches<'a>(tasks: &'a [TwTask], query: &SearchQuery) -> Vec<TaskMatch<'a>> {
    let mut distinctive: Vec<&Term> = query
        .terms
        .iter()
        .filter(|t| {
            let folded = t.text.to_lowercase();
            !COMMON_WORDS.contains(&folded.as_str()) && !super::is_function_word(&folded)
        })
        .collect();
    if distinctive.is_empty() {
        distinctive = query.terms.iter().collect();
    }
    // Descriptions and tags as `searchable_fields` cleans them.
    let texts: Vec<(Cow<'_, str>, Vec<Cow<'_, str>>)> = tasks
        .iter()
        .map(|task| {
            let tags = task.tags.iter().map(|tag| clean_task_text(tag)).collect();
            (clean_task_text(&task.description), tags)
        })
        .collect();
    let found = |term: &Term, (description, tags): &(Cow<'_, str>, Vec<Cow<'_, str>>)| {
        term.is_in(description) || tags.iter().any(|tag| term.is_in(tag))
    };
    let total = tasks.len() as f64;
    let weights: Vec<f64> = distinctive
        .iter()
        .map(|term| {
            let in_tasks = texts.iter().filter(|text| found(term, text)).count() as f64;
            ((total + 1.0) / (in_tasks + 1.0)).ln() + 1.0
        })
        .collect();

    let mut out: Vec<TaskMatch<'a>> = tasks
        .iter()
        .zip(&texts)
        .filter_map(|(task, text)| {
            let mut matched = Vec::new();
            let mut missing = Vec::new();
            let mut score = 0.0;
            for (term, weight) in distinctive.iter().zip(&weights) {
                if found(term, text) {
                    matched.push(term.text.clone());
                    score += weight;
                } else {
                    missing.push(term.text.clone());
                }
            }
            if matched.is_empty() {
                return None;
            }
            let exact_phrase = query
                .whole
                .as_ref()
                .is_some_and(|whole| whole.is_in(&text.0));
            let strength = if exact_phrase || missing.is_empty() {
                MatchStrength::Strong
            } else {
                MatchStrength::Weak
            };
            Some(TaskMatch {
                task,
                strength,
                matched,
                missing,
                exact_phrase,
                score,
            })
        })
        .collect();

    out.sort_by(|a, b| {
        b.strength
            .cmp(&a.strength)
            .then_with(|| b.exact_phrase.cmp(&a.exact_phrase))
            .then_with(|| b.score.total_cmp(&a.score))
            .then_with(|| {
                b.task
                    .urgency
                    .unwrap_or(0.0)
                    .total_cmp(&a.task.urgency.unwrap_or(0.0))
            })
            .then_with(|| a.task.id.cmp(&b.task.id))
    });
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::TwAnnotation;

    fn task(id: u64, description: &str) -> TwTask {
        serde_json::from_value(serde_json::json!({
            "id": id,
            "uuid": format!("00000000-0000-4000-8000-{id:012}"),
            "description": description,
            "status": "pending",
        }))
        .unwrap()
    }

    fn q(text: &str) -> SearchQuery {
        SearchQuery::parse(text).unwrap()
    }

    #[test]
    fn old_tasks_with_control_characters_match_like_cleaned_ones() {
        // Written before control characters were cleaned on the way in: a colour sequence, a
        // line break and a bell, which a new task would store as "Send invoice to Ada".
        let old = task(1, "Send\u{1b}[1m invoice\n\tto Ada\u{7}");
        assert!(q("\"send invoice to ada\"").matches_task(&old));
        assert!(q("ada invoice").matches_task(&old));
        // Escape-sequence letters are not text: `1m` is not a word of this task.
        assert!(!q("1m").matches_task(&old));
        let tasks = [old];
        let ranked = rank_task_matches(&tasks, &q("send invoice"));
        assert_eq!(ranked[0].strength, MatchStrength::Strong);
        assert!(ranked[0].exact_phrase);
    }

    fn day(s: &str) -> NaiveDate {
        NaiveDate::parse_from_str(s, "%Y-%m-%d").unwrap()
    }

    #[test]
    fn short_and_technical_terms_match_exactly_and_ignore_case() {
        let cases = [
            ("LR", "LR 0.1 diverges", true),
            ("lr", "Tried (LR) warmup", true),
            ("LR", "LRU cache thrashes", false),
            ("LR", "callr wrapper", false),
            ("C++", "Port the kernel to C++ 20", true),
            ("c++", "Port the kernel to C 20", false),
            ("lr=1e-2", "AdamW lr=1e-2 diverged", true),
            ("lr=1e-2", "AdamW lr=1e-3 diverged", false),
            ("--flag", "run with --flag set", true),
            ("--flag", "run with -flag set", false),
            ("token", "Tokenizer drops emoji", true),
            ("über", "ÜBER-test", true),
            ("\"send invoice\"", "Send  invoice to ACME", true),
            ("\"send invoice\"", "Send the invoice", false),
        ];
        for (query, text, expected) in cases {
            assert_eq!(
                q(query).matches_text(text),
                expected,
                "{query:?} in {text:?}"
            );
        }
    }

    #[test]
    fn every_term_is_needed_and_empty_queries_are_refused() {
        assert!(q("tokenizer paper").matches_text("paper: tokenizer drops emoji"));
        assert!(!q("tokenizer paper").matches_text("tokenizer drops emoji"));
        for empty in ["", "   ", "\"\"", "\" \""] {
            assert_eq!(SearchQuery::parse(empty), Err(EmptyQuery), "{empty:?}");
        }
        assert_eq!(q("the the THE").terms().collect::<Vec<_>>(), ["the"]);
        assert_eq!(
            q("a \"b c\" d\"e f").terms().collect::<Vec<_>>(),
            ["a", "b c", "d", "e f"]
        );
    }

    #[test]
    fn tasks_match_on_any_field_but_terms_never_span_fields() {
        let mut finding = task(1, "Warmup diverged");
        finding.project = Some("paper.ablation".into());
        finding.tags = vec!["finding".into(), "lora".into()];
        finding.annotations = vec![TwAnnotation {
            entry: None,
            description: "git: main@abc1234".into(),
        }];
        assert!(q("warmup lora").matches_task(&finding));
        assert!(q("ablation").matches_task(&finding));
        assert!(q("abc1234").matches_task(&finding));
        assert!(!q("\"diverged paper\"").matches_task(&finding));
        assert!(!q("\"finding lora\"").matches_task(&finding));
    }

    #[test]
    fn highlight_ranges_cover_every_match_once() {
        let text = "LR and lr=1e-2: LR";
        let ranges = q("lr LR lr=1e-2").highlight_ranges(text);
        let parts: Vec<&str> = ranges.iter().map(|r| &text[r.clone()]).collect();
        assert_eq!(parts, ["LR", "lr=1e-2", "LR"]);
        let multibyte = "Ünïcode ÜBER über";
        let ranges = q("über").highlight_ranges(multibyte);
        let parts: Vec<&str> = ranges.iter().map(|r| &multibyte[r.clone()]).collect();
        assert_eq!(parts, ["ÜBER", "über"]);
    }

    #[test]
    fn finding_filters_combine_tags_dates_and_branch() {
        let mut finding = task(1, "x");
        finding.tags = vec!["finding".into(), "Opt".into()];
        finding.end = Some("20261210T120000Z".into());
        finding.annotations = vec![TwAnnotation {
            entry: None,
            description: "git: feature/rope@abc1234".into(),
        }];
        let filter = |tags: &[&str], since, until, branch: Option<&str>| FindingFilter {
            tags: tags.iter().map(|t| t.to_string()).collect(),
            since,
            until,
            branch: branch.map(str::to_string),
        };
        assert!(filter(&["opt"], None, None, Some("feature/rope")).matches(&finding));
        assert!(!filter(&["opt", "lora"], None, None, None).matches(&finding));
        assert!(!filter(&[], None, None, Some("feature")).matches(&finding));
        let around = filter(&[], Some(day("2026-12-09")), Some(day("2026-12-11")), None);
        assert!(around.matches(&finding));
        assert!(!filter(&[], Some(day("2026-12-11")), None, None).matches(&finding));
        assert!(!filter(&[], None, Some(day("2026-12-09")), None).matches(&finding));
    }

    #[test]
    fn date_bounds_accept_iso_dates_and_days_back() {
        let today = day("2026-12-22");
        assert_eq!(parse_date_bound("2026-01-02", today), Ok(day("2026-01-02")));
        assert_eq!(parse_date_bound("today", today), Ok(today));
        assert_eq!(parse_date_bound("Yesterday", today), Ok(day("2026-12-21")));
        assert_eq!(parse_date_bound("7", today), Ok(day("2026-12-15")));
        assert_eq!(parse_date_bound(" 7d ", today), Ok(day("2026-12-15")));
        for bad in [
            "",
            "d",
            "-3",
            "tomorrow",
            "2026-13-01",
            "7w",
            "99999999999999999999",
        ] {
            assert!(parse_date_bound(bad, today).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn done_ranking_prefers_distinctive_words_and_flags_weak_matches() {
        let tasks = vec![
            task(1, "Send manuscript to the editor"),
            task(2, "Send slides"),
            task(3, "Benchmark RoPE kernels"),
        ];
        let weak = rank_task_matches(&tasks, &q("send invoice"));
        assert_eq!(weak.len(), 2);
        assert!(weak.iter().all(|m| m.strength == MatchStrength::Weak));
        assert_eq!(weak[0].matched, ["send"]);
        assert_eq!(weak[0].missing, ["invoice"]);

        let mut with_invoice = tasks.clone();
        with_invoice.push(task(4, "Send the invoice to ACME"));
        let ranked = rank_task_matches(&with_invoice, &q("send invoice"));
        assert_eq!(ranked[0].task.id, Some(4));
        assert_eq!(ranked[0].strength, MatchStrength::Strong);
        assert!(
            ranked[1..]
                .iter()
                .all(|m| m.strength == MatchStrength::Weak)
        );

        // Common words neither select nor reject a task.
        let ranked = rank_task_matches(&tasks, &q("the rope"));
        assert_eq!(ranked.len(), 1);
        assert_eq!(ranked[0].task.id, Some(3));
        assert_eq!(ranked[0].strength, MatchStrength::Strong);

        // So do German, French and Spanish ones: `die` is in neither task here.
        let german = vec![
            task(7, "Folien für das Treffen"),
            task(8, "Rechnung senden"),
        ];
        let ranked = rank_task_matches(&german, &q("die Rechnung"));
        assert_eq!(ranked.len(), 1);
        assert_eq!(ranked[0].task.id, Some(8));
        assert_eq!(ranked[0].strength, MatchStrength::Strong);

        // An exact phrase outranks the same words apart.
        let phrases = vec![task(5, "Slides send later"), task(6, "send slides now")];
        let ranked = rank_task_matches(&phrases, &q("send slides"));
        assert_eq!(ranked[0].task.id, Some(6));
        assert!(ranked[0].exact_phrase);
    }
}
