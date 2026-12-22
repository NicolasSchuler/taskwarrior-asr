//! References from a finding to the code it is about (`note --ref`, MCP `log_finding.refs`),
//! saved as annotations that plain Taskwarrior shows as they are:
//! `ref: PATH[:LINE[-END]][@COMMIT]`, with `PATH` relative to the repository root.
//!
//! A reference must name an existing file or folder inside the repository once symbolic links
//! and `..` are resolved, and the saved path is the resolved one, so a reference can neither
//! point out of the repository nor carry terminal escape sequences or invisible characters into
//! the annotation: text with control or invisible characters is refused before the path is
//! touched, and so is a resolved path that has any (a clean link to an unclean name).
use std::path::Path;

use super::ResolvedContext;

/// Most references one finding takes.
pub(crate) const MAX_CODE_REFS: usize = 10;

/// Why a code reference was refused. The messages quote the reference only once it is known to
/// hold no control or formatting characters.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub(crate) enum CodeRefError {
    #[error("a code reference needs a path, like `src/main.rs:42`")]
    Empty,
    #[error("a code reference cannot contain control or invisible formatting characters")]
    Unprintable,
    #[error(
        "line numbers in a code reference start at 1 and the range ends at or after its start, like `src/main.rs:40-52`"
    )]
    Lines,
    #[error("a finding takes at most {MAX_CODE_REFS} code references")]
    TooMany,
    #[error("code references need a Git repository, and this folder is not in one")]
    NoRepository,
    #[error("code reference `{0}` names nothing that exists in the repository")]
    Missing(String),
    #[error("code reference `{0}` is outside the repository")]
    Outside(String),
    #[error("code reference `{0}` names a folder, so it cannot have line numbers")]
    LinesOnFolder(String),
    #[error("code reference `{0}` is not valid UTF-8 once resolved")]
    NotUtf8(String),
}

/// The first and last line a reference names, equal for a single line.
type Lines = (u32, u32);

/// A checked reference: a path relative to the repository root and an optional line range.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CodeRef {
    /// Relative to the repository root, `/`-separated; `.` for the root itself.
    path: String,
    lines: Option<Lines>,
}

impl CodeRef {
    /// The annotation text: `ref: PATH[:LINE[-END]][@COMMIT]`.
    pub(crate) fn annotation(&self, commit: Option<&str>) -> String {
        let mut text = format!("ref: {}", self.path);
        match self.lines {
            Some((start, end)) if start == end => text.push_str(&format!(":{start}")),
            Some((start, end)) => text.push_str(&format!(":{start}-{end}")),
            None => {}
        }
        if let Some(commit) = commit {
            text.push('@');
            text.push_str(commit);
        }
        text
    }
}

/// Check `raw` (`PATH[:LINE[-END]]`) against the repository at `root`. A relative `PATH` is
/// looked up from `base` (the caller's folder), then from the repository root.
pub(crate) fn parse_code_ref(raw: &str, base: &Path, root: &Path) -> Result<CodeRef, CodeRefError> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Err(CodeRefError::Empty);
    }
    if raw.chars().any(is_unprintable) {
        return Err(CodeRefError::Unprintable);
    }
    let (path, lines) = split_lines(raw)?;
    let root = root
        .canonicalize()
        .map_err(|_| CodeRefError::NoRepository)?;
    // `join` keeps an absolute `path` as it is.
    let resolved = [base.join(path), root.join(path)]
        .iter()
        .find_map(|candidate| candidate.canonicalize().ok())
        .ok_or_else(|| CodeRefError::Missing(path.to_owned()))?;
    let relative = resolved
        .strip_prefix(&root)
        .map_err(|_| CodeRefError::Outside(path.to_owned()))?;
    if lines.is_some() && !resolved.is_file() {
        return Err(CodeRefError::LinesOnFolder(path.to_owned()));
    }
    let relative = relative
        .to_str()
        .ok_or_else(|| CodeRefError::NotUtf8(path.to_owned()))?;
    // A clean name can lead to one that is not (a link, a folder): the saved path is checked too.
    if relative.chars().any(is_unprintable) {
        return Err(CodeRefError::Unprintable);
    }
    Ok(CodeRef {
        path: if relative.is_empty() {
            ".".to_owned()
        } else {
            relative.to_owned()
        },
        lines,
    })
}

