//! Where Taskwarrior looks for hook scripts, and which scripts are there. taskvoice never runs a
//! hook itself: Taskwarrior runs them for every change taskvoice makes, which is how the official
//! Timewarrior hook (`on-modify.timewarrior`) tracks time when a task is started or stopped from
//! taskvoice. `doctor` uses this to say whether that hook is in place.

use std::fs;
use std::path::{Path, PathBuf};

use super::{TaskwarriorClient, TaskwarriorError};

/// The hook settings in effect, as `task _show` reports them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct HookSettings {
    /// The `hooks` setting: while it is off, Taskwarrior runs no hook at all.
    pub enabled: bool,
    /// `hooks.location`, or `hooks` inside `data.location` when that is not set (Taskwarrior's
    /// own rule).
    pub dir: PathBuf,
}

/// A hook script found in [`HookSettings::dir`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct HookScript {
    pub path: PathBuf,
    /// Taskwarrior skips a hook script that is not executable.
    pub executable: bool,
}

impl TaskwarriorClient {
    /// Read the hook settings with one `task _show`, which lists every setting in effect
    /// (including `TASKDATA` and `rc.` overrides). Runs no hook that reacts to changes.
    pub(crate) fn hook_settings(&self) -> Result<Option<HookSettings>, TaskwarriorError> {
        let out = self.run_raw(&["rc.verbose=nothing".to_string(), "_show".to_string()])?;
        if !out.status.success() {
            return Err(TaskwarriorError::from_failed_output(&out));
        }
        let home = crate::config::home_dir().ok();
        Ok(parse_hook_settings(
            &String::from_utf8_lossy(&out.stdout),
            home.as_deref(),
        ))
    }
}

impl HookSettings {
    /// The scripts Taskwarrior considers for `event` (such as `on-modify`): files in
    /// [`Self::dir`] whose name starts with the event's name, sorted by name. A folder that does
    /// not exist or cannot be read holds none. Nothing is opened or run.
    pub(crate) fn scripts(&self, event: &str) -> Vec<HookScript> {
        let Ok(entries) = fs::read_dir(&self.dir) else {
            return Vec::new();
        };
        let mut scripts: Vec<HookScript> = entries
            .flatten()
            .filter(|entry| entry.file_name().to_string_lossy().starts_with(event))
            .filter_map(|entry| {
                let path = entry.path();
                // Follows a symbolic link, as Taskwarrior does: the Timewarrior hook is often
                // linked from the folder Timewarrior installed it to.
                let meta = fs::metadata(&path).ok()?;
                meta.is_file().then(|| HookScript {
                    executable: is_executable(&meta),
                    path,
                })
            })
            .collect();
        scripts.sort_by(|a, b| a.path.cmp(&b.path));
        scripts
    }
}

fn is_executable(meta: &fs::Metadata) -> bool {
    use std::os::unix::fs::PermissionsExt;
    meta.permissions().mode() & 0o111 != 0
}

/// The hook settings in `task _show` output (`name=value` lines). `None` when neither
/// `hooks.location` nor `data.location` is listed. A leading `~/` is expanded with `home`.
fn parse_hook_settings(show: &str, home: Option<&Path>) -> Option<HookSettings> {
    let value = |name: &str| {
        show.lines()
            .find_map(|line| line.strip_prefix(name)?.strip_prefix('='))
            .map(str::trim)
            .filter(|value| !value.is_empty())
    };
    let expand = |raw: &str| match (raw.strip_prefix("~/"), home) {
        (Some(rest), Some(home)) => home.join(rest),
        _ => PathBuf::from(raw),
    };
    let dir = match value("hooks.location") {
        Some(location) => expand(location),
        None => expand(value("data.location")?).join("hooks"),
    };
    // Taskwarrior's own list of words that mean "on"; the setting is on when it is missing.
    let enabled = value("hooks").is_none_or(|raw| {
        matches!(
            raw.to_ascii_lowercase().as_str(),
            "t" | "true" | "1" | "+" | "y" | "yes" | "on" | "enable" | "enabled"
        )
    });
    Some(HookSettings { enabled, dir })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use tempfile::TempDir;

    #[test]
    fn hooks_location_wins_over_the_data_folder_and_home_is_expanded() {
        let home = Path::new("/home/someone");
        let show = "data.location=/data\nhooks=1\nhooks.location=~/my hooks\n";
        assert_eq!(
            parse_hook_settings(show, Some(home)),
            Some(HookSettings {
                enabled: true,
                dir: PathBuf::from("/home/someone/my hooks"),
            })
        );
        // Without `hooks.location`, Taskwarrior looks in `hooks` inside the data folder.
        assert_eq!(
            parse_hook_settings("data.location=~/.task\n", Some(home))
                .unwrap()
                .dir,
            PathBuf::from("/home/someone/.task/hooks")
        );
        assert_eq!(parse_hook_settings("hooks=1\n", Some(home)), None);
        // A setting whose name only starts the same way is not it.
        assert_eq!(
            parse_hook_settings("hooks.locationx=/x\ndata.location=/d\n", None)
                .unwrap()
                .dir,
            PathBuf::from("/d/hooks")
        );
    }

    #[test]
    fn the_hooks_switch_reads_taskwarriors_words_for_on() {
        for (raw, enabled) in [
            ("1", true),
            ("on", true),
            ("Yes", true),
            ("enabled", true),
            ("off", false),
            ("0", false),
            ("no", false),
        ] {
            let show = format!("data.location=/d\nhooks={raw}\n");
            assert_eq!(
                parse_hook_settings(&show, None).unwrap().enabled,
                enabled,
                "{raw}"
            );
        }
    }

    #[test]
    fn scripts_lists_files_for_the_event_and_whether_they_can_run() {
        let dir = TempDir::new().unwrap();
        let write = |name: &str, mode: u32| {
            let path = dir.path().join(name);
            fs::write(&path, "#!/bin/sh\nexit 1\n").unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();
            path
        };
        let timew = write("on-modify.timewarrior", 0o755);
        let off = write("on-modify.other", 0o644);
        write("on-add.timewarrior", 0o755);
        fs::create_dir(dir.path().join("on-modify.folder")).unwrap();
        let linked = dir.path().join("on-modify.linked");
        std::os::unix::fs::symlink(&timew, &linked).unwrap();

        let settings = HookSettings {
            enabled: true,
            dir: dir.path().to_path_buf(),
        };
        assert_eq!(
            settings.scripts("on-modify"),
            vec![
                HookScript {
                    path: linked,
                    executable: true
                },
                HookScript {
                    path: off,
                    executable: false
                },
                HookScript {
                    path: timew,
                    executable: true
                },
            ]
        );
        let missing = HookSettings {
            enabled: true,
            dir: dir.path().join("missing"),
        };
        assert!(missing.scripts("on-modify").is_empty());
    }
}
