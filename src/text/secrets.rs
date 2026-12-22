//! The secrets a text may hold, found so they can be replaced before anything leaves the
//! computer (the messages `harvest` sends) or kept from view (a key pasted into a setting meant
//! for something else, see [`holds_secret`]). Pure: [`redact`] maps text to text.
//!
//! The forms below are a list, and a list of forms is never complete: a secret written in a form
//! not listed here is sent as written. Replaced, wherever they stand in the text:
//!
//! - PEM private key blocks, `-----BEGIN … PRIVATE KEY-----` to the `END` line (to the end of the
//!   text when it has none).
//! - The user information of a URL whose host part holds a `:` or `@`, up to the URL's last `@`:
//!   `postgres://user:pass@host`, `https://token@host`, `redis://:pa?ss@host`.
//! - The value after a name that names a secret: `password = x`, `api_key : x`, `"password":"b"`
//!   inside a longer word, `environ["DB_PASSWORD"] = x`, `?api_key=…&token=…`, `--password x`,
//!   `**Password:** x`, and `\"token\":\"x\"` in quoted JSON. A name names a secret when one of
//!   its parts (split at `_`, `-`, `.`, camelCase and after a run of capitals, or only at `_`, `-`
//!   and `.` with the name in lower case) ends in a word of [`SECRET_ENDINGS`] (`PGPASSWORD_FILE`,
//!   `SECRET_KEY_BASE`, `clientSecret`) or in `key` (`sshkey`, `SSHKey`, but not the [`KEY_WORDS`]
//!   such as `hotkey`), when a part after the first is one of [`SECRET_LATER_PARTS`] (`DB_PASS`,
//!   `OPENAI_API_KEY`, `primary_key`), or, in a URL query, when a part is one of
//!   [`SECRET_QUERY_NAMES`] (`?key=…`). A quoted value goes whole, up to its closing quote even on
//!   a later line. An unquoted one goes to the end of the line when a space follows the `:` or
//!   `=`, and otherwise to the next space (see [`word_end`]). A trailing `\` carries a value onto
//!   the next line. A value left empty, or YAML's `|` or `>`, takes the following lines indented
//!   deeper than the name, or the fenced code block that follows.
//! - `Authorization`, `Proxy-Authorization`, `Cookie` and `Set-Cookie` headers to the end of the
//!   line, or of the quoted string they stand in, whatever the scheme; the token after
//!   `Bearer`; `user:password` after curl's `-u` or `--user`.
//! - Keys that start with one of [`KEY_PREFIXES`] after anything but a letter or digit
//!   (`url=sk-…`, `(ghp_…)`), JSON Web Tokens, and runs of 32 or more key characters that mix
//!   digits with letters as keys do: both cases, or one case without `-` or `_`.
//!
//! Not recognised, among others, and so sent as written:
//!
//! - A password in ordinary prose: "the password is hunter2", "log in with hunter2".
//! - A value after a name not covered above (`login=`, `pin=`, or a lone `pass:` or `key:`,
//!   which are mostly prose), a value set apart from its name in another way (a Markdown table
//!   cell, `password is`), and a short key without a known prefix or a secret name.
//! - A value continued on the next line some other way: a shell here-document, or lines
//!   indented no deeper than the name.
//!
//! Git commit hashes (40 hex digits) and UUIDs are kept on purpose: they name commits and tasks.
//! When unsure, the scanner replaces: a lost word costs little, a sent password does not. So
//! `max_tokens: 4096`, `primary_key: id`, `Token: …` in prose, the rest of a line after
//! `Server=db;Password=x;` and SHA-256 digests are replaced too.

use std::ops::Range;

/// What replaces each secret.
const REDACTED: &str = "[redacted]";

/// How keys of well-known services start; at least 16 characters with digits or both cases
/// count as a key.
const KEY_PREFIXES: [&str; 27] = [
    "sk-",
    "sk_",
    "pk_live_",
    "rk_live_",
    "whsec_",
    "ghp_",
    "gho_",
    "ghu_",
    "ghs_",
    "ghr_",
    "github_pat_",
    "glpat-",
    "xoxb-",
    "xoxp-",
    "xoxa-",
    "xoxs-",
    "xapp-",
    "AKIA",
    "ASIA",
    "AIza",
    "hf_",
    "npm_",
    "pypi-",
    "dop_v1_",
    "shpat_",
    "pplx-",
    "AGE-SECRET-KEY-",
];

/// Words that make a name secret at the end of any of its parts (`pgpassword`, `clientsecret`).
const SECRET_ENDINGS: [&str; 15] = [
    "password",
    "passwords",
    "passwd",
    "passphrase",
    "pwd",
    "secret",
    "secrets",
    "token",
    "tokens",
    "credential",
    "credentials",
    "apikey",
    "privatekey",
    "cookie",
    "authorization",
];

/// Words ending in `key` that name no key; every other part ending in `key` does (`secretkey`,
/// `sshkey`, `ENCRYPTIONKEY`).
const KEY_WORDS: [&str; 10] = [
    "monkey", "donkey", "turkey", "hockey", "jockey", "whiskey", "lackey", "hotkey", "turnkey",
    "malarkey",
];

/// Parts that make a name secret after another part (`DB_PASS`, `OPENAI_API_KEY`). Alone, as
/// in "The key: never cache it" or "Tests pass: 12", they are mostly prose.
const SECRET_LATER_PARTS: [&str; 5] = ["pass", "pw", "auth", "key", "keys"];

/// Parts that make a name secret anywhere in a URL query (`?key=…`, `X-Amz-Signature=…`).
const SECRET_QUERY_NAMES: [&str; 6] = ["key", "pass", "pw", "auth", "sig", "signature"];