/// The `ref:` annotations for `raws`, checked against the repository of `ctx`, each with the
/// commit `HEAD` names when `with_commit` (`behavior.attach_git_context`). No references cost no
/// Git or file system work.
pub(crate) fn code_ref_annotations(
    raws: &[String],
    base: &Path,
    ctx: &ResolvedContext,
    with_commit: bool,
) -> Result<Vec<String>, CodeRefError> {
    if raws.is_empty() {
        return Ok(Vec::new());
    }
    if raws.len() > MAX_CODE_REFS {
        return Err(CodeRefError::TooMany);
    }
    let root = ctx.repo_root.as_deref().ok_or(CodeRefError::NoRepository)?;
    let refs = raws
        .iter()
        .map(|raw| parse_code_ref(raw, base, root))
        .collect::<Result<Vec<_>, _>>()?;
    let commit = with_commit.then(|| ctx.git_ref.commit()).flatten();
    Ok(refs.iter().map(|code| code.annotation(commit)).collect())
}

/// `PATH` and the line range of `PATH:LINE` or `PATH:START-END`; a suffix that is not made of
/// digits and one `-` belongs to the path.
fn split_lines(raw: &str) -> Result<(&str, Option<Lines>), CodeRefError> {
    let Some((path, suffix)) = raw.rsplit_once(':') else {
        return Ok((raw, None));
    };
    if suffix.is_empty() || !suffix.chars().all(|c| c.is_ascii_digit() || c == '-') {
        return Ok((raw, None));
    }
    let (start, end) = suffix.split_once('-').unwrap_or((suffix, suffix));
    let start: u32 = start.parse().map_err(|_| CodeRefError::Lines)?;
    let end: u32 = end.parse().map_err(|_| CodeRefError::Lines)?;
    if start == 0 || end < start {
        return Err(CodeRefError::Lines);
    }
    if path.is_empty() {
        return Err(CodeRefError::Empty);
    }
    Ok((path, Some((start, end))))
}

