//! Issue links that [bugwarrior](https://github.com/GothenburgBitFactory/bugwarrior) stores on
//! the tasks it imports, as user-defined attributes: `githuburl`, `gitlaburl`, `bitbucketurl`,
//! `jiraid`/`jiraurl` and `linearidentifier`/`linearurl`. taskvoice only reads them and passes
//! them on; a URL is kept only when it is a plain `http(s)` address.

use serde::{Deserialize, Deserializer, Serialize};

use super::TwTask;

/// A text attribute, or a number written as text. Anything else (a user-defined attribute of
/// the same name with another type) is read as absent rather than failing the whole export.
pub(super) fn lenient_text<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<String>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Value {
        Text(String),
        Number(serde_json::Number),
        Other(serde::de::IgnoredAny),
    }
    Ok(match Option::<Value>::deserialize(deserializer)? {
        Some(Value::Text(text)) => Some(text),
        Some(Value::Number(n)) => Some(n.to_string()),
        Some(Value::Other(_)) | None => None,
    })
}

/// An issue a task is linked to: the tracker (`GitHub`), the issue as the tracker names it
/// (`owner/repo#12`, `PROJ-7`) when known, and its address when it is a safe `http(s)` URL.
/// At least one of `id` and `url` is set.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IssueLink {
    pub tracker: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
}

impl IssueLink {
    /// The short form for a row: the issue's name, or the tracker's.
    pub fn label(&self) -> &str {
        self.id.as_deref().unwrap_or(&self.tracker)
    }
}

/// The longest URL and issue name passed on.
const MAX_URL: usize = 2048;
const MAX_ID: usize = 100;

/// `raw` when it is a plain `http://` or `https://` address with a host: no spaces, control
/// characters, quotes or angle brackets, and at most [`MAX_URL`] bytes.
fn safe_url(raw: &str) -> Option<String> {
    let url = raw.trim();
    let rest = strip_prefix_ignore_case(url, "https://")
        .or_else(|| strip_prefix_ignore_case(url, "http://"))?;
    let host_present = rest
        .split(['/', '?', '#'])
        .next()
        .is_some_and(|h| !h.is_empty());
    let clean = !url
        .chars()
        .any(|c| c.is_whitespace() || c.is_control() || matches!(c, '"' | '<' | '>' | '`' | '\\'));
    (host_present && clean && url.len() <= MAX_URL).then(|| url.to_owned())
}

fn strip_prefix_ignore_case<'a>(text: &'a str, prefix: &str) -> Option<&'a str> {
    let head = text.get(..prefix.len())?;
    head.eq_ignore_ascii_case(prefix)
        .then(|| &text[prefix.len()..])
}

/// An issue name without control characters, at most [`MAX_ID`] characters; `None` if empty.
fn safe_id(raw: &str) -> Option<String> {
    let id: String = raw
        .trim()
        .chars()
        .filter(|c| !c.is_control())
        .take(MAX_ID)
        .collect();
    (!id.is_empty()).then_some(id)
}

/// `owner/repo#12` (`!12` for a GitLab merge request) from an issue or pull request address
/// on a code host: the path up to the marker segment names the repository.
fn code_host_id(url: &str) -> Option<String> {
    let path = url.split_once("://")?.1.split_once('/')?.1;
    let path = path.split(['?', '#']).next()?;
    let segments: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    let marker = segments.iter().position(|s| {
        matches!(
            *s,
            "issues" | "pull" | "pulls" | "pull-requests" | "merge_requests"
        )
    })?;
    let number = segments.get(marker + 1)?;
    if !number.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    // GitLab puts a `-` segment before `issues`.
    let repo: Vec<&str> = segments[..marker]
        .iter()
        .copied()
        .filter(|s| *s != "-")
        .collect();
    if repo.is_empty() {
        return None;
    }
    let sign = if segments[marker] == "merge_requests" {
        '!'
    } else {
        '#'
    };
    safe_id(&format!("{}{sign}{number}", repo.join("/")))
}

impl TwTask {
    /// Whether any of the bugwarrior attributes is present, readable or not.
    pub fn has_issue_fields(&self) -> bool {
        [
            &self.githuburl,
            &self.gitlaburl,
            &self.bitbucketurl,
            &self.jiraid,
            &self.jiraurl,
            &self.linearidentifier,
            &self.linearurl,
        ]
        .iter()
        .any(|field| field.is_some())
    }