/// Headers whose whole value is a credential, whatever its scheme.
const CREDENTIAL_HEADERS: [&str; 4] = [
    "authorization",
    "proxy-authorization",
    "cookie",
    "set-cookie",
];

/// `text` with each secret this module recognises (see the module documentation) replaced by
/// `[redacted]`. Everything else, line breaks included, is kept as it is.
pub(crate) fn redact(text: &str) -> String {
    let mut found = Vec::new();
    private_keys(text, &mut found);
    url_user_info(text, &mut found);
    named_values(text, &mut found);
    bearer_tokens(text, &mut found);
    prefixed_keys(text, &mut found);
    json_web_tokens(text, &mut found);
    key_like_runs(text, &mut found);
    replace(text, found)
}

/// Whether `value`, a whole setting value such as a model's name, holds a key, so that it is
/// neither shown nor stored: the forms [`redact`] knows, except that a long run of letters and
/// digits counts only between punctuation (24 characters or more, with both). Names that
/// models go by, such as `org/Model-R1-Distill-32B`, are long mixed runs with `-` and `/`,
/// which `redact` would take for keys.
pub(crate) fn holds_secret(value: &str) -> bool {
    let mut found = Vec::new();
    private_keys(value, &mut found);
    url_user_info(value, &mut found);
    named_values(value, &mut found);
    bearer_tokens(value, &mut found);
    prefixed_keys(value, &mut found);
    json_web_tokens(value, &mut found);
    let random_part = |part: &str| {
        part.len() >= 24
            && part.bytes().any(|b| b.is_ascii_digit())
            && part.bytes().any(|b| b.is_ascii_alphabetic())
    };
    !found.is_empty()
        || value
            .split(|c: char| !c.is_ascii_alphanumeric())
            .any(random_part)
}

/// `text` with the `found` byte ranges, merged where they overlap or touch, each replaced by
/// one [`REDACTED`].
fn replace(text: &str, found: Vec<Range<usize>>) -> String {
    let mut found: Vec<Range<usize>> = found
        .into_iter()
        .map(|range| on_char_boundaries(text, range))
        .filter(|range| !range.is_empty())
        .collect();
    found.sort_by_key(|range| range.start);
    let mut merged: Vec<Range<usize>> = Vec::new();
    for range in found {
        match merged.last_mut() {
            Some(last) if range.start <= last.end => last.end = last.end.max(range.end),
            _ => merged.push(range),
        }
    }
    let mut out = String::with_capacity(text.len());
    let mut copied = 0;
    for range in merged {
        out.push_str(&text[copied..range.start]);
        out.push_str(REDACTED);
        copied = range.end;
    }
    out.push_str(&text[copied..]);
    out
}

/// `range` widened to whole characters, so a slip in a finder replaces more, never panics.
fn on_char_boundaries(text: &str, range: Range<usize>) -> Range<usize> {
    let mut start = range.start.min(text.len());
    while !text.is_char_boundary(start) {
        start -= 1;
    }
    let mut end = range.end.min(text.len());
    while !text.is_char_boundary(end) {
        end += 1;
    }
    start..end
}

/// Each PEM private or secret key block.
fn private_keys(text: &str, found: &mut Vec<Range<usize>>) {
    let mut from = 0;
    while let Some(offset) = text[from..].find("-----BEGIN") {
        let begin = from + offset;
        let header_end = line_end(text, begin);
        let header = &text[begin..header_end];
        from = if header.contains("PRIVATE KEY") || header.contains("SECRET KEY") {
            let end = text[header_end..]
                .find("-----END")
                .map_or(text.len(), |n| line_end(text, header_end + n));
            found.push(begin..end);
            end
        } else {
            header_end
        };
    }
}

/// The user information of each URL whose part before the first `/`, `?` or `#` holds a `:` or an
/// `@`: everything up to the last `@` of the URL, which ends at a space or quote. So a password
/// with `/`, `?`, `#` or `@` in it goes whole, and so may a host with a port (`host:8080/x@y`);
/// `https://medium.com/@user` is kept.
fn url_user_info(text: &str, found: &mut Vec<Range<usize>>) {
    let end_from = |start: usize, stops: &str| {
        text[start..]
            .find(|c: char| c.is_whitespace() || stops.contains(c))
            .map_or(text.len(), |n| start + n)
    };
    // The end and the last `@` of the run without spaces and quotes looked at last. URLs that
    // follow each other in one run share them, so a long run is searched once.
    let (mut stop, mut last_at) = (0, None);
    for (scheme_end, _) in text.match_indices("://") {
        let start = scheme_end + 3;
        if start >= stop {
            stop = end_from(start, "\"'`<>");
            last_at = text[start..stop].rfind('@').map(|at| start + at);
        }
        if let Some(at) = last_at.filter(|&at| at > start)
            && text[start..end_from(start, "/?#\"'`<>")].contains([':', '@'])
        {
            found.push(start..at);
        }
    }
}

/// The value after each name that names a secret.
fn named_values(text: &str, found: &mut Vec<Range<usize>>) {
    let bytes = text.as_bytes();
    let mut at = 0;
    let mut cur_line_start = 0;
    let mut cur_line_end = line_end(text, 0);
    while at < bytes.len() {
        if !is_name_byte(bytes[at]) {
            if bytes[at] == b'\n' {
                cur_line_start = at + 1;
                cur_line_end = line_end(text, cur_line_start);
            }
            at += 1;
            continue;
        }
        let start = at;
        if start > cur_line_end {
            cur_line_start = line_start(text, start);
            cur_line_end = line_end(text, start);
        }
        at = run_end(bytes, at, is_name_byte);
        if let Some(value) = named_value(text, start..at, cur_line_start, cur_line_end) {
            at = at.max(value.end);
            found.push(value);
        }
    }
}

