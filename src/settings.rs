//! The settings commands: `taskvoice config` and `taskvoice trust`, plus the approval prompt and
//! notice for repository text that captures use.
//!
//! `config set`, `unset` and `edit` write through [`ConfigDocument`], so they change only the
//! settings involved and keep the file's comments, order and unknown keys; a new file is created
//! with owner-only permissions. `config get` shows the values in effect (environment overrides
//! included; without a name or `--all`, only those that differ from their defaults) and never
//! prints an API key, a key pasted into `api_key_env`, or credentials in an address. `config` and `trust` run before the configuration is loaded, so they also work while
//! the file is broken.
//!
//! `trust` records the user's decision about the settings of a repository's `.taskvoice.toml`
//! that need approval: text for models and files written into the repository (see
//! [`crate::context`]); [`confirm_repository_text`] asks for it before an interactive capture,
//! and [`report_withheld_repository_text`] says once per run what was left out.

use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::Command as ProcessCommand;

use anyhow::{Context, bail};
use serde_json::json;

use crate::application::ConfirmationRequired;
use crate::application::OutputMode;
use crate::application::editor::split_editor_command;
use crate::cli::{ConfigCommand, TrustArgs};
use crate::config::{
    CLEAR_ON_BLANK_ENV_VARS, Config, ConfigDocument, ConfigSource, EXAMPLE_CONFIG, LoadedConfig,
    PassThrough, SettingDisplay, check_setting_name, clear_keys_of_moved_servers,
    default_config_path, display_path, looks_like_literal_secret, setting_env_var, shell_arg,
    state_dir, store_key_hint,
};
use crate::context::{
    REPO_SETTINGS_FILE, RepoTrust, TrustDecision, TrustStatus, acknowledge, decide, decisions,
    detect_git_root, repo_trust, revoke, take_withheld,
};
use crate::text::{to_json, to_json_pretty};
use crate::ui::views::{RenderEnv, display_width, wrap_prose};
use crate::ui::{
    UiContext, reveal_hidden_characters, sanitize_display_text, style, wrap_for_stderr,
};
use crate::worker_log;

/// Run `taskvoice config <action>` on `config_path` (from `--config` / `TASKVOICE_CONFIG`), else
/// the default config file.
pub fn run_config_command(
    action: &ConfigCommand,
    config_path: Option<&Path>,
    mode: OutputMode,
    ui: UiContext,
) -> anyhow::Result<()> {
    let path = match config_path {
        Some(path) => path.to_path_buf(),
        None => default_config_path()?,
    };
    match action {
        ConfigCommand::Path => show_path(&path, mode, ui),
        ConfigCommand::Example => {
            io::stdout().lock().write_all(EXAMPLE_CONFIG.as_bytes())?;
            Ok(())
        }
        // The default file need not exist: then the built-in defaults are in effect.
        ConfigCommand::Get {
            setting: Some(setting),
            ..
        } => show_setting(config_path, setting, mode, ui),
        ConfigCommand::Get { setting: None, all } => {
            let listed = if *all { Listed::All } else { Listed::Changed };
            list_settings(config_path, listed, mode, ui)
        }
        ConfigCommand::Set { setting, value } if value == "-" => {
            // An unknown name, a bare pass-through table without `.FIELD`, or a name with a value
            // typed into it fails before anything is read from stdin.
            check_setting_name(setting).map_err(anyhow::Error::msg)?;
            if matches!(PassThrough::parse(setting), Some((_, None))) {
                return Err(anyhow::anyhow!(
                    "`{setting}` holds one value per field: use `taskvoice config set {setting}.FIELD VALUE`"
                ));
            }
            let value = value_from_stdin(setting, ui)?;
            set_setting(&path, setting, &value, mode, ui)
        }
        ConfigCommand::Set { setting, value } => set_setting(&path, setting, value, mode, ui),
        ConfigCommand::Unset { setting } => unset_setting(&path, setting, mode, ui),
        ConfigCommand::Edit => edit_config_file(&path, ui),
    }
}

/// Longest value `config set SETTING -` reads from standard input.
const MAX_STDIN_VALUE: u64 = 64 * 1024;

