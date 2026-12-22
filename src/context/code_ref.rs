//! References from a finding to the code it is about (`note --ref`, MCP `log_finding.refs`),
//! saved as annotations that plain Taskwarrior shows as they are:
//! `ref: PATH[:LINE[-END]][@COMMIT]`, with `PATH` relative to the repository root.
//!
//! A reference must name an existing file or folder inside the repository once symbolic links
//! and `..` are resolved, and the saved path is the resolved one, so a reference can neither
//! point out of the repository nor carry terminal escape sequences or invisible characters into
//! the annotation: text with control or invisible characters is refused before the path is
//! touched, and so is a resolved path that has any (a clean link to an unclean name).
//!
//! A refusal never tells whether something exists outside the repository: a path that leaves
//! it by its name (absolute, or through `..`) is refused before the file system is touched, and
//! the path is then followed one name at a time from the repository root, where a link leading
//! out is refused the same way whether or not its target exists.
use std::collections::VecDeque;
use std::ffi::OsString;
use std::fs;
use std::path::{Component, Path, PathBuf};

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
/// looked up from `base` (the caller's folder), then from the repository root; an absolute one
/// must name a place in the repository as it is written.
pub(crate) fn parse_code_ref(raw: &str, base: &Path, root: &Path) -> Result<CodeRef, CodeRefError> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Err(CodeRefError::Empty);
    }
    if raw.chars().any(is_unprintable) {
        return Err(CodeRefError::Unprintable);
    }
    let (path, lines) = split_lines(raw)?;
    let given_root = root;
    let root = root
        .canonicalize()
        .map_err(|_| CodeRefError::NoRepository)?;
    let path_ref = Path::new(path);
    let starts: Vec<Vec<Step>> = if path_ref.is_absolute() {
        vec![Vec::new()]
    } else {
        // The caller's folder, when it is in the repository, then the repository root.
        let from_base = base
            .canonicalize()
            .ok()
            .and_then(|base| base.strip_prefix(&root).ok().map(steps_of));
        from_base.into_iter().chain([Vec::new()]).collect()
    };
    let mut missing = false;
    let mut found = None;
    for start in starts {
        // Decided by the name alone, before anything is looked up.
        let inside = if path_ref.is_absolute() {
            [given_root, root.as_path()]
                .iter()
                .find_map(|prefix| lexical(path_ref).strip_prefix(prefix).ok().map(steps_of))
        } else {
            within(start, path_ref)
        };
        let Some(steps) = inside else { continue };
        match follow(&root, steps) {
            Ok(resolved) => {
                found = Some(resolved);
                break;
            }
            Err(Walk::Missing) => missing = true,
            Err(Walk::Outside) => {}
        }
    }
    let resolved = found.ok_or_else(|| {
        if missing {
            CodeRefError::Missing(path.to_owned())
        } else {
            CodeRefError::Outside(path.to_owned())
        }
    })?;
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

/// One step of a path below the repository root: into a folder or file, or up to the parent.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Step {
    Name(OsString),
    Up,
}

/// Why a path could not be followed inside the repository.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Walk {
    /// It leaves the repository, by name or through a link.
    Outside,
    /// Something on the way does not exist (or is a loop of links).
    Missing,
}

/// Most links followed for one reference, as for the operating system's own limit.
const MAX_LINKS: usize = 40;

/// The steps of `relative` (a path below the root, without `..`).
fn steps_of(relative: &Path) -> Vec<Step> {
    relative
        .components()
        .filter_map(|component| match component {
            Component::Normal(name) => Some(Step::Name(name.to_owned())),
            _ => None,
        })
        .collect()
}

/// `path` with `.` and `..` worked out from the names alone (`..` at the top stays there).
fn lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            other => out.push(other),
        }
    }
    out
}