/// What a name announces.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Named {
    /// A secret value.
    Secret,
    /// A header whose value, to the end of the line, is a credential.
    Header,
}

/// The secret after the name at `name`, when the name names one and a value follows it.
fn named_value(
    text: &str,
    name: Range<usize>,
    cur_line_start: usize,
    cur_line_end: usize,
) -> Option<Range<usize>> {
    let bytes = text.as_bytes();
    let raw = &text[name.clone()];
    let word = raw.trim_matches(['-', '.']);
    let flag = raw.starts_with('-');
    let before = name.start.checked_sub(1).map(|i| bytes[i]);
    if flag && matches!(word, "u" | "user") {
        // curl's `-u user:password`.
        let start = skip_blanks(
            bytes,
            name.end + usize::from(bytes.get(name.end) == Some(&b'=')),
        );
        let value = token_value(text, start)?;
        return text[value.clone()].contains(':').then_some(value);
    }
    // A name in quotes, `"password":`, or in escaped quotes, `\"password\":`, is closed here;
    // one that opens a quoted string, `"Authorization: …"`, ends its value at the quote.
    let mut enclosing = before.filter(|b| matches!(b, b'"' | b'\'' | b'`'));
    let mut at = name.end;
    if let Some(quote) = enclosing {
        let closing = match (bytes.get(at), bytes.get(at + 1)) {
            (Some(&b), _) if b == quote => 1,
            (Some(b'\\'), Some(&b)) if b == quote => 2,
            _ => 0,
        };
        if closing > 0 {
            at += closing;
            enclosing = None;
        }
    }
    // Past blanks, Markdown's `**` and the brackets of a subscript (`environ["DB_PASSWORD"] =`).
    let after_name = run_end(bytes, at, |b| {
        matches!(b, b' ' | b'\t' | b'*' | b']' | b')')
    });
    let Some(after_separator) = separator(bytes, after_name) else {
        // `--password hunter2`
        if flag && after_name > at && classify(word, false).is_some() {
            return token_value(text, after_name);
        }
        return None;
    };
    let in_query = matches!(before, Some(b'?' | b'&'));
    let kind = classify(word, in_query)?;
    let after_emphasis = skip_emphasis(bytes, after_separator);
    let value_start = skip_blanks(bytes, after_emphasis);
    let this_line_end = if value_start <= cur_line_end {
        cur_line_end
    } else {
        line_end(text, value_start)
    };
    let rest = text[value_start..this_line_end].trim_end();
    if rest.is_empty() || is_block_indicator(rest) {
        return value_below(text, cur_line_start, this_line_end);
    }
    if let Some(quoted) = quoted_value(text, value_start) {
        return Some(quoted);
    }
    let end = if kind == Named::Header || value_start > after_emphasis {
        enclosing
            .and_then(|quote| text[value_start..this_line_end].find(char::from(quote)))
            .map_or(this_line_end, |n| value_start + n)
    } else {
        word_end(bytes, value_start, in_query, enclosing)
    };
    let end = if end == this_line_end {
        continued(text, end)
    } else {
        end
    };
    Some(value_start..trim_end(text, value_start, end))
}

/// Where an unquoted value that no space follows the separator of ends: at a space or the quote
/// the name stands in, and at `&` in a URL query. Closing punctuation at the very end of the word
/// stays (`f(password=x)`, `password=x.`).
fn word_end(bytes: &[u8], start: usize, in_query: bool, enclosing: Option<u8>) -> usize {
    let mut end = run_end(bytes, start, |b| {
        !(b.is_ascii_whitespace() || Some(b) == enclosing || (in_query && b == b'&'))
    });
    while end > start && b")]}>,.;:'\"`".contains(&bytes[end - 1]) {
        end -= 1;
    }
    end
}

/// What `word`, a name with its leading dashes taken off, announces, if anything.
fn classify(word: &str, in_query: bool) -> Option<Named> {
    if CREDENTIAL_HEADERS
        .iter()
        .any(|header| word.eq_ignore_ascii_case(header))
    {
        return Some(Named::Header);
    }
    // The parts as written, and those of the name in lower case, which capitals don't split
    // (`PASSWORDs`, `PASSword`).
    let secret = [name_parts(word), name_parts(&word.to_ascii_lowercase())]
        .iter()
        .any(|parts| {
            parts.iter().enumerate().any(|(i, part)| {
                SECRET_ENDINGS.iter().any(|ending| part.ends_with(ending))
                    || (part.len() > 3
                        && part.ends_with("key")
                        && !KEY_WORDS.contains(&part.as_str()))
                    || (i > 0 && SECRET_LATER_PARTS.contains(&part.as_str()))
                    || (in_query && SECRET_QUERY_NAMES.contains(&part.as_str()))
            })
        });
    secret.then_some(Named::Secret)
}

/// The lowercase parts of `name`, split at `_`, `-`, `.` and where camelCase starts a word,
/// also after a run of capitals (`SSHKey`: `ssh`, `key`).
fn name_parts(name: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let mut part = String::new();
    let mut after_lower = false;
    let mut capitals = 0;
    for c in name.chars() {
        if matches!(c, '_' | '-' | '.') {
            if !part.is_empty() {
                parts.push(std::mem::take(&mut part));
            }
            after_lower = false;
            capitals = 0;
            continue;
        }
        if c.is_ascii_uppercase() && after_lower {
            parts.push(std::mem::take(&mut part));
        }
        if c.is_ascii_lowercase() && capitals >= 2 {
            // The last capital of the run starts this word.
            let first = part.pop();
            parts.push(std::mem::take(&mut part));
            part.extend(first);
        }
        after_lower = c.is_ascii_lowercase() || c.is_ascii_digit();
        capitals = if c.is_ascii_uppercase() {
            capitals + 1
        } else {
            0
        };
        part.push(c.to_ascii_lowercase());
    }
    if !part.is_empty() {
        parts.push(part);
    }
    parts
}