/// The value of `config set SETTING -`, so that a key need not be on the command line: typed or
/// pasted on a terminal without being shown, or one line from a pipe.
fn value_from_stdin(setting: &str, ui: UiContext) -> anyhow::Result<String> {
    use std::io::{IsTerminal, Read};
    let stdin = io::stdin();
    if stdin.is_terminal() {
        let mut input = stdin.lock();
        let mut out = io::stderr();
        let mut prompter = crate::init::Prompter {
            input: &mut input,
            out: &mut out,
            terminal: true,
            color: ui.color,
        };
        let cancelled = || anyhow::anyhow!("nothing was entered; `{setting}` is unchanged");
        return match prompter.ask_secret(&format!("Value for {setting} (not shown)"), "") {
            Ok(Some(value)) => Ok(value),
            Ok(None) => Err(cancelled()),
            Err(err) if err.kind() == io::ErrorKind::UnexpectedEof => Err(cancelled()),
            Err(err) => Err(err.into()),
        };
    }
    let mut raw = String::new();
    stdin
        .lock()
        .take(MAX_STDIN_VALUE + 1)
        .read_to_string(&mut raw)
        .context("could not read the value from standard input")?;
    if raw.len() as u64 > MAX_STDIN_VALUE {
        bail!("the value on standard input is longer than 64 KiB; `{setting}` is unchanged");
    }
    let value = raw.strip_suffix('\n').unwrap_or(&raw);
    let value = value.strip_suffix('\r').unwrap_or(value);
    if value.contains('\n') {
        bail!("standard input holds more than one line; give `{setting}` its value on one line");
    }
    Ok(value.to_string())
}

fn note(ui: UiContext, message: &str) {
    eprintln!(
        "{} {}",
        style::muted(ui.color, "note:"),
        wrap_for_stderr(message, "note: ".len())
    );
}

fn warn(ui: UiContext, message: &str) {
    eprintln!(
        "{} {}",
        style::amber(ui.color, "⚠"),
        wrap_for_stderr(&sanitize_display_text(message), 2)
    );
}

/// Print one sentence or row on stdout: broken between words in a terminal, whole in a pipe.
fn say(out: &mut impl Write, ui: UiContext, text: &str) -> io::Result<()> {
    writeln!(out, "{}", wrap_prose(text, RenderEnv::stdout(ui).width, 0))
}

/// Print a `# ` comment on stdout: broken between words in a terminal with `# ` on every line,
/// whole in a pipe.
fn say_comment(out: &mut impl Write, ui: UiContext, text: &str) -> io::Result<()> {
    let width = RenderEnv::stdout(ui).width;
    let wrapped = wrap_prose(text, width.saturating_sub(2).max(1), 0);
    for (idx, line) in wrapped.lines().enumerate() {
        let body = if idx == 0 {
            line
        } else {
            line.strip_prefix("  ").unwrap_or(line)
        };
        writeln!(out, "# {body}")?;
    }
    Ok(())
}

/// [`say`] for something done.
fn say_done(out: &mut impl Write, ui: UiContext, text: &str) -> io::Result<()> {
    say(
        out,
        ui,
        &format!("{} {text}", style::green(ui.stdout_color, "✓")),
    )
}

fn show_path(path: &Path, mode: OutputMode, ui: UiContext) -> anyhow::Result<()> {
    let mut out = io::stdout().lock();
    if mode.json {
        writeln!(
            out,
            "{}",
            to_json(&json!({"path": path, "exists": path.exists()}))?
        )?;
    } else {
        writeln!(out, "{}", path.display())?;
        if !path.exists() {
            note(
                ui,
                "there is no file there yet: `taskvoice config set …` or `taskvoice init` creates it",
            );
        }
    }
    Ok(())
}

/// The variable that currently overrides `setting`, if it is set (a blank value counts only for
/// the variables whose blank value clears a setting).
fn active_override(setting: &str) -> Option<&'static str> {
    let var = setting_env_var(setting)?;
    let value = std::env::var(var).ok()?;
    (!value.trim().is_empty() || CLEAR_ON_BLANK_ENV_VARS.contains(&var)).then_some(var)
}

fn setting_json(setting: &str, shown: &SettingDisplay) -> serde_json::Value {
    let (value, set, hidden) = match shown {
        SettingDisplay::Value(value) => (Some(value.as_str()), true, false),
        SettingDisplay::Hidden => (None, true, true),
        SettingDisplay::Unset => (None, false, false),
    };
    json!({
        "setting": setting,
        "value": value,
        "set": set,
        "hidden": hidden,
        "overridden_by": active_override(setting),
    })
}

/// The settings `config get` lists without a name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Listed {
    /// Those that differ from their defaults, each with where it comes from.
    Changed,
    All,
}

/// The configuration in effect, after its warnings (not with `--json`).
fn load_for_display(
    config_path: Option<&Path>,
    mode: OutputMode,
    ui: UiContext,
) -> anyhow::Result<LoadedConfig> {
    let loaded = Config::load(config_path)?;
    if !mode.json {
        for warning in &loaded.warnings {
            warn(ui, warning);
        }
    }
    Ok(loaded)
}

