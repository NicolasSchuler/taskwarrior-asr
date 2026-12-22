//! Local keyword matching for queries, review hints and selecting context for a prompt.

pub mod search;
pub(crate) mod spelling;

use std::collections::HashSet;

use crate::domain::TwTask;

/// `n` with the singular or plural noun: `1 entry`, `2 entries`.
pub fn count_noun(n: usize, singular: &str, plural: &str) -> String {
    format!("{n} {}", if n == 1 { singular } else { plural })
}

/// A Unicode control that reorders the text around it when shown (the bidirectional embeddings,
/// overrides, isolates and marks, `General_Category=Cf`): text from a model or a task can use
/// them to make a list on screen read differently from what it holds.
pub(crate) fn is_bidi_control(c: char) -> bool {
    matches!(
        c,
        '\u{61c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'
    )
}

/// Characters terminals draw as nothing or that reorder their neighbours: fillers, zero-width
/// and direction controls, variation selectors other than the usual text and emoji ones, and
/// tag characters.
pub(crate) fn is_invisible(c: char) -> bool {
    matches!(
        c,
        '\u{ad}'
            | '\u{34f}'
            | '\u{61c}'
            | '\u{115f}'..='\u{1160}'
            | '\u{17b4}'..='\u{17b5}'
            | '\u{180b}'..='\u{180f}'
            | '\u{200b}'..='\u{200f}'
            | '\u{2028}'..='\u{202e}'
            | '\u{2060}'..='\u{206f}'
            | '\u{2800}'
            | '\u{3164}'
            | '\u{fe00}'..='\u{fe0d}'
            | '\u{feff}'
            | '\u{ffa0}'
            | '\u{fff0}'..='\u{fffb}'
            | '\u{1bca0}'..='\u{1bca3}'
            | '\u{1d173}'..='\u{1d17a}'
            | '\u{e0000}'..='\u{e0fff}'
    )
}

/// Rank open tasks by token overlap with `utterance`, then urgency, returning up to `limit`.
pub fn rank_relevant_tasks<'a>(
    tasks: &'a [TwTask],
    utterance: &str,
    limit: usize,
) -> Vec<&'a TwTask> {
    let query_tokens: HashSet<_> = tokenize_lower(utterance).into_iter().collect();
    let mut scored: Vec<(usize, f64, &'a TwTask)> = tasks
        .iter()
        .map(|t| {
            let task_tokens = tokenize_lower(&t.description);
            let overlap = task_tokens
                .iter()
                .filter(|token| query_tokens.contains(*token))
                .count();
            (overlap, t.urgency.unwrap_or(0.0), t)
        })
        .collect();

    scored.sort_by(|a, b| {
        b.0.cmp(&a.0)
            .then_with(|| b.1.total_cmp(&a.1))
            .then_with(|| a.2.id.cmp(&b.2.id))
    });
    scored.into_iter().take(limit).map(|(_, _, t)| t).collect()
}

/// Distinct words in first-seen order, lowercased (Unicode-aware, so `Über` and `über` are the
/// same word), with words shorter than three characters and common words skipped: the English
/// list below plus [`MULTILINGUAL_FUNCTION_WORDS`].
pub fn tokenize_lower(text: &str) -> Vec<String> {
    const STOP: &[&str] = &[
        "the", "and", "for", "with", "that", "this", "from", "have", "into", "about", "need",
        "should", "will", "been", "were", "when", "then", "also", "just", "make", "note", "todo",
    ];
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    let folded = text.to_lowercase();
    for word in folded.split(|c: char| !c.is_alphanumeric() && c != '-' && c != '_') {
        if word.chars().nth(2).is_some()
            && !STOP.contains(&word)
            && !is_function_word(word)
            && seen.insert(word)
        {
            out.push(word.to_owned());
        }
    }
    out
}

/// German, French and Spanish articles, pronouns, prepositions, conjunctions and auxiliaries,
/// lowercase. Like the English stop words they say nothing about which task is meant, so keyword
/// ranking and `done` ignore them (a query made only of such words still uses them).
const MULTILINGUAL_FUNCTION_WORDS: &[&str] = &[
    // German
    "der", "die", "das", "den", "dem", "des", "ein", "eine", "einen", "einem", "einer", "eines",
    "und", "oder", "aber", "mit", "für", "von", "auf", "aus", "bei", "nach", "noch", "nicht",
    "ist", "sind", "war", "wird", "werden", "wurde", "dass", "wie", "was", "wenn", "dann", "auch",
    "nur", "schon", "sich", "sie", "ich", "wir", "ihr", "zum", "zur", "über", "unter", "haben",
    "hat", "hatte", "kann", "muss", "soll", "sollte", "diese", "dieser", "dieses", "mehr", "im",
    "am", "zu", "um", "es", "er", "an", "in", // French
    "le", "la", "les", "un", "une", "des", "du", "au", "aux", "et", "ou", "mais", "pour", "avec",
    "dans", "sur", "par", "pas", "que", "qui", "quoi", "ce", "cette", "ces", "son", "sa", "ses",
    "nous", "vous", "ils", "elle", "elles", "est", "sont", "être", "avoir", "fait", "faire",
    "plus", "très", "aussi", "comme", "entre", "sans", "sous", "leur", "de", "en",
    // Spanish
    "el", "los", "las", "una", "unos", "unas", "del", "por", "para", "con", "sin", "qué", "como",
    "pero", "más", "este", "esta", "esto", "estos", "estas", "ese", "esa", "está", "están", "ser",
    "hay", "sobre", "cuando", "donde", "también", "muy", "todo", "todos", "hacer", "tiene", "lo",
    "se", "y", "o",
];