/// Where the value starts after a `:`, `=`, `:=`, `=>` or `==` at `at`; `None` for anything
/// else, `::` (a Rust path) and `://` (a URL) included.
fn separator(bytes: &[u8], at: usize) -> Option<usize> {
    match (bytes.get(at), bytes.get(at + 1)) {
        (Some(b':'), Some(b'=')) | (Some(b'='), Some(b'>' | b'=')) => Some(at + 2),
        (Some(b':'), Some(b':')) => None,
        (Some(b':'), Some(b'/')) if bytes.get(at + 2) == Some(&b'/') => None,
        (Some(b':' | b'='), _) => Some(at + 1),
        _ => None,
    }
}

/// Whether the rest of a line after a name's separator starts a YAML block (`|`, `>-`, `|2`).
fn is_block_indicator(rest: &str) -> bool {
    rest.strip_prefix(['|', '>'])
        .is_some_and(|flags| flags.chars().all(|c| matches!(c, '-' | '+' | '0'..='9')))
}

/// A value on the lines below a name whose own line holds none: the lines indented deeper than
/// the name's line (`key_line`), or a fenced code block right below.
fn value_below(text: &str, key_line: usize, from: usize) -> Option<Range<usize>> {
    let key_indent = indent(&text[key_line..]);
    let mut start = None;
    let mut end = from;
    let mut at = from;
    while at < text.len() {
        let line = at + 1;
        let line_end = line_end(text, line);
        let content = &text[line..line_end];
        if content.trim().is_empty() {
            at = line_end;
            continue;
        }
        if start.is_none() && content.trim_start().starts_with("```") {
            let body = (line_end + 1).min(text.len());
            let close = text[body..].find("```").map_or(text.len(), |n| body + n);
            return Some(body..body + text[body..close].trim_end().len());
        }
        if indent(content) <= key_indent {
            break;
        }
        start.get_or_insert(line + indent(content));
        end = trim_end(text, line, line_end);
        at = line_end;
    }
    start.map(|start| start..end)
}

/// The inside of the quoted string at `at`, up to its closing quote even on a later line; an
/// unclosed one runs to the end of its line. Knows `"`, `'`, backticks, Python's triple quotes
/// and escaped quotes (`\"`).
fn quoted_value(text: &str, at: usize) -> Option<Range<usize>> {
    const QUOTES: [&str; 7] = ["\"\"\"", "'''", "\\\"", "\\'", "\"", "'", "`"];
    let quote = QUOTES
        .iter()
        .find(|quote| text[at..].starts_with(**quote))?;
    let body = at + quote.len();
    let close = match quote.as_bytes() {
        [single] => {
            let bytes = text.as_bytes();
            let mut i = body;
            loop {
                match bytes.get(i) {
                    None => break None,
                    Some(b'\\') => i += 2,
                    Some(b) if b == single => break Some(i),
                    Some(_) => i += 1,
                }
            }
        }
        _ => text[body..].find(quote).map(|n| body + n),
    };
    Some(body..close.unwrap_or_else(|| line_end(text, body)))
}

/// The value after a flag at `at`: a quoted string or one word.
fn token_value(text: &str, at: usize) -> Option<Range<usize>> {
    if let Some(quoted) = quoted_value(text, at) {
        return Some(quoted);
    }
    let end = text[at..]
        .find(char::is_whitespace)
        .map_or(text.len(), |n| at + n);
    (end > at).then_some(at..end)
}

/// `end`, a line end, moved past the lines a trailing `\` continues onto.
fn continued(text: &str, mut end: usize) -> usize {
    while end < text.len()
        && text[..end]
            .trim_end_matches([' ', '\t', '\r'])
            .ends_with('\\')
    {
        end = line_end(text, end + 1);
    }
    end
}

/// The token after each `Bearer`.
fn bearer_tokens(text: &str, found: &mut Vec<Range<usize>>) {
    let bytes = text.as_bytes();
    for (start, window) in bytes.windows(6).enumerate() {
        if !window.eq_ignore_ascii_case(b"bearer")
            || (start > 0 && bytes[start - 1].is_ascii_alphanumeric())
        {
            continue;
        }
        let token_start = skip_blanks(bytes, start + 6);
        if token_start == start + 6 {
            continue;
        }
        let token_end = run_end(bytes, token_start, |b| {
            b.is_ascii_alphanumeric() || b"._~+/=-".contains(&b)
        });
        let token = &bytes[token_start..token_end];
        // "the bearer of bad news" keeps its words: a token has 20 characters or a non-letter.
        if token.len() >= 20 || (token.len() >= 8 && !token.iter().all(u8::is_ascii_alphabetic)) {
            found.push(token_start..token_end);
        }
    }
}