/// Control characters, and characters terminals draw as nothing or that reorder their
/// neighbours ([`crate::text::is_invisible`]).
fn is_unprintable(c: char) -> bool {
    c.is_control() || crate::text::is_invisible(c)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    /// A repository folder with `src/main.rs` (and `docs/`), plus a file next to it.
    fn repository() -> (TempDir, std::path::PathBuf) {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().join("repo");
        fs::create_dir_all(root.join("src")).unwrap();
        fs::create_dir_all(root.join("docs")).unwrap();
        fs::write(root.join("src/main.rs"), "fn main() {}\n").unwrap();
        fs::write(tmp.path().join("secret.txt"), "outside\n").unwrap();
        (tmp, root)
    }

    #[test]
    fn paths_resolve_from_the_folder_then_the_root_and_keep_their_lines() {
        let (_tmp, root) = repository();
        let src = root.join("src");
        let cases = [
            ("src/main.rs:42", &root, "ref: src/main.rs:42@abc1234"),
            ("main.rs:40-52", &src, "ref: src/main.rs:40-52@abc1234"),
            ("src/main.rs", &src, "ref: src/main.rs@abc1234"),
            ("../docs", &src, "ref: docs@abc1234"),
            (
                "./src/../src/main.rs:7-7",
                &root,
                "ref: src/main.rs:7@abc1234",
            ),
            (".", &root, "ref: .@abc1234"),
        ];
        for (raw, base, expected) in cases {
            let code = parse_code_ref(raw, base, &root).unwrap();
            assert_eq!(code.annotation(Some("abc1234")), expected, "{raw}");
        }
        let absolute = root.join("src/main.rs");
        let code = parse_code_ref(&format!("{}:3", absolute.display()), &root, &root).unwrap();
        assert_eq!(code.annotation(None), "ref: src/main.rs:3");
    }

    #[test]
    fn references_out_of_the_repository_or_with_hidden_characters_are_refused() {
        let (tmp, root) = repository();
        std::os::unix::fs::symlink(tmp.path().join("secret.txt"), root.join("link")).unwrap();
        let outside = tmp.path().join("secret.txt").display().to_string();
        let cases = [
            ("", CodeRefError::Empty),
            (":12", CodeRefError::Empty),
            (
                "../secret.txt",
                CodeRefError::Outside("../secret.txt".into()),
            ),
            (outside.as_str(), CodeRefError::Outside(outside.clone())),
            ("link", CodeRefError::Outside("link".into())),
            ("src/gone.rs", CodeRefError::Missing("src/gone.rs".into())),
            ("src/main.rs:0", CodeRefError::Lines),
            ("src/main.rs:9-3", CodeRefError::Lines),
            ("src/main.rs:-3", CodeRefError::Lines),
            ("src/main.rs:99999999999", CodeRefError::Lines),
            ("docs:4", CodeRefError::LinesOnFolder("docs".into())),
            (
                "src/main.rs\u{1b}]8;;https://x\u{7}",
                CodeRefError::Unprintable,
            ),
            ("src/main.rs\n:3", CodeRefError::Unprintable),
            ("src/\u{202e}sr.niam", CodeRefError::Unprintable),
            ("src/main\u{200b}.rs", CodeRefError::Unprintable),
        ];
        for (raw, expected) in cases {
            assert_eq!(parse_code_ref(raw, &root, &root), Err(expected), "{raw:?}");
        }
    }

    /// A clean name that resolves to a name with hidden characters is refused too: the saved
    /// path is the resolved one.
    #[test]
    fn a_clean_link_to_a_name_with_hidden_characters_is_refused() {
        let (_tmp, root) = repository();
        let docs = root.join("docs");
        for (link, target) in [
            ("notes", "odd\u{202e}dm.txt"),
            ("lines", "two\nlines.md"),
            ("folder", "escape\u{1b}[2J"),
        ] {
            let target = docs.join(target);
            if link == "folder" {
                fs::create_dir_all(&target).unwrap();
            } else {
                fs::write(&target, "inside\n").unwrap();
            }
            std::os::unix::fs::symlink(&target, root.join(link)).unwrap();
            assert_eq!(
                parse_code_ref(link, &root, &root),
                Err(CodeRefError::Unprintable),
                "{link}"
            );
        }
    }

    #[test]
    fn annotations_need_a_repository_and_at_most_ten_references() {
        let (_tmp, root) = repository();
        let mut ctx = ResolvedContext {
            project: Some("demo".into()),
            repo_root: None,
            repo_name: None,
            repo_default_project: None,
            repo_project_unresolved: false,
            git_ref: super::super::GitRef::known("main@abc1234"),
            default_tags: Vec::new(),
            vocabulary: Vec::new(),
            finding_tag: "finding".into(),
            sync_markdown: None,
            sync_markdown_unapproved: false,
            meetings_dir: None,
            instructions: None,
            language: None,
            source: super::super::ContextSource::GitRepo,
            config_warning: None,
        };
        assert_eq!(code_ref_annotations(&[], &root, &ctx, true), Ok(Vec::new()));
        let one = ["src/main.rs:1".to_owned()];
        assert_eq!(
            code_ref_annotations(&one, &root, &ctx, true),
            Err(CodeRefError::NoRepository)
        );
        ctx.repo_root = Some(root.clone());
        assert_eq!(
            code_ref_annotations(&one, &root, &ctx, true),
            Ok(vec!["ref: src/main.rs:1@abc1234".to_owned()])
        );
        assert_eq!(
            code_ref_annotations(&one, &root, &ctx, false),
            Ok(vec!["ref: src/main.rs:1".to_owned()])
        );
        let eleven = vec!["src/main.rs".to_owned(); MAX_CODE_REFS + 1];
        assert_eq!(
            code_ref_annotations(&eleven, &root, &ctx, true),
            Err(CodeRefError::TooMany)
        );
    }
}