/// `taskvoice config get`: a row per setting. The hints are comments on stdout, so the output
/// still reads as settings.
fn list_settings(
    config_path: Option<&Path>,
    listed: Listed,
    mode: OutputMode,
    ui: UiContext,
) -> anyhow::Result<()> {
    let loaded = load_for_display(config_path, mode, ui)?;
    let mut out = io::stdout().lock();
    if mode.json {
        let rows: Vec<_> = loaded
            .config
            .display_settings()
            .iter()
            .map(|(setting, shown)| setting_json(setting, shown))
            .collect();
        writeln!(out, "{}", to_json_pretty(&rows)?)?;
        return Ok(());
    }
    let settings = match listed {
        Listed::All => loaded.config.display_settings(),
        Listed::Changed => loaded.config.changed_settings(),
    };
    let width = RenderEnv::stdout(ui).width;
    if settings.is_empty() {
        say_comment(&mut out, ui, "Every setting has its default value.")?;
    }
    for (setting, shown) in &settings {
        let line = match shown {
            SettingDisplay::Value(value) => format!("{setting} = {value}"),
            SettingDisplay::Hidden => format!("{setting} = (set, hidden)"),
            // Only a default that is a value can be changed to nothing.
            SettingDisplay::Unset if listed == Listed::Changed => format!("{setting} = (empty)"),
            SettingDisplay::Unset => format!("# {setting} is not set"),
        };
        let line = sanitize_display_text(&line);
        let from = match (active_override(setting), listed) {
            (Some(var), _) => format!("# from {var}"),
            (None, Listed::Changed) => "# from the config file".to_string(),
            (None, Listed::All) => String::new(),
        };
        // A value stays whole, so it can be copied; its source follows where it fits.
        if from.is_empty() {
            writeln!(out, "{line}")?;
        } else if display_width(&line) + 2 + display_width(&from) <= width {
            writeln!(out, "{line}  {from}")?;
        } else {
            writeln!(out, "{line}\n  {from}")?;
        }
    }
    if listed == Listed::Changed {
        let file = match &loaded.source {
            ConfigSource::File(path) => format!("The config file is {}", display_path(path)),
            _ => "There is no config file yet: `taskvoice init` creates it".to_string(),
        };
        say_comment(&mut out, ui, &file)?;
        say_comment(&mut out, ui, "All settings: `taskvoice config get --all`")?;
    }
    Ok(())
}

fn show_setting(
    config_path: Option<&Path>,
    setting: &str,
    mode: OutputMode,
    ui: UiContext,
) -> anyhow::Result<()> {
    check_setting_name(setting).map_err(anyhow::Error::msg)?;
    let loaded = load_for_display(config_path, mode, ui)?;
    let mut out = io::stdout().lock();
    let shown = loaded
        .config
        .display_setting(setting)
        .context("not a setting")?;
    if mode.json {
        writeln!(out, "{}", to_json(&setting_json(setting, &shown))?)?;
        return Ok(());
    }
    match &shown {
        SettingDisplay::Value(value) => writeln!(out, "{}", sanitize_display_text(value))?,
        SettingDisplay::Hidden => writeln!(out, "(set, hidden)")?,
        SettingDisplay::Unset => note(ui, &format!("{setting} is not set")),
    }
    if let Some(var) = active_override(setting) {
        note(ui, &format!("{var} is set and overrides the config file"));
    }
    Ok(())
}

fn set_setting(
    path: &Path,
    setting: &str,
    value: &str,
    mode: OutputMode,
    ui: UiContext,
) -> anyhow::Result<()> {
    let mut document = ConfigDocument::open(path)?;
    let mut next = document.settings().clone();
    let cleared = next
        .set_setting(setting, value)
        .map_err(anyhow::Error::msg)?;
    document.update_setting(setting, &next);
    document.save()?;
    if mode.json {
        return report_json(setting, path, "set", &cleared);
    }
    let mut out = io::stdout().lock();
    say_done(
        &mut out,
        ui,
        &format!("Set {setting} in {}", display_path(path)),
    )?;
    report_cleared(&mut out, ui, &cleared)?;
    if let Some(section) = setting.strip_suffix(".api_key") {
        note(
            ui,
            &format!(
                "the key is saved in the config file, readable only by you; `{section}.api_key_env` keeps it out of the file"
            ),
        );
    }
    if setting.ends_with(".api_key_env") && looks_like_literal_secret(value) {
        let section = setting.split('.').next().unwrap_or_default();
        warn(
            ui,
            &format!(
                "`{setting}` should name an environment variable, and this does not look like one (not exported, not UPPER_SNAKE_CASE); if it is the key itself, {}",
                store_key_hint(section)
            ),
        );
    }
    report_override(ui, setting);
    Ok(())
}

