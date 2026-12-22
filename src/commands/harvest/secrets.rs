//! The secrets a coding session's messages may hold, found in the text so `harvest` can replace
//! them before anything leaves the computer. Pure: [`redact`] maps text to text.
//!
//! Replaced, wherever they stand in the text:
//!
//! - PEM private key blocks, `-----BEGIN … PRIVATE KEY-----` to the `END` line (to the end of the
//!   text when it has none).
//! - The user information of a URL: `postgres://user:pass@host`, `https://token@host`.
//! - The value after a name that names a secret: `password = x`, `api_key : x`, `"password":"b"`
//!   inside a longer word, `?api_key=…&token=…`, `--password x`, `**Password:** x`, and
//!   `\"token\":\"x\"` in quoted JSON. A name names a secret when one of its parts (split at `_`,
//!   `-`, `.` and camelCase) ends in a word of [`SECRET_ENDINGS`] (`PGPASSWORD_FILE`,
//!   `SECRET_KEY_BASE`, `clientSecret`), when a part after the first is one of
//!   [`SECRET_LATER_PARTS`] (`DB_PASS`, `OPENAI_API_KEY`, `primary_key`), or, in a URL query,
//!   when a part is one of [`SECRET_QUERY_NAMES`] (`?key=…`). A quoted value goes whole, up to
//!   its closing quote even on a later line; an unquoted one up to the next space, comma, `&`,
//!   quote or bracket, or to the end of the line when a space follows the `:` or `=`. A trailing
//!   `\` carries a value onto the next line. A value left empty, or YAML's `|` or `>`, takes the
//!   following lines indented deeper than the name, or the fenced code block that follows.
//! - `Authorization`, `Proxy-Authorization`, `Cookie` and `Set-Cookie` headers to the end of the
//!   line, or of the quoted string they stand in, whatever the scheme; the token after
//!   `Bearer`; `user:password` after curl's `-u` or `--user`.
//! - Keys that start with one of [`KEY_PREFIXES`] after anything but a letter or digit
//!   (`url=sk-…`, `(ghp_…)`), JSON Web Tokens, and runs of 32 or more key characters that mix
//!   digits with letters as keys do: both cases, or one case without `-` or `_`.
//!
//! Not recognised, and so sent as written:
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
//! `token_count: 3`, `primary_key: id`, `Token: …` in prose and SHA-256 digests are replaced too;
//! only a part `tokens` (`max_tokens: 4096`) is deliberately kept: it counts, it isn't a secret.

use std::ops::Range;

/// What replaces each secret.
const REDACTED: &str = "[redacted]";

/// How keys of well-known services start; at least 16 characters with digits or both cases
/// count as a key.
const KEY_PREFIXES: [&str; 24] = [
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
    "AIza",
    "hf_",
    "npm_",
    "pypi-",
    "dop_v1_",
    "shpat_",
];