/// Each key that starts with one of [`KEY_PREFIXES`].
fn prefixed_keys(text: &str, found: &mut Vec<Range<usize>>) {
    let is_key_char = |b: u8| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-');
    let bytes = text.as_bytes();
    let mut at = 0;
    while at < bytes.len() {
        if !is_key_char(bytes[at]) {
            at += 1;
            continue;
        }
        let run_start = at;
        let end = run_end(bytes, run_start, is_key_char);
        at = end;
        if end - run_start < 16 {
            continue;
        }
        // Precompute the last occurrence of digit/upper/lower in this run so every candidate
        // prefix inside a long run (such as `sk-sk-sk-...`) is checked in O(1).
        let (mut last_digit, mut last_upper, mut last_lower) = (None, None, None);
        for (i, &b) in bytes[run_start..end].iter().enumerate() {
            let pos = run_start + i;
            if b.is_ascii_digit() {
                last_digit = Some(pos);
            } else if b.is_ascii_uppercase() {
                last_upper = Some(pos);
            } else if b.is_ascii_lowercase() {
                last_lower = Some(pos);
            }
        }
        for start in run_start..end {
            if end - start < 16 {
                break;
            }
            if start > run_start && bytes[start - 1].is_ascii_alphanumeric() {
                continue;
            }
            let Some(prefix) = KEY_PREFIXES
                .iter()
                .find(|prefix| bytes[start..end].starts_with(prefix.as_bytes()))
            else {
                continue;
            };
            let body_start = start + prefix.len();
            let has_digit = last_digit.is_some_and(|i| i >= body_start);
            let has_both = last_upper.is_some_and(|i| i >= body_start)
                && last_lower.is_some_and(|i| i >= body_start);
            if has_digit || has_both {
                // Any later match in this run would be a subrange of `start..end`.
                found.push(start..end);
                break;
            }
        }
    }
}

/// Each JSON Web Token: three base64 parts, the first an encoded `{"`.
fn json_web_tokens(text: &str, found: &mut Vec<Range<usize>>) {
    let is_jwt_char = |b: u8| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.');
    let bytes = text.as_bytes();
    let mut at = 0;
    while at < bytes.len() {
        if !is_jwt_char(bytes[at]) {
            at += 1;
            continue;
        }
        let run_start = at;
        let run_end = run_end(bytes, run_start, is_jwt_char);
        at = run_end;
        let trimmed_end = run_start + text[run_start..run_end].trim_end_matches('.').len();
        if trimmed_end - run_start < 32 {
            continue;
        }
        let mut dots_remaining = bytes[run_start..trimmed_end]
            .iter()
            .filter(|&&b| b == b'.')
            .count();
        if dots_remaining < 2 {
            continue;
        }
        for start in run_start..trimmed_end {
            if trimmed_end - start < 32 || dots_remaining < 2 {
                break;
            }
            let matched = (start == run_start || !bytes[start - 1].is_ascii_alphanumeric())
                && bytes[start..trimmed_end].starts_with(b"eyJ");
            if matched {
                found.push(start..trimmed_end);
                break;
            }
            if bytes[start] == b'.' {
                dots_remaining -= 1;
            }
        }
    }
}

/// Each long run of key characters that looks random.
fn key_like_runs(text: &str, found: &mut Vec<Range<usize>>) {
    let is_key_byte = |b: u8| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'+' | b'/');
    let bytes = text.as_bytes();
    let mut at = 0;
    while at < bytes.len() {
        if !is_key_byte(bytes[at]) {
            at += 1;
            continue;
        }
        let start = at;
        let core_end = run_end(bytes, at, is_key_byte);
        // Base64 padding.
        at = core_end;
        while at < bytes.len() && at - core_end < 2 && bytes[at] == b'=' {
            at += 1;
        }
        if looks_random(&text[start..core_end]) {
            found.push(start..at);
        }
    }
}

/// Whether `run`, letters, digits and `_-+/`, looks like a key: 32 characters or more with
/// digits and letters in both cases, or in one case without `-` or `_` (which identifiers and
/// UUIDs have). A `/` (a path) needs both cases. 40 hex digits are a Git commit and kept.
fn looks_random(run: &str) -> bool {
    let has = |test: fn(&u8) -> bool| run.as_bytes().iter().any(test);
    let commit = run.len() == 40 && run.bytes().all(|b| b.is_ascii_hexdigit());
    if run.len() < 32 || !has(u8::is_ascii_digit) || commit {
        return false;
    }
    let both_cases = has(u8::is_ascii_uppercase) && has(u8::is_ascii_lowercase);
    if run.contains('/') {
        return both_cases;
    }
    both_cases || !run.contains(['_', '-'])
}

fn is_name_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.')
}

/// The end of the run of bytes from `at` that pass `keep`.
fn run_end(bytes: &[u8], at: usize, keep: impl Fn(u8) -> bool) -> usize {
    bytes[at..]
        .iter()
        .position(|&b| !keep(b))
        .map_or(bytes.len(), |n| at + n)
}

fn skip_blanks(bytes: &[u8], at: usize) -> usize {
    run_end(bytes, at.min(bytes.len()), |b| matches!(b, b' ' | b'\t'))
}

/// Past Markdown's `**` after a name's colon (`**Password:** x`).
fn skip_emphasis(bytes: &[u8], at: usize) -> usize {
    run_end(bytes, at.min(bytes.len()), |b| b == b'*')
}

/// Where the line holding `at` ends: at its `\n`, or at the end of `text`.
fn line_end(text: &str, at: usize) -> usize {
    text[at..].find('\n').map_or(text.len(), |n| at + n)
}

/// Where the line holding `at` starts.
fn line_start(text: &str, at: usize) -> usize {
    text[..at].rfind('\n').map_or(0, |n| n + 1)
}

/// `end` moved back over spaces, tabs and `\r`, not before `start`.
fn trim_end(text: &str, start: usize, end: usize) -> usize {
    start + text[start..end].trim_end_matches([' ', '\t', '\r']).len()
}