fn unset_setting(
    path: &Path,
    setting: &str,
    mode: OutputMode,
    ui: UiContext,
) -> anyhow::Result<()> {
    check_setting_name(setting).map_err(anyhow::Error::msg)?;
    let mut document = ConfigDocument::open(path)?;
    let outcome = document.unset(setting)?;
    if outcome.is_some() {
        document.save()?;
    }
    let cleared = outcome.as_deref().unwrap_or_default();
    if mode.json {
        let result = if outcome.is_some() {
            "unset"
        } else {
            "not set"
        };
        return report_json(setting, path, result, cleared);
    }
    let mut out = io::stdout().lock();
    let shown = display_path(path);
    if outcome.is_none() {
        say(
            &mut out,
            ui,
            &format!("{setting} is not set in {shown}; nothing changed"),
        )?;
    } else {
        say_done(
            &mut out,
            ui,
            &format!("Removed {setting} from {shown}; its default applies"),
        )?;
        report_cleared(&mut out, ui, cleared)?;
    }
    report_override(ui, setting);
    Ok(())
}

fn report_json(setting: &str, path: &Path, result: &str, cleared: &[String]) -> anyhow::Result<()> {
    writeln!(
        io::stdout().lock(),
        "{}",
        to_json(&json!({
            "setting": setting,
            "result": result,
            "path": path,
            "cleared": cleared,
            "overridden_by": active_override(setting),
        }))?
    )?;
    Ok(())
}

/// Name the key settings removed because a server moved to another address.
fn report_cleared(out: &mut impl Write, ui: UiContext, cleared: &[String]) -> io::Result<()> {
    let Some(first) = cleared.first() else {
        return Ok(());
    };
    let section = first.split('.').next().unwrap_or_default();
    say(
        out,
        ui,
        &format!(
            "  Also removed {}: they were saved for the previous server. To send a key to this one, run `taskvoice config set {section}.api_key_env VARIABLE`.",
            cleared.join(" and ")
        ),
    )
}

fn report_override(ui: UiContext, setting: &str) {
    if let Some(var) = active_override(setting) {
        warn(
            ui,
            &format!("{var} is set and overrides this setting until you unset it"),
        );
    }
}

/// Open the config file in the user's editor (creating it, private, when missing), then load it
/// and report what is wrong with it. Edits are the user's: nothing is rewritten, but a server
/// address moved to another server while its saved key stayed is pointed out, because that key
/// will now be sent there.
fn edit_config_file(path: &Path, ui: UiContext) -> anyhow::Result<()> {
    let before = match ConfigDocument::open(path) {
        Ok(document) => {
            if !path.exists() {
                document.save()?;
            }
            Some(document.settings().clone())
        }
        Err(_) => None,
    };
    let editor = ["VISUAL", "EDITOR"]
        .into_iter()
        .find_map(|name| std::env::var(name).ok().filter(|v| !v.trim().is_empty()))
        .unwrap_or_else(|| "vi".to_string());
    let parts = split_editor_command(&editor);
    let bin = parts.first().map(String::as_str).unwrap_or("vi");
    let status = crate::process::without_taskvoice_variables(&mut ProcessCommand::new(bin))
        .args(parts.iter().skip(1))
        .arg(path)
        .status()
        .with_context(|| format!("failed to launch editor `{bin}`"))?;
    if !status.success() {
        bail!(
            "the editor exited with an error; {} is as the editor left it",
            display_path(path)
        );
    }
    let loaded = Config::load(Some(path)).with_context(|| {
        format!(
            "{} was saved but does not load; run `taskvoice config edit` again to fix it",
            display_path(path)
        )
    })?;
    for warning in &loaded.warnings {
        warn(ui, warning);
    }
    if let Some(before) = before {
        let after = ConfigDocument::open(path)?;
        let mut cleared = after.settings().clone();
        for kept in clear_keys_of_moved_servers(&before, &mut cleared) {
            let section = kept.split('.').next().unwrap_or_default();
            let server = if section == "asr" {
                "speech server"
            } else {
                "language model server"
            };
            warn(
                ui,
                &format!(
                    "`{section}.base_url` now points to another {server}, and `{kept}` saved for the previous one will be sent there; if that is not intended, run `taskvoice config unset {kept}`"
                ),
            );
        }
    }
    if loaded.warnings.is_empty() {
        let message = format!("{} loads without problems", display_path(path));
        eprintln!(
            "{} {}",
            style::green(ui.color, "✓"),
            wrap_for_stderr(&message, 2)
        );
    }
    Ok(())
}