    /// The issues bugwarrior linked this task to, in a fixed order: GitHub, GitLab, Bitbucket,
    /// Jira, Linear. A link whose URL is not a safe address keeps only its issue name, and is
    /// left out when it has none.
    pub fn issue_links(&self) -> Vec<IssueLink> {
        let code_host = |tracker: &str, url: &Option<String>| {
            let url = url.as_deref().and_then(safe_url)?;
            Some(IssueLink {
                tracker: tracker.into(),
                id: code_host_id(&url),
                url: Some(url),
            })
        };
        let named = |tracker: &str, id: &Option<String>, url: &Option<String>| {
            let id = id.as_deref().and_then(safe_id);
            let url = url.as_deref().and_then(safe_url);
            (id.is_some() || url.is_some()).then(|| IssueLink {
                tracker: tracker.into(),
                id,
                url,
            })
        };
        [
            code_host("GitHub", &self.githuburl),
            code_host("GitLab", &self.gitlaburl),
            code_host("Bitbucket", &self.bitbucketurl),
            named("Jira", &self.jiraid, &self.jiraurl),
            named("Linear", &self.linearidentifier, &self.linearurl),
        ]
        .into_iter()
        .flatten()
        .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn task(json: serde_json::Value) -> TwTask {
        let mut base = serde_json::json!({
            "uuid": "u", "description": "Fix the tokenizer", "status": "pending"
        });
        base.as_object_mut()
            .unwrap()
            .extend(json.as_object().unwrap().clone());
        serde_json::from_value(base).unwrap()
    }

    #[test]
    fn bugwarrior_attributes_become_links_with_the_issue_name() {
        let t = task(serde_json::json!({
            "githuburl": "https://github.com/acme/tokenizer/issues/12",
            "gitlaburl": "https://gitlab.com/group/sub/repo/-/merge_requests/7",
            "bitbucketurl": "https://bitbucket.org/acme/site/pull-requests/3?x=1",
            "jiraid": "PROJ-7",
            "jiraurl": "https://acme.atlassian.net/browse/PROJ-7",
            "linearidentifier": "ENG-42",
        }));
        let links: Vec<(String, Option<String>, Option<String>)> = t
            .issue_links()
            .into_iter()
            .map(|l| (l.tracker, l.id, l.url))
            .collect();
        let s = |v: &str| Some(v.to_owned());
        assert_eq!(
            links,
            [
                (
                    "GitHub".into(),
                    s("acme/tokenizer#12"),
                    s("https://github.com/acme/tokenizer/issues/12")
                ),
                (
                    "GitLab".into(),
                    s("group/sub/repo!7"),
                    s("https://gitlab.com/group/sub/repo/-/merge_requests/7")
                ),
                (
                    "Bitbucket".into(),
                    s("acme/site#3"),
                    s("https://bitbucket.org/acme/site/pull-requests/3?x=1")
                ),
                (
                    "Jira".into(),
                    s("PROJ-7"),
                    s("https://acme.atlassian.net/browse/PROJ-7")
                ),
                ("Linear".into(), s("ENG-42"), None),
            ]
        );
        assert!(t.has_issue_fields());
        assert!(task(serde_json::json!({})).issue_links().is_empty());
        assert!(!task(serde_json::json!({})).has_issue_fields());
    }

    #[test]
    fn only_plain_http_addresses_are_passed_on() {
        for unsafe_url in [
            "javascript:alert(1)",
            "file:///etc/passwd",
            "https://",
            "https:// evil.example/x",
            "https://example.com/\x1b]8;;x\x07",
            "https://example.com/\"onclick",
            "ftp://example.com/issue/1",
        ] {
            let t = task(serde_json::json!({ "githuburl": unsafe_url, "jiraurl": unsafe_url }));
            assert!(t.issue_links().is_empty(), "{unsafe_url:?}");
            assert!(t.has_issue_fields(), "the attribute is still noticed");
        }
        let long = format!("https://example.com/{}", "a".repeat(MAX_URL));
        assert!(
            task(serde_json::json!({ "githuburl": long }))
                .issue_links()
                .is_empty()
        );
        // A Jira issue with an unsafe address keeps its name, without control characters.
        let t = task(serde_json::json!({ "jiraid": "PROJ-\x1b[31m7", "jiraurl": "javascript:x" }));
        let links = t.issue_links();
        assert_eq!(links.len(), 1);
        assert_eq!(links[0].id.as_deref(), Some("PROJ-[31m7"));
        assert_eq!(links[0].url, None);
        // Upper-case schemes are addresses too; a URL that is not an issue has no name.
        let t = task(serde_json::json!({ "githuburl": "HTTPS://github.com/acme" }));
        assert_eq!(t.issue_links()[0].label(), "GitHub");
    }

    /// A user-defined attribute of the same name with another type never breaks reading tasks.
    #[test]
    fn attributes_of_another_type_are_read_leniently() {
        let t =
            task(serde_json::json!({ "jiraid": 7, "linearidentifier": ["x"], "githuburl": null }));
        let links = t.issue_links();
        assert_eq!(links.len(), 1);
        assert_eq!(links[0].id.as_deref(), Some("7"));
    }
}