/// `start` (steps below the root) followed by the relative `path`, by name alone; `None` when a
/// `..` would leave the repository.
fn within(mut start: Vec<Step>, path: &Path) -> Option<Vec<Step>> {
    for component in path.components() {
        match component {
            Component::Normal(name) => start.push(Step::Name(name.to_owned())),
            Component::ParentDir => {
                start.pop()?;
            }
            Component::CurDir => {}
            Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    Some(start)
}

/// Follow `steps` from `root` (canonical) one name at a time, resolving links as they come: a
/// link whose target leaves the repository, by a `..` past the root or by an absolute path that
/// does not resolve into it, is refused the same way whether or not the target exists. Returns
/// the path with every link resolved.
fn follow(root: &Path, steps: Vec<Step>) -> Result<PathBuf, Walk> {
    let mut current = root.to_path_buf();
    let mut pending: VecDeque<Step> = steps.into();
    let mut links = 0;
    while let Some(step) = pending.pop_front() {
        let name = match step {
            Step::Up if current == root => return Err(Walk::Outside),
            Step::Up => {
                current.pop();
                continue;
            }
            Step::Name(name) => name,
        };
        let next = current.join(&name);
        let meta = fs::symlink_metadata(&next).map_err(|_| Walk::Missing)?;
        if !meta.file_type().is_symlink() {
            current = next;
            continue;
        }
        links += 1;
        if links > MAX_LINKS {
            return Err(Walk::Missing);
        }
        let target = fs::read_link(&next).map_err(|_| Walk::Missing)?;
        let target_steps = if target.is_absolute() {
            let target = lexical(&target);
            match target.strip_prefix(root) {
                Ok(below) => {
                    current = root.to_path_buf();
                    steps_of(below)
                }
                // Another name for a place in the repository (through a link to one of its
                // folders, or `/var` for `/private/var`): followed only when it exists and
                // resolves into the repository; anything else is outside, whether or not it
                // exists.
                Err(_) => match target.canonicalize() {
                    Ok(resolved) if resolved.starts_with(root) => {
                        current = resolved;
                        Vec::new()
                    }
                    _ => return Err(Walk::Outside),
                },
            }
        } else {
            target
                .components()
                .filter_map(|component| match component {
                    Component::Normal(name) => Some(Step::Name(name.to_owned())),
                    Component::ParentDir => Some(Step::Up),
                    _ => None,
                })
                .collect()
        };
        for step in target_steps.into_iter().rev() {
            pending.push_front(step);
        }
    }
    Ok(current)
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

    /// Nothing outside the repository decides the answer: an existing and a missing target
    /// outside get the same refusal, by an absolute path, a `..` or a link, and links that stay
    /// inside are followed (also several, and relative ones through `..`).
    #[test]
    fn a_reference_out_of_the_repository_is_refused_whether_or_not_it_exists() {
        let (tmp, root) = repository();
        let outside = tmp.path().join("secret.txt");
        let absent = tmp.path().join("absent.txt");
        let link = |name: &str, target: &Path| {
            std::os::unix::fs::symlink(target, root.join(name)).unwrap();
        };
        link("there", &outside);
        link("nowhere", &absent);
        link("up", Path::new("../secret.txt"));
        link("upmissing", Path::new("../absent.txt"));
        link("deep", Path::new("src/../../secret.txt"));
        link("code", Path::new("src"));
        link("main", Path::new("code/main.rs"));
        link("absolute", &root.canonicalize().unwrap().join("docs"));
        link("loop", Path::new("loop"));
        let src = root.join("src");
        for (raw, base) in [
            (outside.display().to_string(), &root),
            (absent.display().to_string(), &root),
            (format!("{}/../secret.txt", root.display()), &root),
            (format!("{}/../absent.txt", root.display()), &root),
            ("../secret.txt".into(), &root),
            ("../absent.txt".into(), &root),
            ("../../absent.txt".into(), &src),
            ("there".into(), &root),
            ("nowhere".into(), &root),
            ("up".into(), &root),
            ("upmissing".into(), &root),
            ("deep".into(), &root),
            ("code/../../absent.txt".into(), &root),
        ] {
            assert_eq!(
                parse_code_ref(&raw, base, &root),
                Err(CodeRefError::Outside(raw.clone())),
                "{raw}"
            );
        }
        for (raw, expected) in [
            ("main:2", "ref: src/main.rs:2"),
            ("code/main.rs", "ref: src/main.rs"),
            ("absolute", "ref: docs"),
            ("code/../docs", "ref: docs"),
        ] {
            assert_eq!(
                parse_code_ref(raw, &root, &root).map(|code| code.annotation(None)),
                Ok(expected.to_owned()),
                "{raw}"
            );
        }
        assert_eq!(
            parse_code_ref("loop", &root, &root),
            Err(CodeRefError::Missing("loop".into()))
        );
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
