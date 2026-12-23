//! `taskvoice install skill [--apply] [--to DESTINATION | --dir DIR]`: print or install the
//! embedded cross-agent coding skill (`skills/taskvoice/SKILL.md`).
//!
//! Without `--apply`, stdout is the raw `SKILL.md` document so callers can inspect or pipe it
//! cleanly. With `--apply`, it writes `<target>/taskvoice/SKILL.md` atomically, following
//! symlinks through [`crate::state::resolve_link`], skipping writes when the file already
//! matches, and backing up modified files next to the target as `SKILL.md.taskvoice.bak`.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, bail};
use clap::ValueEnum;

use super::IntegrationPaths;
use super::agents::backup_path;
use crate::config::display_path;
use crate::state::{resolve_link, write_file_atomic_preserving_mode, write_private_file_atomic};

/// The canonical reusable coding-agent skill embedded in the binary.
pub(crate) const SKILL_MD: &str = include_str!("../../skills/taskvoice/SKILL.md");

/// Relative path appended to a skills directory.
const SKILL_REL_PATH: &str = "taskvoice/SKILL.md";

/// Where `taskvoice install skill --apply` writes `taskvoice/SKILL.md`. The variant
/// documentation is the `--help` text of each value.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum SkillDestination {
    /// Cross-agent standard: ~/.agents/skills/taskvoice/SKILL.md (default).
    Agents,
    /// Current working directory: .agents/skills/taskvoice/SKILL.md.
    Project,
    /// Claude Code: ~/.claude/skills/taskvoice/SKILL.md.
    Claude,
    /// OpenAI Codex: $CODEX_HOME/skills/taskvoice/SKILL.md or ~/.codex/skills/taskvoice/SKILL.md.
    Codex,
    /// Gemini CLI: ~/.gemini/skills/taskvoice/SKILL.md.
    Gemini,
    /// Antigravity CLI: ~/.gemini/config/skills/taskvoice/SKILL.md.
    Agy,
    /// Cursor: ~/.cursor/skills/taskvoice/SKILL.md.
    Cursor,
    /// VS Code and GitHub Copilot: $COPILOT_HOME/skills/taskvoice/SKILL.md or
    /// ~/.copilot/skills/taskvoice/SKILL.md.
    Vscode,
}

impl SkillDestination {
    /// Resolve the destination `SKILL.md` file path.
    fn resolve_path(self, paths: &IntegrationPaths, cwd: &Path) -> anyhow::Result<PathBuf> {
        let home = || {
            paths
                .home
                .as_ref()
                .context("no home folder to install the skill into")
        };
        let skills_dir = match self {
            Self::Agents => home()?.join(".agents/skills"),
            Self::Project => cwd.join(".agents/skills"),
            Self::Claude => home()?.join(".claude/skills"),
            Self::Codex => paths
                .codex_home
                .clone()
                .or_else(|| paths.home.as_ref().map(|h| h.join(".codex")))
                .context("no home folder to install the skill into")?
                .join("skills"),
            Self::Gemini => home()?.join(".gemini/skills"),
            Self::Agy => home()?.join(".gemini/config/skills"),
            Self::Cursor => home()?.join(".cursor/skills"),
            Self::Vscode => paths
                .copilot_home
                .clone()
                .or_else(|| paths.home.as_ref().map(|h| h.join(".copilot")))
                .context("no home folder to install the skill into")?
                .join("skills"),
        };
        Ok(skills_dir.join(SKILL_REL_PATH))
    }
}

/// Print or install the embedded coding-agent skill.
pub(crate) fn install(
    apply: bool,
    destination: Option<SkillDestination>,
    dir: Option<&Path>,
    paths: &IntegrationPaths,
    cwd: &Path,
) -> anyhow::Result<String> {
    if !apply {
        return Ok(SKILL_MD.to_string());
    }
    let path = match dir {
        Some(dir) => {
            if dir.as_os_str().is_empty() {
                bail!("`--dir` must not be empty");
            }
            let base = if dir.is_absolute() {
                dir.to_path_buf()
            } else {
                cwd.join(dir)
            };
            base.join(SKILL_REL_PATH)
        }
        None => destination
            .unwrap_or(SkillDestination::Agents)
            .resolve_path(paths, cwd)?,
    };
    write_skill_file(&path)
}