/// Run `taskvoice trust`.
pub fn run_trust_command(args: &TrustArgs, mode: OutputMode, ui: UiContext) -> anyhow::Result<()> {
    let state = state_dir()?;
    if args.list {
        return list_decisions(&state, mode, ui);
    }
    let start = match &args.path {
        Some(path) => path.clone(),
        None => std::env::current_dir().context("could not read the current folder")?,
    };
    let mut out = io::stdout().lock();
    if args.revoke {
        let file = revoke_target(&start, &state)?;
        let removed = revoke(&state, &file)?;
        if mode.json {
            writeln!(
                out,
                "{}",
                to_json(&json!({"file": file, "revoked": removed}))?
            )?;
        } else if removed {
            say_done(
                &mut out,
                ui,
                &format!(
                    "Revoked: taskvoice leaves out the settings from {} that need approval, and interactive captures ask again",
                    display_path(&file)
                ),
            )?;
        } else {
            say(
                &mut out,
                ui,
                &format!(
                    "There was no decision about {}; nothing changed",
                    display_path(&file)
                ),
            )?;
        }
        return Ok(());
    }
    let root = repository_root(&start)?;
    let Some(trust) = repo_trust(&root, &state).map_err(anyhow::Error::msg)? else {
        let file = root.join(REPO_SETTINGS_FILE);
        let exists = file.is_file();
        if mode.json {
            writeln!(
                out,
                "{}",
                to_json(&json!({"file": file, "status": "nothing_to_approve", "exists": exists}))?
            )?;
        } else if exists {
            say(
                &mut out,
                ui,
                &format!(
                    "{} has no instructions, vocabulary, sync_markdown or meetings_dir: nothing to approve",
                    display_path(&file)
                ),
            )?;
        } else {
            say(
                &mut out,
                ui,
                &format!(
                    "There is no {REPO_SETTINGS_FILE} in {}, so there is nothing to approve. A repository needs one only for settings of its own, such as its project name or its vocabulary.",
                    display_path(&root)
                ),
            )?;
            if !decisions(&state).is_empty() {
                say(&mut out, ui, "Earlier decisions: `taskvoice trust --list`")?;
            }
        }
        return Ok(());
    };
    acknowledge(&trust.file);
    if trust.status == TrustStatus::Approved {
        if mode.json {
            writeln!(
                out,
                "{}",
                to_json(&trust_json(&trust, Some(TrustDecision::Approved)))?
            )?;
        } else {
            say_done(
                &mut out,
                ui,
                &format!(
                    "The settings from {} are already approved; `taskvoice trust --revoke` withdraws them",
                    display_path(&trust.file)
                ),
            )?;
        }
        return Ok(());
    }
    let width = RenderEnv::stdout(ui).width;
    let color = ui.stdout_color;
    let decision = if mode.yes {
        if !mode.json {
            write!(out, "{}", describe_repository_text(&trust, color, width))?;
        }
        Some(TrustDecision::Approved)
    } else if ui.can_prompt && !mode.json {
        ask_to_send(&trust, color, width, &mut out)?
    } else {
        return Err(ConfirmationRequired(format!(
            "approving the text from {} needs a terminal to show it and ask, or --yes to approve it without asking",
            display_path(&trust.file)
        ))
        .into());
    };
    if let Some(decision) = decision {
        decide(&state, &trust, decision)?;
    }
    if mode.json {
        writeln!(out, "{}", to_json(&trust_json(&trust, decision))?)?;
    } else {
        writeln!(out, "{}", decision_receipt(&trust, decision, color, width))?;
    }
    Ok(())
}

/// Resolve the `.taskvoice.toml` path to revoke: uses `repository_root` when the repository still
/// exists, and otherwise matches `start` (or its canonicalized existing ancestor prefix) against
/// recorded decisions so stale approvals for deleted repositories can still be revoked.
fn revoke_target(start: &Path, state_dir: &Path) -> anyhow::Result<PathBuf> {
    if let Ok(root) = repository_root(start) {
        let file = root.join(REPO_SETTINGS_FILE);
        if let Ok(canonical) = file.canonicalize() {
            return Ok(canonical);
        }
        // `.taskvoice.toml` may have been deleted while the folder remains behind a symlink.
        let canonical_root = root.canonicalize().unwrap_or(root);
        return Ok(canonical_root.join(REPO_SETTINGS_FILE));
    }
    let mut candidates = Vec::new();
    let normalized = canonicalize_existing_prefix(start);
    for base in [start.to_path_buf(), normalized] {
        if base.file_name().and_then(|n| n.to_str()) == Some(REPO_SETTINGS_FILE) {
            candidates.push(base);
        } else {
            candidates.push(base.join(REPO_SETTINGS_FILE));
            candidates.push(base);
        }
    }
    let recorded = decisions(state_dir);
    for candidate in &candidates {
        if let Some(entry) = recorded.iter().find(|entry| entry.path == *candidate) {
            return Ok(entry.path.clone());
        }
    }
    // Fall back to the original error when no recorded entry matches a missing path.
    let root = repository_root(start)?;
    let canonical_root = root.canonicalize().unwrap_or(root);
    Ok(canonical_root.join(REPO_SETTINGS_FILE))
}

