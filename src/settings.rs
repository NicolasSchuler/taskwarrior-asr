//! `taskvoice config`: show and change settings in the config file without the setup wizard.
//!
//! `set`, `unset` and `edit` write through [`ConfigDocument`], so they change only the settings
//! involved and keep the file's comments, order and unknown keys; a new file is created with
//! owner-only permissions. `get` shows the values in effect (environment overrides included) and
//! never prints an API key, a key pasted into `api_key_env`, or credentials in an address. These
//! commands run before the configuration is loaded, so they also work while the file is broken.

use std::io::{self, Write};
use std::path::Path;
use std::process::Command as ProcessCommand;

use anyhow::{Context, bail};
use serde_json::json;

use crate::cli::{Cli, ConfigCommand};
use crate::config::{
    CLEAR_ON_BLANK_ENV_VARS, Config, ConfigDocument, EXAMPLE_CONFIG, SettingDisplay,
    check_setting_name, clear_keys_of_moved_servers, default_config_path, display_path,
    looks_like_literal_secret, setting_env_var,
};
use crate::split_editor_command;
use crate::ui::{UiContext, sanitize_display_text, style};

/// Run `taskvoice config <action>` on the file named by `--config` / `TASKVOICE_CONFIG`, else
/// the default config file.
pub fn run_config_command(action: &ConfigCommand, cli: &Cli, ui: UiContext) -> anyhow::Result<()> {
    let path = match &cli.config {
        Some(path) => path.clone(),
        None => default_config_path()?,
    };
    match action {
        ConfigCommand::Path => show_path(&path, cli, ui),
        ConfigCommand::Example => {
            io::stdout().lock().write_all(EXAMPLE_CONFIG.as_bytes())?;
            Ok(())
        }
        ConfigCommand::Get { setting } => show_settings(&path, setting.as_deref(), cli, ui),
        ConfigCommand::Set { setting, value } => set_setting(&path, setting, value, cli, ui),
        ConfigCommand::Unset { setting } => unset_setting(&path, setting, cli, ui),
        ConfigCommand::Edit => edit_config_file(&path, ui),
    }
}

fn note(ui: UiContext, message: &str) {
    eprintln!("{} {message}", style::dim(ui.color, "note:"));
}

fn warn(ui: UiContext, message: &str) {
    eprintln!(
        "{} {}",
        style::amber(ui.color, "⚠"),
        sanitize_display_text(message)
    );
}

fn show_path(path: &Path, cli: &Cli, ui: UiContext) -> anyhow::Result<()> {
    let mut out = io::stdout().lock();
    if cli.json {
        writeln!(out, "{}", json!({"path": path, "exists": path.exists()}))?;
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

fn show_settings(
    path: &Path,
    setting: Option<&str>,
    cli: &Cli,
    ui: UiContext,
) -> anyhow::Result<()> {
    if let Some(setting) = setting {
        check_setting_name(setting).map_err(anyhow::Error::msg)?;
    }
    let loaded = Config::load(Some(path))?;
    if !cli.json {
        for warning in &loaded.warnings {
            warn(ui, warning);
        }
    }
    let mut out = io::stdout().lock();
    let Some(setting) = setting else {
        let all = loaded.config.display_settings();
        if cli.json {
            let rows: Vec<_> = all
                .iter()
                .map(|(setting, shown)| setting_json(setting, shown))
                .collect();
            writeln!(out, "{}", serde_json::to_string_pretty(&rows)?)?;
            return Ok(());
        }
        for (setting, shown) in &all {
            let line = match shown {
                SettingDisplay::Value(value) => format!("{setting} = {value}"),
                SettingDisplay::Hidden => format!("{setting} = (set, hidden)"),
                SettingDisplay::Unset => format!("# {setting} is not set"),
            };
            let from = active_override(setting)
                .map(|var| format!("  # from {var}"))
                .unwrap_or_default();
            writeln!(out, "{}{from}", sanitize_display_text(&line))?;
        }
        return Ok(());
    };
    let shown = loaded
        .config
        .display_setting(setting)
        .context("not a setting")?;
    if cli.json {
        writeln!(out, "{}", setting_json(setting, &shown))?;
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
    cli: &Cli,
    ui: UiContext,
) -> anyhow::Result<()> {
    let mut document = ConfigDocument::open(path)?;
    let mut next = document.settings().clone();
    let cleared = next
        .set_setting(setting, value)
        .map_err(anyhow::Error::msg)?;
    document.update(&next);
    document.save()?;
    if cli.json {
        return report_json(setting, path, "set", &cleared);
    }
    let mut out = io::stdout().lock();
    writeln!(
        out,
        "{} Set {setting} in {}",
        style::green(ui.stdout_color, "✓"),
        display_path(path)
    )?;
    report_cleared(&mut out, &cleared)?;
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
                "`{setting}` should name an environment variable, and this does not look like one (not exported, not UPPER_SNAKE_CASE); if it is the key itself, use `taskvoice config set {section}.api_key` instead"
            ),
        );
    }
    report_override(ui, setting);
    Ok(())
}

fn unset_setting(path: &Path, setting: &str, cli: &Cli, ui: UiContext) -> anyhow::Result<()> {
    check_setting_name(setting).map_err(anyhow::Error::msg)?;
    let mut document = ConfigDocument::open(path)?;
    let outcome = document.unset(setting)?;
    if outcome.is_some() {
        document.save()?;
    }
    let cleared = outcome.as_deref().unwrap_or_default();
    if cli.json {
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
        writeln!(out, "{setting} is not set in {shown}; nothing changed")?;
    } else {
        writeln!(
            out,
            "{} Removed {setting} from {shown}; its default applies",
            style::green(ui.stdout_color, "✓")
        )?;
        report_cleared(&mut out, cleared)?;
    }
    report_override(ui, setting);
    Ok(())
}

fn report_json(setting: &str, path: &Path, result: &str, cleared: &[String]) -> anyhow::Result<()> {
    writeln!(
        io::stdout().lock(),
        "{}",
        json!({
            "setting": setting,
            "result": result,
            "path": path,
            "cleared": cleared,
            "overridden_by": active_override(setting),
        })
    )?;
    Ok(())
}

/// Name the key settings removed because a server moved to another address.
fn report_cleared(out: &mut impl Write, cleared: &[String]) -> io::Result<()> {
    let Some(first) = cleared.first() else {
        return Ok(());
    };
    let section = first.split('.').next().unwrap_or_default();
    writeln!(
        out,
        "  Also removed {}: they were saved for the previous server. To send a key to this one, run `taskvoice config set {section}.api_key_env VARIABLE`.",
        cleared.join(" and ")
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
    let status = ProcessCommand::new(bin)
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
                "speech-to-text server"
            } else {
                "language-model server"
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
        eprintln!(
            "{} {} loads without problems",
            style::green(ui.color, "✓"),
            display_path(path)
        );
    }
    Ok(())
}