/// Whether `folded` (already lowercase) is one of [`MULTILINGUAL_FUNCTION_WORDS`].
pub(crate) fn is_function_word(folded: &str) -> bool {
    MULTILINGUAL_FUNCTION_WORDS.contains(&folded)
}

/// Whether [`without_terminal_controls`] removes `c`: a control character other than a line
/// break or tab (C0, DEL, C1), or one that reorders text ([`is_bidi_control`]).
pub(crate) fn is_terminal_control(c: char) -> bool {
    (c.is_control() && c != '\n' && c != '\t') || is_bidi_control(c)
}

/// `raw` for a reader that may show it on a terminal, with its lines kept: without terminal
/// escape sequences and their contents ([`strip_ansi`]) and without the characters
/// [`is_terminal_control`] names. `None` when there is nothing to remove.
pub(crate) fn without_terminal_controls(raw: &str) -> Option<String> {
    raw.chars().any(is_terminal_control).then(|| {
        strip_ansi(raw)
            .chars()
            .filter(|&c| !is_terminal_control(c))
            .collect()
    })
}

/// Strip ANSI CSI and OSC escape sequences so display width calculations are exact.
pub fn strip_ansi(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            match chars.peek() {
                Some('[') => {
                    chars.next();
                    for ch in chars.by_ref() {
                        if ('@'..='~').contains(&ch) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    chars.next();
                    while let Some(ch) = chars.next() {
                        if ch == '\x07' {
                            break;
                        }
                        if ch == '\x1b' && matches!(chars.peek(), Some('\\')) {
                            chars.next();
                            break;
                        }
                    }
                }
                _ => {}
            }
        } else {
            out.push(c);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn terminal_controls_go_and_lines_joiners_and_variation_selectors_stay() {
        let raw = "a\u{1b}]52;c;ZXZp\u{7}b\u{1b}[2J\r\n\tc\u{9b}\u{7f}\u{202e}\u{2067}d \u{1f469}\u{200d}\u{1f4bb}\u{fe0f}";
        assert_eq!(
            without_terminal_controls(raw).as_deref(),
            Some("ab\n\tcd \u{1f469}\u{200d}\u{1f4bb}\u{fe0f}")
        );
        assert_eq!(without_terminal_controls("line one\n\tline two"), None);
    }

    #[test]
    fn german_french_and_spanish_words_are_lowercased_and_function_words_skipped() {
        assert_eq!(
            tokenize_lower("Überprüfe die Ergebnisse für das ÜBERSETZUNGSMODELL"),
            ["überprüfe", "ergebnisse", "übersetzungsmodell"]
        );
        assert_eq!(
            tokenize_lower("Vérifier les RÉSULTATS avec le tokenizer"),
            ["vérifier", "résultats", "tokenizer"]
        );
        assert_eq!(
            tokenize_lower("Revisar los resultados para el modelo también"),
            ["revisar", "resultados", "modelo"]
        );
        // Three characters, not three bytes: `äh` is two.
        assert_eq!(tokenize_lower("äh GPU"), ["gpu"]);
    }

    #[test]
    fn related_tasks_match_across_letter_case_outside_ascii() {
        let tasks: Vec<TwTask> = ["Fix the build", "ÜBERSETZUNG prüfen"]
            .iter()
            .enumerate()
            .map(|(index, description)| {
                serde_json::from_value(serde_json::json!({
                    "id": index + 1,
                    "uuid": format!("00000000-0000-4000-8000-{index:012}"),
                    "description": description,
                    "status": "pending",
                }))
                .unwrap()
            })
            .collect();
        let ranked = rank_relevant_tasks(&tasks, "die Übersetzung", 1);
        assert_eq!(ranked[0].description, "ÜBERSETZUNG prüfen");
    }

    #[test]
    fn tokens_preserve_order_and_distinct_hyphenated_names() {
        assert_eq!(
            tokenize_lower("The RoPE, LoRA_v2 -- RoPE for qwen-large"),
            ["rope", "lora_v2", "qwen-large"]
        );
    }
}