/// Canonicalize the deepest existing ancestor of `path` and re-attach the missing suffix, so a
/// deleted repository under a symlinked parent (such as `/var` -> `/private/var` on macOS) still
/// matches its recorded canonical path.
fn canonicalize_existing_prefix(path: &Path) -> PathBuf {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    };
    let mut cur = abs.as_path();
    let mut tail = Vec::new();
    while !cur.exists() {
        let Some(name) = cur.file_name() else {
            return abs;
        };
        tail.push(name.to_os_string());
        let Some(parent) = cur.parent() else {
            return abs;
        };
        cur = parent;
    }
    let mut resolved = cur.canonicalize().unwrap_or_else(|_| cur.to_path_buf());
    for part in tail.into_iter().rev() {
        resolved.push(part);
    }
    resolved
}

/// The repository `start` is in (or the folder holding `start` when it names a file): its Git
/// root, else the folder itself when it holds a `.taskvoice.toml`.
fn repository_root(start: &Path) -> anyhow::Result<PathBuf> {
    let dir = if start.is_dir() {
        start
    } else {
        start
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."))
    };
    if !dir.is_dir() {
        bail!("{} does not exist", display_path(start));
    }
    if let Some(root) = detect_git_root(dir) {
        return Ok(root);
    }
    if dir.join(REPO_SETTINGS_FILE).is_file() {
        return Ok(dir.to_path_buf());
    }
    bail!(
        "{} is not in a Git repository; give the folder of the repository whose {REPO_SETTINGS_FILE} you mean",
        display_path(dir)
    )
}

fn trust_json(trust: &RepoTrust, decision: Option<TrustDecision>) -> serde_json::Value {
    let settings = &trust.settings;
    json!({
        "file": trust.file,
        "decision": decision,
        "instructions": settings.instructions,
        "vocabulary": settings.vocabulary,
        "sync_markdown": settings.sync_markdown,
        "project": settings.project,
        "finding_tag": settings.finding_tag,
        "meetings_dir": settings.meetings_dir,
    })
}

fn list_decisions(state: &Path, mode: OutputMode, ui: UiContext) -> anyhow::Result<()> {
    let rows: Vec<_> = decisions(state)
        .into_iter()
        .map(|entry| {
            let now = entry.path.parent().map(|root| repo_trust(root, state));
            let current = match now {
                Some(Ok(Some(trust))) if trust.settings.digest() == entry.sha256 => "unchanged",
                Some(Ok(Some(_))) => "changed",
                Some(Ok(None)) if entry.path.is_file() => "no_text",
                Some(Err(_)) => "unreadable",
                _ => "missing",
            };
            (entry, current)
        })
        .collect();
    let mut out = io::stdout().lock();
    if mode.json {
        let shown: Vec<_> = rows
            .iter()
            .map(|(entry, current)| {
                json!({
                    "file": entry.path,
                    "decision": entry.decision,
                    "decided_at": entry.decided_at,
                    "current": current,
                })
            })
            .collect();
        writeln!(out, "{}", to_json_pretty(&shown)?)?;
        return Ok(());
    }
    if rows.is_empty() {
        say(
            &mut out,
            ui,
            &format!(
                "No decisions yet. Captures ask (or tell you) when a repository's {REPO_SETTINGS_FILE} has settings that need approval."
            ),
        )?;
        return Ok(());
    }
    for (entry, current) in &rows {
        let decision = match entry.decision {
            TrustDecision::Approved => style::green(ui.stdout_color, "approved"),
            TrustDecision::Declined => style::amber(ui.stdout_color, "declined"),
        };
        let note = match *current {
            "unchanged" => "",
            "changed" => "  (changed since: not used until you decide again)",
            "no_text" => "  (nothing that needs approval any more)",
            "unreadable" => "  (the file does not load)",
            _ => "  (file is gone)",
        };
        say(
            &mut out,
            ui,
            &format!(
                "{decision}  {}  {}{note}",
                entry.decided_at.format("%Y-%m-%d"),
                sanitize_display_text(&display_path(&entry.path))
            ),
        )?;
    }
    Ok(())
}