fn indent(line: &str) -> usize {
    line.len() - line.trim_start_matches([' ', '\t']).len()
}

#[cfg(test)]
mod tests {
    // Key-like fixtures are assembled with `concat!` so that secret scanners run on this public
    // repository don't take them for real keys.
    use super::*;

    #[test]
    fn model_names_hold_no_secret_and_keys_pasted_in_their_place_do() {
        for model in [
            "gpt-5-mini",
            "qwen3:8b",
            "whisper-1",
            "Systran/faster-whisper-large-v3",
            "mlx-community/whisper-large-v3-turbo",
            "text-embedding-3-small",
            "nomic-embed-text:v1.5",
            "claude-sonnet-4-5-20250929",
            "meta-llama/Llama-3.3-70B-Instruct",
            "deepseek-ai/DeepSeek-R1-Distill-Qwen-32B",
            "mistralai/Mistral-Small-24B-Instruct-2501",
            "nvidia/Llama-3_1-Nemotron-Ultra-253B-v1",
            "llama3.1:8b-instruct-q4_K_M",
            "hf.co/bartowski/Qwen2.5-7B-Instruct-GGUF:Q4_K_M",
            "command whisper-cli",
        ] {
            assert!(!holds_secret(model), "{model}");
        }
        // Assembled so that secret scanners don't take the fixtures for real keys.
        for key in [
            concat!("sk", "-proj-SECRETKEY0123456789abcdef"),
            concat!("gsk", "_aB3dE5gH7jK9mN1pQ3sT5vW7yZ9bC1dE3fG5hJ7kL9"),
            concat!("AI", "zaSyD-abcdefghijklmnopqrstuvwxyz12345"),
            concat!("hf", "_abcdefghijklmnopqrstuvwxyzABCDEF12"),
            "3f9a1c0b7e2d4f6a8b0c1d2e3f4a5b6c7d8e9f0a1b2c3d4e5f6a7b8c9d0e1f2a",
            "aB3dE5gH7jK9mN1pQ3sT5vW7yZ9bC1dE",
            "https://user:pass@example.invalid/v1",
        ] {
            assert!(holds_secret(key), "{key}");
        }
    }