/// Write [`SKILL_MD`] to `path` atomically, preserving symlinks and backing up changed content.
fn write_skill_file(path: &Path) -> anyhow::Result<String> {
    let target =
        resolve_link(path).with_context(|| format!("could not write {}", display_path(path)))?;
    let existing = match fs::read(&target) {
        Ok(bytes) => Some(bytes),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
        Err(err) => {
            return Err(anyhow::Error::from(err).context(format!(
                "could not read {}; nothing changed",
                display_path(path)
            )));
        }
    };
    if existing.as_deref() == Some(SKILL_MD.as_bytes()) {
        return Ok(format!(
            "✓ Skill is already up to date in {}; nothing changed.\n",
            display_path(path)
        ));
    }
    let mut backup_note = String::new();
    if let Some(previous) = existing {
        let backup = backup_path(&target);
        // Owner-only from the start: an existing custom skill might hold private notes.
        write_private_file_atomic(&backup, &previous, true).with_context(|| {
            format!("could not back up {}; nothing changed", display_path(path))
        })?;
        backup_note = format!(" (the previous version is in {})", display_path(&backup));
    }
    if let Some(parent) = target.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent)
            .with_context(|| format!("could not create {}", display_path(parent)))?;
    }
    write_file_atomic_preserving_mode(&target, SKILL_MD.as_bytes(), false)
        .with_context(|| format!("could not write {}", display_path(path)))?;
    Ok(format!(
        "✓ Installed taskvoice skill to {}{backup_note}.\n",
        display_path(path)
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn paths(root: &Path) -> IntegrationPaths {
        IntegrationPaths {
            home: Some(root.join("home")),
            app_config: None,
            xdg_config: None,
            codex_home: None,
            copilot_home: None,
            kitty_conf: None,
        }
    }

    #[test]
    fn embedded_skill_has_valid_frontmatter_key_guidance_and_plugin_parity() {
        assert!(
            SKILL_MD.starts_with("---\nname: taskvoice\ndescription: "),
            "{SKILL_MD}"
        );
        assert!(SKILL_MD.ends_with('\n'));
        // Verify key MCP tools and CLI commands appear in the embedded skill.
        for needle in [
            "get_project_context",
            "search_findings",
            "list_todos",
            "list_projects_summary",
            "add_todo",
            "log_finding",
            "update_todo",
            "complete_todo",
            "start_todo",
            "stop_todo",
            "snooze_todo",
            "list_meetings",
            "get_meeting",
            "include_transcript",
            "undo_available",
            "taskvoice context",
            "taskvoice today --plain",
            "taskvoice findings",
            "taskvoice note",
            "taskvoice add",
            "taskvoice done",
            "taskvoice pause",
            "taskvoice resume",
            "taskvoice meeting list",
            "taskvoice meeting show latest",
            "taskvoice undo --dry-run",
        ] {
            assert!(
                SKILL_MD.contains(needle),
                "embedded SKILL.md is missing `{needle}`"
            );
        }
        let plugin_skill = include_str!("../../plugins/taskvoice/skills/taskvoice/SKILL.md");
        assert_eq!(
            SKILL_MD, plugin_skill,
            "plugins/taskvoice/skills/taskvoice/SKILL.md must stay byte-identical to skills/taskvoice/SKILL.md"
        );
    }

    #[test]
    fn print_mode_outputs_raw_skill_without_writing_anything() {
        let tmp = tempfile::TempDir::new().unwrap();
        let p = paths(tmp.path());
        let cwd = tmp.path().join("repo");
        fs::create_dir_all(&cwd).unwrap();

        let printed = install(false, None, None, &p, &cwd).unwrap();
        assert_eq!(printed, SKILL_MD);
        assert!(!tmp.path().join("home").exists());
        assert!(!cwd.join(".agents").exists());
    }

    #[test]
    fn apply_writes_to_every_destination_and_respects_env_homes() {
        let tmp = tempfile::TempDir::new().unwrap();
        let cwd = tmp.path().join("repo");
        fs::create_dir_all(&cwd).unwrap();
        let base_paths = paths(tmp.path());
        let home = base_paths.home.clone().unwrap();

        let cases = [
            (
                None,
                home.join(".agents/skills/taskvoice/SKILL.md"),
                base_paths.clone(),
            ),
            (
                Some(SkillDestination::Agents),
                home.join(".agents/skills/taskvoice/SKILL.md"),
                base_paths.clone(),
            ),
            (
                Some(SkillDestination::Project),
                cwd.join(".agents/skills/taskvoice/SKILL.md"),
                base_paths.clone(),
            ),
            (
                Some(SkillDestination::Claude),
                home.join(".claude/skills/taskvoice/SKILL.md"),
                base_paths.clone(),
            ),
            (
                Some(SkillDestination::Codex),
                home.join(".codex/skills/taskvoice/SKILL.md"),
                base_paths.clone(),
            ),
            (
                Some(SkillDestination::Codex),
                tmp.path().join("custom-codex/skills/taskvoice/SKILL.md"),
                IntegrationPaths {
                    codex_home: Some(tmp.path().join("custom-codex")),
                    ..base_paths.clone()
                },
            ),
            (
                Some(SkillDestination::Gemini),
                home.join(".gemini/skills/taskvoice/SKILL.md"),
                base_paths.clone(),
            ),
            (
                Some(SkillDestination::Agy),
                home.join(".gemini/config/skills/taskvoice/SKILL.md"),
                base_paths.clone(),
            ),
            (
                Some(SkillDestination::Cursor),
                home.join(".cursor/skills/taskvoice/SKILL.md"),
                base_paths.clone(),
            ),
            (
                Some(SkillDestination::Vscode),
                home.join(".copilot/skills/taskvoice/SKILL.md"),
                base_paths.clone(),
            ),
            (
                Some(SkillDestination::Vscode),
                tmp.path().join("custom-copilot/skills/taskvoice/SKILL.md"),
                IntegrationPaths {
                    copilot_home: Some(tmp.path().join("custom-copilot")),
                    ..base_paths.clone()
                },
            ),
        ];

        for (dest, expected, p) in cases {
            let _ = fs::remove_file(&expected);
            let msg = install(true, dest, None, &p, &cwd).unwrap();
            assert!(
                msg.starts_with("✓ Installed taskvoice skill to "),
                "{dest:?}: {msg}"
            );
            assert_eq!(fs::read_to_string(&expected).unwrap(), SKILL_MD, "{dest:?}");
            assert!(!backup_path(&expected).exists(), "{dest:?}");
        }

        // Custom `--dir` (both absolute and relative).
        let abs_dir = tmp.path().join("custom-skills");
        let msg = install(true, None, Some(&abs_dir), &base_paths, &cwd).unwrap();
        assert!(msg.starts_with("✓ Installed taskvoice skill to "), "{msg}");
        assert_eq!(
            fs::read_to_string(abs_dir.join("taskvoice/SKILL.md")).unwrap(),
            SKILL_MD
        );

        let rel_msg = install(
            true,
            None,
            Some(Path::new("local-skills")),
            &base_paths,
            &cwd,
        )
        .unwrap();
        assert!(
            rel_msg.starts_with("✓ Installed taskvoice skill to "),
            "{rel_msg}"
        );
        assert_eq!(
            fs::read_to_string(cwd.join("local-skills/taskvoice/SKILL.md")).unwrap(),
            SKILL_MD
        );

        assert!(install(true, None, Some(Path::new("")), &base_paths, &cwd).is_err());
    }

    #[test]
    fn apply_is_idempotent_and_backs_up_modified_files() {
        let tmp = tempfile::TempDir::new().unwrap();
        let p = paths(tmp.path());
        let cwd = tmp.path().join("repo");
        fs::create_dir_all(&cwd).unwrap();
        let dest = p
            .home
            .clone()
            .unwrap()
            .join(".agents/skills/taskvoice/SKILL.md");

        // Fresh install creates no backup.
        let first = install(true, None, None, &p, &cwd).unwrap();
        assert!(
            first.starts_with("✓ Installed taskvoice skill to "),
            "{first}"
        );
        assert!(!first.contains("previous version"), "{first}");
        assert!(!backup_path(&dest).exists());

        // Repeating leaves the file untouched and creates no backup.
        let second = install(true, None, None, &p, &cwd).unwrap();
        assert!(second.contains("already up to date"), "{second}");
        assert!(second.contains("nothing changed"), "{second}");
        assert!(!backup_path(&dest).exists());

        // Overwriting a modified file preserves its mode and saves a private backup.
        let previous = "# custom skill\n";
        fs::write(&dest, previous).unwrap();
        fs::set_permissions(&dest, fs::Permissions::from_mode(0o640)).unwrap();

        let updated = install(true, None, None, &p, &cwd).unwrap();
        assert!(
            updated.starts_with("✓ Installed taskvoice skill to "),
            "{updated}"
        );
        assert!(updated.contains("the previous version is in "), "{updated}");
        assert_eq!(fs::read_to_string(&dest).unwrap(), SKILL_MD);
        assert_eq!(
            fs::metadata(&dest).unwrap().permissions().mode() & 0o777,
            0o640
        );
        let backup = backup_path(&dest);
        assert_eq!(fs::read_to_string(&backup).unwrap(), previous);
        assert_eq!(
            fs::metadata(&backup).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    #[test]
    fn apply_follows_symlinks_and_refuses_broken_link_targets() {
        let tmp = tempfile::TempDir::new().unwrap();
        let p = paths(tmp.path());
        let cwd = tmp.path().join("repo");
        fs::create_dir_all(&cwd).unwrap();

        let dotfiles = tmp.path().join("dotfiles/taskvoice-skill.md");
        fs::create_dir_all(dotfiles.parent().unwrap()).unwrap();
        fs::write(&dotfiles, "old dotfiles skill\n").unwrap();

        let link = p
            .home
            .clone()
            .unwrap()
            .join(".claude/skills/taskvoice/SKILL.md");
        fs::create_dir_all(link.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(&dotfiles, &link).unwrap();

        let msg = install(true, Some(SkillDestination::Claude), None, &p, &cwd).unwrap();
        assert!(msg.starts_with("✓ Installed taskvoice skill to "), "{msg}");
        assert!(
            fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink(),
            "symlink must stay a symlink"
        );
        assert_eq!(fs::read_to_string(&dotfiles).unwrap(), SKILL_MD);
        assert_eq!(
            fs::read_to_string(backup_path(&dotfiles)).unwrap(),
            "old dotfiles skill\n"
        );

        // A symlink pointing into a missing folder fails without creating it or replacing the link.
        let broken_link = p
            .home
            .clone()
            .unwrap()
            .join(".gemini/skills/taskvoice/SKILL.md");
        fs::create_dir_all(broken_link.parent().unwrap()).unwrap();
        let missing_target = tmp.path().join("unmounted-drive/SKILL.md");
        std::os::unix::fs::symlink(&missing_target, &broken_link).unwrap();

        assert!(install(true, Some(SkillDestination::Gemini), None, &p, &cwd).is_err());
        assert!(
            fs::symlink_metadata(&broken_link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert!(!missing_target.exists());
    }
}