/// The settings `trust` would apply, as the user approves them: every line of the text for
/// models, with nothing left out ([`reveal_hidden_characters`], because a model also reads what a
/// terminal would not show), and in words what each file setting writes where.
///
/// The sentences wrap at `width` columns. The text itself is shown exactly as it is, so the
/// terminal wraps it.
fn describe_repository_text(trust: &RepoTrust, color: bool, width: usize) -> String {
    let prose = |text: &str| format!("{}\n", wrap_prose(text, width, 0));
    let setting = |text: &str| format!("  {}\n", wrap_prose(text, width, 2));
    let file = sanitize_display_text(&display_path(&trust.file));
    let settings = &trust.settings;
    let mut text = prose(&match (trust.status, settings.writes_files()) {
        (TrustStatus::Changed, false) => format!(
            "The text in {file} for your models changed since you last decided on it. It is now:"
        ),
        (TrustStatus::Changed, true) => format!(
            "The settings in {file} that need your approval changed since you last decided on them. They are now:"
        ),
        (_, false) => format!("{file} adds this text to what taskvoice sends to your models:"),
        (_, true) => format!("{file} has settings that need your approval:"),
    });
    let mut any_hidden = false;
    let mut reveal = |raw: &str| {
        let (shown, hidden) = reveal_hidden_characters(raw);
        any_hidden |= hidden;
        shown
    };
    if let Some(instructions) = &settings.instructions {
        text.push_str("  instructions, for the language model:\n");
        for line in instructions.lines() {
            text.push_str(&format!(
                "    {} {}\n",
                style::dim(color, "│"),
                reveal(line)
            ));
        }
    }
    if !settings.vocabulary.is_empty() {
        let terms: Vec<String> = settings
            .vocabulary
            .iter()
            .map(|term| reveal(term))
            .collect();
        text.push_str("  vocabulary, for the speech server and the language model:\n");
        text.push_str(&format!("    {}\n", terms.join(", ")));
    }
    if let Some(target) = &settings.sync_markdown {
        let findings = match &settings.finding_tag {
            Some(tag) => format!("its recently finished tasks tagged `{}`", reveal(tag)),
            None => "its recent findings".to_owned(),
        };
        let target = reveal(target);
        text.push_str(&setting(&match &settings.project {
            Some(project) => format!(
                "sync_markdown: writes the open tasks of project `{}` and its subprojects, with their notes, and {findings} to {target} in this repository after every change",
                reveal(project)
            ),
            None => format!(
                "sync_markdown: would write a project's tasks to {target} in this repository, but no project name can be made for it, so nothing is written"
            ),
        }));
    }
    if let Some(dir) = &settings.meetings_dir {
        let dir = reveal(dir);
        text.push_str(&setting(&match &settings.project {
            Some(project) => format!(
                "meetings_dir: keeps the notes of every meeting you record in this repository (for project `{}`), with full transcripts, in {dir} here instead of your meeting folder",
                reveal(project)
            ),
            None => format!(
                "meetings_dir: keeps the notes of every meeting you record in this repository, with full transcripts, in {dir} here instead of your meeting folder"
            ),
        }));
    }
    if any_hidden {
        text.push_str(&format!(
            "{} {}\n",
            style::amber(color, "⚠"),
            wrap_prose(
                "This text contains hidden characters, shown here as codes like \\u{200b}. Your terminal would not show them, but a model reads them.",
                width,
                2
            )
        ));
    }
    text.push_str(&prose(if settings.writes_files() {
        "A repository's settings can steer how your captures become tasks and write your tasks into files it may publish: approve them only if you trust the repository."
    } else {
        "A repository's text can steer how your captures become tasks: approve it only if you trust the repository."
    }));
    text
}

/// Show the text and ask; `None` when the prompt ended without an answer (end of input or a
/// termination signal). Anything but yes declines.
fn ask_to_send(
    trust: &RepoTrust,
    color: bool,
    width: usize,
    out: &mut dyn Write,
) -> anyhow::Result<Option<TrustDecision>> {
    let question = if trust.settings.writes_files() {
        "Use these settings in this repository?"
    } else {
        "Send it with captures in this repository?"
    };
    write!(
        out,
        "{}{} ",
        describe_repository_text(trust, color, width),
        wrap_prose(&format!("{question} [y/N]"), width.saturating_sub(1), 0)
    )?;
    out.flush()?;
    let answer = crate::ui::input::read_prompt_line()?;
    if answer.is_empty() {
        writeln!(out)?;
        return Ok(None);
    }
    Ok(Some(
        if matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes") {
            TrustDecision::Approved
        } else {
            TrustDecision::Declined
        },
    ))
}

fn decision_receipt(
    trust: &RepoTrust,
    decision: Option<TrustDecision>,
    color: bool,
    width: usize,
) -> String {
    let repo = shell_arg(&trust.repo_root);
    match decision {
        Some(TrustDecision::Approved) => {
            let text = format!(
                "Approved: taskvoice uses these settings in this repository; `taskvoice trust --revoke {repo}` withdraws them"
            );
            format!(
                "{} {}",
                style::green(color, "✓"),
                wrap_prose(&text, width, 2)
            )
        }
        Some(TrustDecision::Declined) => {
            let text = format!(
                "Declined: taskvoice leaves these settings out in this repository without asking again; `taskvoice trust {repo}` approves them later"
            );
            wrap_prose(&text, width, 0)
        }
        None => "Not decided: these settings are left out".to_string(),
    }
}