    #[test]
    fn secrets_in_every_known_form_are_replaced() {
        let cases: &[(&str, &str)] = &[
            // Name and value, spaced, quoted, in one word, several in a row.
            ("password = hunter2", "password = [redacted]"),
            ("api_key : x", "api_key : [redacted]"),
            ("password: my long pass phrase", "password: [redacted]"),
            (
                "password: \"my long pass phrase\" for now",
                "password: \"[redacted]\" for now",
            ),
            ("clientSecret: 'abc' ok", "clientSecret: '[redacted]' ok"),
            (
                "{\"user\":\"a\",\"password\":\"b\",\"n\":1}",
                "{\"user\":\"a\",\"password\":\"[redacted]\",\"n\":1}",
            ),
            (
                "{\\\"token\\\":\\\"abc\\\"}",
                "{\\\"token\\\":\\\"[redacted]\\\"}",
            ),
            (
                "\"api_key\": \"pa\\\"ss\" ok",
                "\"api_key\": \"[redacted]\" ok",
            ),
            (
                "x = { password: \"a\nb\" }",
                "x = { password: \"[redacted]\" }",
            ),
            (
                "password = \"\"\"one\ntwo\"\"\"",
                "password = \"\"\"[redacted]\"\"\"",
            ),
            ("`DB_PASSWORD`: hunter2", "`DB_PASSWORD`: [redacted]"),
            ("`DB_PASSWORD=hunter2` now", "`DB_PASSWORD=[redacted]` now"),
            ("**Password:** hunter2", "**Password:** [redacted]"),
            (
                "the **DB password**: hunter2",
                "the **DB password**: [redacted]",
            ),
            ("password := hunter2", "password := [redacted]"),
            ("'password' => 'hunter2',", "'password' => '[redacted]',"),
            // Subscripts.
            (
                "os.environ[\"DB_PASSWORD\"] = \"hunter2\"",
                "os.environ[\"DB_PASSWORD\"] = \"[redacted]\"",
            ),
            (
                "config['password']='hunter2'",
                "config['password']='[redacted]'",
            ),
            ("$env:API_KEY = 'hunter2'", "$env:API_KEY = '[redacted]'"),
            // Unquoted values end at a space, not at punctuation inside the word.
            ("password=abc&hunter2 x", "password=[redacted] x"),
            (
                "DB_PASSWORD=abc;hunter2 next",
                "DB_PASSWORD=[redacted] next",
            ),
            ("PASSWORD=abc)hunter2", "PASSWORD=[redacted]"),
            ("password=ab}hunter2", "password=[redacted]"),
            ("f(password=hunter2), g()", "f(password=[redacted]), g()"),
            ("Set password=hunter2.", "Set password=[redacted]."),
            (
                "Server=db;Password=hunter2;User=a",
                "Server=db;Password=[redacted]",
            ),
            ("API_KEYS=alice:abc,bob:hunter2", "API_KEYS=[redacted]"),
            ("TOKENS=ab==,hunter2=", "TOKENS=[redacted]"),
            (
                "{\"password\":\"a\",\"user\":\"b\"}",
                "{\"password\":\"[redacted]\",\"user\":\"b\"}",
            ),
            // Names that don't end in a listed word.
            ("DB_PASS=hunter2 rest", "DB_PASS=[redacted] rest"),
            ("pwd: hunter2", "pwd: [redacted]"),
            ("passphrase=correct", "passphrase=[redacted]"),
            ("SECRET_KEY_BASE=abc", "SECRET_KEY_BASE=[redacted]"),
            ("PGPASSWORD_FILE=/run/pg", "PGPASSWORD_FILE=[redacted]"),
            (
                "spring.datasource.password=x",
                "spring.datasource.password=[redacted]",
            ),
            ("apiKey: abc", "apiKey: [redacted]"),
            ("MYSQL_PW=x", "MYSQL_PW=[redacted]"),
            (
                concat!(
                    "aws_secret_access_key = wJalrXUtnFEMI",
                    "/K7MDENG/bPxRfiCYEXAMPLEKEY"
                ),
                "aws_secret_access_key = [redacted]",
            ),
            // Names written as one word, or with a run of capitals.
            ("secretkey=hunter2", "secretkey=[redacted]"),
            ("authkey=hunter2", "authkey=[redacted]"),
            ("sshkey: hunter2", "sshkey: [redacted]"),
            ("ENCRYPTIONKEY=hunter2", "ENCRYPTIONKEY=[redacted]"),
            ("SSHKey=hunter2", "SSHKey=[redacted]"),
            ("APIKey=hunter2", "APIKey=[redacted]"),
            ("masterKey = hunter2", "masterKey = [redacted]"),
            ("PASSWORDs: hunter2", "PASSWORDs: [redacted]"),
            ("PASSword=hunter2", "PASSword=[redacted]"),
            ("SECRETs: hunter2", "SECRETs: [redacted]"),
            // URLs.
            (
                "postgres://user:pass@host/db",
                "postgres://[redacted]@host/db",
            ),
            (
                "https://token@host/repo.git",
                "https://[redacted]@host/repo.git",
            ),
            (
                "postgres://user:pa/hunter2@host/db",
                "postgres://[redacted]@host/db",
            ),
            ("https://user:pa#hunter2@host/", "https://[redacted]@host/"),
            ("redis://:pa?hunter2@host", "redis://[redacted]@host"),
            ("https://user:hunter2@host/a@b", "https://[redacted]@b"),
            (
                "postgres://u:123/hunter2@host",
                "postgres://[redacted]@host",
            ),
            ("redis://:123#hunter2@host", "redis://[redacted]@host"),
            (
                "postgres://user:p@ss/hunter2@host/db",
                "postgres://[redacted]@host/db",
            ),
            ("'http://localhost:8080/x@y' z", "'http://[redacted]@y' z"),
            (
                "https://host/x?api_key=abc123&token=def456&page=2",
                "https://host/x?api_key=[redacted]&token=[redacted]&page=2",
            ),
            (
                "https://maps/api?key=xyz&q=Paris",
                "https://maps/api?key=[redacted]&q=Paris",
            ),
            (
                "s3/k?X-Amz-Signature=abc123def&X-Amz-Date=1",
                "s3/k?X-Amz-Signature=[redacted]&X-Amz-Date=1",
            ),
            // Headers, whatever the scheme.
            (
                concat!("Authorization: Basic ", "dXNlcjpwYXNz"),
                "Authorization: [redacted]",
            ),
            (
                "-H 'Authorization: Token abc' https://host",
                "-H 'Authorization: [redacted]' https://host",
            ),
            ("Cookie: session=abc; csrftoken=def", "Cookie: [redacted]"),
            ("Set-Cookie: id=a3fWa; Secure", "Set-Cookie: [redacted]"),
            (
                "Proxy-Authorization:Basic x",
                "Proxy-Authorization:[redacted]",
            ),
            ("x-api-key: abc", "x-api-key: [redacted]"),
            // Flags.
            (
                "--password hunter2 --verbose",
                "--password [redacted] --verbose",
            ),
            ("--password \"a b\" -v", "--password \"[redacted]\" -v"),
            ("--api-key=abc123 -v", "--api-key=[redacted] -v"),
            (
                "curl -u admin:hunter2 https://host",
                "curl -u [redacted] https://host",
            ),
            // Values on the following lines.
            (
                "password: |\n  line one\n\n  line two\nnext: 1",
                "password: |\n  [redacted]\nnext: 1",
            ),
            (
                "db:\n  password: >-\n    folded\nport: 5432",
                "db:\n  password: >-\n    [redacted]\nport: 5432",
            ),
            (
                "credentials:\n  user: a\n  pass: b\nport: 5432",
                "credentials:\n  [redacted]\nport: 5432",
            ),
            (
                "\"password\":\n    \"x\"\n}",
                "\"password\":\n    [redacted]\n}",
            ),
            ("TOKEN=abc\\\ndef\nnext", "TOKEN=[redacted]\nnext"),
            (
                "export TOKEN = abc \\\n  def\nnext",
                "export TOKEN = [redacted]\nnext",
            ),
            (
                "Here is the token:\n```\nhunter2\n```\nDone.",
                "Here is the token:\n```\n[redacted]\n```\nDone.",
            ),
            // Keys with a known prefix, at any boundary.
            (
                concat!("url=sk", "-proj-abcdefghijklmnop1234"),
                "url=[redacted]",
            ),
            (
                concat!("(ghp", "_ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789),x"),
                "([redacted]),x",
            ),
            (
                concat!("key AKIA", "IOSFODNN7EXAMPLE here"),
                "key [redacted] here",
            ),
            (
                concat!("Use OPENAI_API_KEY=sk", "-proj-abcdefghijklmnop1234 now"),
                "Use OPENAI_API_KEY=[redacted] now",
            ),
            // Bearer tokens, JSON Web Tokens, private keys and long random runs.
            ("Bearer abc123def456", "Bearer [redacted]"),
            (
                concat!(
                    "jwt eyJhbGciOiJIUzI1NiJ9.",
                    "eyJzdWIiOiIxIn0.",
                    "dozjgNryP4J3jVmNHl0w5N_XgL0n3I9PlFUP0THsR8U."
                ),
                "jwt [redacted].",
            ),
            (
                concat!(
                    "a\n-----BEGIN OPENSSH PRIVATE",
                    " KEY-----\nb3Blbn\n-----END OPENSSH PRIVATE KEY-----\nb"
                ),
                "a\n[redacted]\nb",
            ),
            (
                concat!("-----BEGIN RSA PRIVATE", " KEY-----\nMIIE"),
                "[redacted]",
            ),
            (
                concat!(
                    "blob a2V5LXdpdGgtbWFueS1jaGFy",
                    "YWN0ZXJzLTEyMzQ1Njc4OTA= end"
                ),
                "blob [redacted] end",
            ),
            (
                concat!(
                    "digest 9f86d081884c7d659a2feaa0",
                    "c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08"
                ),
                "digest [redacted]",
            ),
            // Text that is not ASCII around a secret.
            (
                "Passwort für pwd: geheimnis ✓",
                "Passwort für pwd: [redacted]",
            ),
            ("ü password=ä😀b c", "ü password=[redacted] c"),
        ];
        for (input, expected) in cases {
            assert_eq!(redact(input), *expected, "input: {input:?}");
        }
    }