/// Words that make a name secret at the end of any of its parts (`pgpassword`, `clientsecret`).
const SECRET_ENDINGS: [&str; 14] = [
    "password",
    "passwords",
    "passwd",
    "passphrase",
    "pwd",
    "secret",
    "secrets",
    "token",
    "credential",
    "credentials",
    "apikey",
    "privatekey",
    "cookie",
    "authorization",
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
pub(super) fn redact(text: &str) -> String {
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

/// Each PEM private key block.
fn private_keys(text: &str, found: &mut Vec<Range<usize>>) {
    let mut from = 0;
    while let Some(offset) = text[from..].find("-----BEGIN") {
        let begin = from + offset;
        let header_end = line_end(text, begin);
        from = if text[begin..header_end].contains("PRIVATE KEY") {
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

/// The user information before the last `@` of each URL's host part.
fn url_user_info(text: &str, found: &mut Vec<Range<usize>>) {
    for (scheme_end, _) in text.match_indices("://") {
        let start = scheme_end + 3;
        let end = text[start..]
            .find(|c: char| c.is_whitespace() || "/?#\"'`<>".contains(c))
            .map_or(text.len(), |n| start + n);
        if let Some(at) = text[start..end].rfind('@').filter(|&at| at > 0) {
            found.push(start..start + at);
        }
    }
}

/// The value after each name that names a secret.
fn named_values(text: &str, found: &mut Vec<Range<usize>>) {
    let bytes = text.as_bytes();
    let mut at = 0;
    while at < bytes.len() {
        if !is_name_byte(bytes[at]) {
            at += 1;
            continue;
        }
        let start = at;
        at = run_end(bytes, at, is_name_byte);
        if let Some(value) = named_value(text, start..at) {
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
fn named_value(text: &str, name: Range<usize>) -> Option<Range<usize>> {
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
    let after_name = skip_blanks(bytes, skip_emphasis(bytes, at));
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
    let line_end = line_end(text, value_start);
    let rest = text[value_start..line_end].trim_end();
    if rest.is_empty() || is_block_indicator(rest) {
        return value_below(text, line_start(text, name.start), line_end);
    }
    if let Some(quoted) = quoted_value(text, value_start) {
        return Some(quoted);
    }
    let end = if kind == Named::Header || value_start > after_emphasis {
        enclosing
            .and_then(|quote| text[value_start..line_end].find(char::from(quote)))
            .map_or(line_end, |n| value_start + n)
    } else {
        run_end(bytes, value_start, |b| {
            !(b.is_ascii_whitespace() || b",;&)}]\"'`<>".contains(&b))
        })
    };
    let end = if end == line_end {
        continued(text, end)
    } else {
        end
    };
    Some(value_start..trim_end(text, value_start, end))
}

/// What `word`, a name with its leading dashes taken off, announces, if anything.
fn classify(word: &str, in_query: bool) -> Option<Named> {
    if CREDENTIAL_HEADERS
        .iter()
        .any(|header| word.eq_ignore_ascii_case(header))
    {
        return Some(Named::Header);
    }
    let secret = name_parts(word).iter().enumerate().any(|(i, part)| {
        SECRET_ENDINGS.iter().any(|ending| part.ends_with(ending))
            || (i > 0 && SECRET_LATER_PARTS.contains(&part.as_str()))
            || (in_query && SECRET_QUERY_NAMES.contains(&part.as_str()))
    });
    secret.then_some(Named::Secret)
}

/// The lowercase parts of `name`, split at `_`, `-`, `.` and where camelCase starts a word.
fn name_parts(name: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let mut part = String::new();
    let mut after_lower = false;
    for c in name.chars() {
        if matches!(c, '_' | '-' | '.') {
            if !part.is_empty() {
                parts.push(std::mem::take(&mut part));
            }
            after_lower = false;
            continue;
        }
        if c.is_ascii_uppercase() && after_lower {
            parts.push(std::mem::take(&mut part));
        }
        after_lower = c.is_ascii_lowercase() || c.is_ascii_digit();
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
    let bytes = text.as_bytes();
    for start in 0..bytes.len() {
        if start > 0 && bytes[start - 1].is_ascii_alphanumeric() {
            continue;
        }
        let Some(prefix) = KEY_PREFIXES
            .iter()
            .find(|prefix| bytes[start..].starts_with(prefix.as_bytes()))
        else {
            continue;
        };
        let end = run_end(bytes, start, |b| {
            b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-')
        });
        let body = &bytes[start + prefix.len()..end];
        let random = body.iter().any(u8::is_ascii_digit)
            || (body.iter().any(u8::is_ascii_uppercase) && body.iter().any(u8::is_ascii_lowercase));
        if end - start >= 16 && random {
            found.push(start..end);
        }
    }
}

/// Each JSON Web Token: three base64 parts, the first an encoded `{"`.
fn json_web_tokens(text: &str, found: &mut Vec<Range<usize>>) {
    let bytes = text.as_bytes();
    for (start, _) in text.match_indices("eyJ") {
        if start > 0 && bytes[start - 1].is_ascii_alphanumeric() {
            continue;
        }
        let end = run_end(bytes, start, |b| {
            b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.')
        });
        let token = text[start..end].trim_end_matches('.');
        if token.len() >= 32 && token.matches('.').count() >= 2 {
            found.push(start..start + token.len());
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

/// Past Markdown's `**` around a name or after its colon (`**Password:** x`).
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
    use super::*;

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
                "aws_secret_access_key = wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY",
                "aws_secret_access_key = [redacted]",
            ),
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
                "Authorization: Basic dXNlcjpwYXNz",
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
            ("url=sk-proj-abcdefghijklmnop1234", "url=[redacted]"),
            (
                "(ghp_ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789),x",
                "([redacted]),x",
            ),
            ("key AKIAIOSFODNN7EXAMPLE here", "key [redacted] here"),
            (
                "Use OPENAI_API_KEY=sk-proj-abcdefghijklmnop1234 now",
                "Use OPENAI_API_KEY=[redacted] now",
            ),
            // Bearer tokens, JSON Web Tokens, private keys and long random runs.
            ("Bearer abc123def456", "Bearer [redacted]"),
            (
                "jwt eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxIn0.dozjgNryP4J3jVmNHl0w5N_XgL0n3I9PlFUP0THsR8U.",
                "jwt [redacted].",
            ),
            (
                "a\n-----BEGIN OPENSSH PRIVATE KEY-----\nb3Blbn\n-----END OPENSSH PRIVATE KEY-----\nb",
                "a\n[redacted]\nb",
            ),
            ("-----BEGIN RSA PRIVATE KEY-----\nMIIE", "[redacted]"),
            (
                "blob a2V5LXdpdGgtbWFueS1jaGFyYWN0ZXJzLTEyMzQ1Njc4OTA= end",
                "blob [redacted] end",
            ),
            (
                "digest 9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08",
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
            "std::fs::read",
            "Meet at 12:30, then 14:00.",
            "https://host/path?page=2&sort=asc",
            "See https://example.com/a/very/long/path/that/is/not/a/key123456",
            "commit 3f2c1a9 and 0123456789abcdef0123456789abcdef01234567",
            "task 9b1deb4d-3b7d-4bad-9bdd-2b0d7b3dcb6d",
            "max_tokens: 4096",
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
        let sample = "ü \"password\": \"ä\\\"😀\nb\" --token\t'x\n Bearer \\\"key\\\"\n\
                      a:\n  password: |\n  ```\nTOKEN=a\\\n Cookie:é https://ü:ö@h/?key=\"\"\"\n\
                      -----BEGIN X PRIVATE KEY-----\neyJ.ä sk-ü ghp_ABCDEFGHIJKLMNOP1234 -u a:ü";
        for (cut, _) in sample.char_indices() {
            for part in [&sample[..cut], &sample[cut..]] {
                let redacted = redact(part);
                if part.contains("ghp_ABCDEFGHIJKLMNOP1234") {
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
}