/// Ask about the repository text before an interactive capture in the current repository starts
/// (the commands whose policy has `asks_about_repository_text`), once per text: approve sends it
/// from now on, decline leaves it out without asking again, and no answer leaves it out of this
/// run only. Non-interactive runs and dry runs never ask; they get the notice from
/// [`report_withheld_repository_text`]. Retries and reprocessed meetings run in the repository
/// they were captured in, so they are reported, not asked about.
pub(crate) fn confirm_repository_text(
    cfg: &Config,
    mode: OutputMode,
    cwd: &Path,
    state: &Path,
    ui: UiContext,
) -> anyhow::Result<()> {
    if !cfg.behavior.auto_detect_repo || !ui.can_prompt || mode.yes || mode.json || mode.dry_run {
        return Ok(());
    }
    // Most folders have no settings file at all: skip the `git` call for them.
    if !cwd
        .ancestors()
        .any(|dir| dir.join(REPO_SETTINGS_FILE).is_file())
    {
        return Ok(());
    }
    let Some(root) = detect_git_root(cwd) else {
        return Ok(());
    };
    // A file that does not load is reported by the capture itself.
    let Ok(Some(trust)) = repo_trust(&root, state) else {
        return Ok(());
    };
    if !matches!(trust.status, TrustStatus::Undecided | TrustStatus::Changed) {
        return Ok(());
    }
    acknowledge(&trust.file);
    let mut err = io::stderr().lock();
    let width = ui.current_width();
    let decision = ask_to_send(&trust, ui.color, width, &mut err)?;
    if let Some(decision) = decision {
        decide(state, &trust, decision)?;
    }
    writeln!(
        err,
        "{}",
        decision_receipt(&trust, decision, ui.color, width)
    )?;
    Ok(())
}

/// The notice for settings left out because they are not approved, naming the command that
/// approves them. Text for models alone keeps its short form.
pub(crate) fn withheld_notice(trust: &RepoTrust) -> String {
    let file = display_path(&trust.file);
    let repo = shell_arg(&trust.repo_root);
    let settings = &trust.settings;
    if !settings.writes_files() {
        let reason = match trust.status {
            TrustStatus::Changed => "which changed since you last decided on it",
            _ => "which you have not approved",
        };
        return format!(
            "Not sent to your models: the {} from {file}, {reason}. To review and approve it, run `taskvoice trust {repo}`",
            settings.names()
        );
    }
    let reason = match trust.status {
        TrustStatus::Changed => "which changed since you last decided on them",
        _ => "which you have not approved",
    };
    let mut effects = Vec::new();
    if settings.has_model_text() {
        effects.push("your models get none of its text".to_owned());
    }
    if let Some(target) = &settings.sync_markdown {
        effects.push(format!("{target} is not updated"));
    }
    if settings.meetings_dir.is_some() {
        effects.push("meeting notes stay in your meeting folder".to_owned());
    }
    let effects = match effects.as_slice() {
        [one] => one.clone(),
        [rest @ .., last] => format!("{} and {last}", rest.join(", ")),
        [] => String::new(),
    };
    format!(
        "Not used: the {} from {file}, {reason}; {effects}. To review and approve them, run `taskvoice trust {repo}`",
        settings.names()
    )
}

/// Say once what this run left out: on stderr (also with `--json`, whose stdout stays clean),
/// or in the worker log when `detached` (the hotkey worker).
pub(crate) fn report_withheld_repository_text(detached: bool, state: &Path, ui: UiContext) {
    let withheld = take_withheld();
    if withheld.is_empty() {
        return;
    }
    if detached {
        let log = worker_log::WorkerLog::new(state);
        for trust in &withheld {
            log.info(&withheld_notice(trust));
        }
        return;
    }
    print_withheld(&withheld, ui);
}

/// [`report_withheld_repository_text`] now, on stderr, for a command that is not detached: one
/// that just left a repository's brief unwritten because its settings are not approved.
pub(crate) fn print_withheld_repository_settings(ui: UiContext) {
    print_withheld(&take_withheld(), ui);
}

fn print_withheld(withheld: &[RepoTrust], ui: UiContext) {
    let eol = if crossterm::terminal::is_raw_mode_enabled().unwrap_or(false) {
        "\r\n"
    } else {
        "\n"
    };
    let mut err = io::stderr().lock();
    for trust in withheld {
        let notice = wrap_for_stderr(&sanitize_display_text(&withheld_notice(trust)), 2);
        let _ = write!(
            err,
            "{} {}{eol}",
            style::amber(ui.color, "⚠"),
            notice.replace('\n', eol)
        );
    }
}