    #[test]
    fn ordinary_text_is_kept() {
        for text in [
            "The key: never cache it",
            "monkey: banana",
            "hotkey: ctrl+shift+v",
            "turkey = bird",
            "keyboard: qwerty",
            "https://host/path@v2?x=1",
            "see https://medium.com/@user/post",
            "http://localhost:8080/x",
            "cargo add tokio@1.2",
            "std::fs::read",
            "Meet at 12:30, then 14:00.",
            "https://host/path?page=2&sort=asc",
            "See https://example.com/a/very/long/path/that/is/not/a/key123456",
            "commit 3f2c1a9 and 0123456789abcdef0123456789abcdef01234567",
            "task 9b1deb4d-3b7d-4bad-9bdd-2b0d7b3dcb6d",
            "The tokenizer: BPE",
            "keyId: 7",
            "Tests pass: 12 of 12",
            "sk-learn and scikit-learn and a task-sk-proj",
            "test_harvest_queues_proposals_from_a_v2_transcript",
            "the bearer of bad news",
            "git@github.com:owner/repo.git",
            "-----BEGIN PUBLIC KEY-----\nMIIB\n-----END PUBLIC KEY-----",
            "if password.is_empty() { return; }",
            "--password-file\n",
            "a: |\n  kept\nb",
            "Password:\nnot indented, so not a value",
            "",
        ] {
            assert_eq!(redact(text), text);
        }
    }

    #[test]
    fn text_cut_anywhere_is_scanned_without_a_panic() {
        let sample = concat!(
            "ü \"password\": \"ä\\\"😀\nb\" --token\t'x\n Bearer \\\"key\\\"\n",
            "a:\n  password: |\n  ```\nTOKEN=a\\\n Cookie:é https://ü:ö@h/?key=\"\"\"\n",
            "-----BEGIN X PRIVATE",
            " KEY-----\neyJ.ä sk-ü ghp",
            "_ABCDEFGHIJKLMNOP1234 -u a:ü redis://:ä?ö@h SSHKey=ü;x"
        );
        for (cut, _) in sample.char_indices() {
            for part in [&sample[..cut], &sample[cut..]] {
                let redacted = redact(part);
                if part.contains(concat!("ghp", "_ABCDEFGHIJKLMNOP1234")) {
                    assert!(!redacted.contains("ABCDEFGHIJKLMNOP1234"), "{part:?}");
                }
            }
        }
    }

    #[test]
    fn a_password_in_prose_is_not_recognised() {
        // What the documentation promises not to catch.
        for text in ["the password is hunter2", "log in with hunter2", "pin=1234"] {
            assert_eq!(redact(text), text);
        }
    }

    #[test]
    fn aws_sts_perplexity_age_and_secret_pem_keys_are_redacted() {
        let sts = concat!("ASIA", "IOSFODNN7EXAMPLE");
        assert_eq!(redact(&format!("key {sts} ok")), "key [redacted] ok");

        let pplx = format!("pplx-{}", "0123456789abcdef".repeat(3));
        assert_eq!(redact(&format!("key {pplx} ok")), "key [redacted] ok");

        let age = format!("AGE-SECRET-KEY-1{}", "Q".repeat(58));
        assert_eq!(redact(&format!("key {age} ok")), "key [redacted] ok");

        let pem = "-----BEGIN AGE SECRET KEY-----\nabc123\n-----END AGE SECRET KEY-----";
        assert_eq!(redact(pem), "[redacted]");
    }

    #[test]
    fn pathological_repetitive_inputs_scan_in_linear_time() {
        let started = std::time::Instant::now();
        let sk_run = "sk-".repeat(25_000);
        assert_eq!(redact(&sk_run), sk_run);
        let jwt_no_dots = "eyJ".repeat(20_000);
        assert_eq!(redact(&jwt_no_dots), jwt_no_dots);
        let jwt_dotted = ".eyJ".repeat(20_000);
        assert_eq!(redact(&jwt_dotted), ".[redacted]");
        let json_line = r#"{"token":"x","#.repeat(10_000);
        let out = redact(&json_line);
        assert!(out.contains("[redacted]"));
        assert!(
            started.elapsed() < std::time::Duration::from_secs(2),
            "secret scanning took {:?}",
            started.elapsed()
        );
    }
}
