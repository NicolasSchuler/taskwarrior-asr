//! `taskvoice init`: the interactive setup wizard that writes `config.toml`.
//!
//! It asks for the ASR and LLM endpoints, models and credentials, the ASR language hint, the
//! microphone, the finding tag and, inside Kitty, the overlay exit mode, then saves the whole
//! configuration through [`Config::save_to_file`] (owner-only `0600`). Saving rewrites the file
//! from the answers, so an existing file's comments and unknown keys are lost; the wizard says so
//! and asks before overwriting, and refuses to touch a file that does not parse. It does not
//! check the endpoints (that is `taskvoice doctor`). Questions and answers use stdin/stdout via
//! [`Prompter`], so tests drive it with in-memory buffers.

use std::io::{self, BufRead, IsTerminal, Write};
use std::path::Path;

use crate::audio::list_input_devices;
use crate::config::{
    Config, OverlayExit, default_config_path, is_valid_env_var_name, looks_like_literal_secret,
};
use crate::install;
use crate::kitty;
use crate::taskwarrior::{TASK_BIN_ENV, TaskwarriorClient, TaskwarriorError};
use crate::ui::style;

/// What `init` needs from its surroundings, so tests can stand in for them.
pub struct InitEnvironment {
    /// Running inside Kitty: only then are the Kitty questions asked.
    pub in_kitty: bool,
    /// The Taskwarrior binary `init` checks for at the start.
    pub taskwarrior: TaskwarriorClient,
    /// Lists the microphone input devices (called once, at the microphone step).
    pub input_devices: fn() -> Vec<String>,
}

/// Run the setup wizard (`taskvoice init`) on the terminal, writing `explicit_config` or the
/// default config path. An API key can be given as the name of an environment variable or pasted
/// inline; either way the file is written with mode `0600`. Inside Kitty it also offers to append
/// the overlay keybindings to `kitty.conf`.
pub fn run_init(explicit_config: Option<&Path>, color: bool) -> anyhow::Result<()> {
    let config_path = match explicit_config {
        Some(p) => p.to_path_buf(),
        None => default_config_path()?,
    };
    let stdin = io::stdin();
    let secret_from_terminal = stdin.is_terminal();
    let mut input = stdin.lock();
    let mut output = io::stdout();
    let mut prompter = Prompter {
        input: &mut input,
        out: &mut output,
        secret_from_terminal,
        color,
    };
    let env = InitEnvironment {
        in_kitty: kitty::is_kitty(),
        taskwarrior: TaskwarriorClient::default(),
        input_devices: list_input_devices,
    };
    run_init_with(&config_path, &mut prompter, &env)
}

/// [`run_init`] with the config path, terminal and environment given explicitly.
pub fn run_init_with(
    config_path: &Path,
    p: &mut Prompter<'_>,
    env: &InitEnvironment,
) -> anyhow::Result<()> {
    let color = p.color;
    let existing_file = config_path.exists();
    let mut cfg = if existing_file {
        match Config::load_from_file(config_path) {
            Ok(existing) => existing,
            Err(err) => {
                // `{:#}` keeps the I/O cause, which `ConfigError` reports as its source.
                let err = anyhow::Error::from(err);
                anyhow::bail!(
                    "{err:#}\nRefusing to overwrite malformed config automatically — fix the syntax error or move {} aside before running `taskvoice init`.",
                    config_path.display()
                );
            }
        }
    } else {
        Config::default()
    };

    writeln!(
        p.out,
        "{}",
        style::cyan_bold(color, "◆ taskvoice init — two-minute setup")
    )?;
    writeln!(
        p.out,
        "  {}\n",
        style::dim(color, &format!("Config path: {}", config_path.display()))
    )?;

    report_taskwarrior(p, &env.taskwarrior)?;

    if existing_file {
        writeln!(
            p.out,
            "   {}",
            style::amber(
                color,
                &format!(
                    "{} already exists. Saving rewrites it from your answers: its comments, key order and any keys taskvoice does not know are dropped.",
                    config_path.display()
                )
            )
        )?;
        if !p.confirm("   Rewrite it? [y/N]", false)? {
            writeln!(p.out, "No changes written.")?;
            return Ok(());
        }
        writeln!(p.out)?;
    }

    // Speech-to-text endpoint.
    writeln!(
        p.out,
        "{}",
        style::white_bold(color, "1. Speech-to-Text (OpenAI-compatible ASR)")
    )?;
    cfg.asr.base_url = p.ask_valid("   ASR base URL", &cfg.asr.base_url, parse_endpoint_url)?;
    cfg.asr.model = p.ask_valid("   ASR model", &cfg.asr.model, parse_non_empty)?;
    let asr_auth_default =
        auth_prompt_default(cfg.asr.api_key_env.as_deref(), cfg.asr.api_key.as_deref());
    let asr_auth = p.ask_secret(
        "   ASR API key env var (e.g. OPENAI_API_KEY) or paste key directly (blank/'none' for unauthenticated)",
        &asr_auth_default,
    )?;
    let (asr_key, asr_env) = classify_auth_input(
        &asr_auth,
        cfg.asr.api_key.as_deref(),
        cfg.asr.api_key_env.as_deref(),
    );
    p.describe_auth("asr", &asr_auth, asr_key.as_deref(), asr_env.as_deref())?;
    cfg.asr.api_key = asr_key;
    cfg.asr.api_key_env = asr_env;

    let lang_default = cfg.asr.language.as_deref().unwrap_or("");
    let lang = p.ask(
        "   ASR language hint (e.g. en, de — blank for auto-detect)",
        lang_default,
    )?;
    cfg.asr.language = (!lang.trim().is_empty()).then(|| lang.trim().to_string());
    writeln!(p.out)?;

    // Structuring and Q&A endpoint.
    writeln!(
        p.out,
        "{}",
        style::white_bold(color, "2. Structuring & Q&A LLM (OpenAI-compatible Chat)")
    )?;
    cfg.llm.base_url = p.ask_valid("   LLM base URL", &cfg.llm.base_url, parse_endpoint_url)?;
    cfg.llm.model = p.ask_valid("   LLM model", &cfg.llm.model, parse_non_empty)?;
    // An LLM on the same base URL as the ASR, with no key of its own yet, offers the ASR's key as
    // the default answer.
    let same_endpoint =
        cfg.llm.base_url.trim_end_matches('/') == cfg.asr.base_url.trim_end_matches('/');
    let inherit = same_endpoint && cfg.llm.api_key.is_none() && cfg.llm.api_key_env.is_none();
    let inherited_key = if inherit {
        cfg.asr.api_key.clone()
    } else {
        cfg.llm.api_key.clone()
    };
    let inherited_env = if inherit {
        cfg.asr.api_key_env.clone()
    } else {
        cfg.llm.api_key_env.clone()
    };
    let llm_auth_default = auth_prompt_default(inherited_env.as_deref(), inherited_key.as_deref());
    let llm_auth = p.ask_secret(
        "   LLM API key env var (e.g. OPENAI_API_KEY) or paste key directly (blank/'none' for unauthenticated)",
        &llm_auth_default,
    )?;
    let (llm_key, llm_env) = classify_auth_input(
        &llm_auth,
        inherited_key.as_deref(),
        inherited_env.as_deref(),
    );
    p.describe_auth("llm", &llm_auth, llm_key.as_deref(), llm_env.as_deref())?;
    cfg.llm.api_key = llm_key;
    cfg.llm.api_key_env = llm_env;
    writeln!(p.out)?;

    // Microphone.
    writeln!(p.out, "{}", style::white_bold(color, "3. Microphone Input"))?;
    let devices = (env.input_devices)();
    if devices.is_empty() {
        writeln!(
            p.out,
            "   {}",
            style::amber(color, "No input devices enumerated; using system default.")
        )?;
    } else {
        for (idx, name) in devices.iter().enumerate() {
            writeln!(p.out, "   [{}] {name}", idx + 1)?;
        }
        let dev_default = cfg.audio.device.clone().unwrap_or_else(|| "default".into());
        cfg.audio.device = p.ask_valid(
            "   Device number or name ('default' for OS default)",
            &dev_default,
            |answer| parse_device_choice(answer, &devices),
        )?;
    }
    writeln!(p.out)?;

    // Finding tag, and the Kitty overlay exit mode inside Kitty.
    let heading = if env.in_kitty {
        "4. Workflow & Kitty Preferences"
    } else {
        "4. Workflow Preferences"
    };
    writeln!(p.out, "{}", style::white_bold(color, heading))?;
    cfg.behavior.finding_tag = p.ask_valid(
        "   Tag for logged findings/notes (e.g. finding, note, notes)",
        &cfg.behavior.finding_tag,
        parse_tag,
    )?;

    if env.in_kitty {
        let overlay_default = match cfg.ui.overlay_exit {
            OverlayExit::Notify => "notify",
            OverlayExit::Pause => "pause",
            OverlayExit::Instant => "instant",
        };
        cfg.ui.overlay_exit = p.ask_valid(
            "   Kitty overlay exit mode (notify | pause | instant)",
            overlay_default,
            |answer| {
                OverlayExit::parse(answer)
                    .ok_or_else(|| format!("`{answer}` is not one of notify, pause or instant"))
            },
        )?;
    }

    cfg.save_to_file(config_path)?;
    writeln!(
        p.out,
        "\n{} Saved {}",
        style::green(color, "✓"),
        config_path.display()
    )?;

    let install_kitty = env.in_kitty
        && p.confirm(
            "Append Kitty overlay keybindings (ctrl+shift+v / ctrl+shift+a) to ~/.config/kitty/kitty.conf? [y/N]",
            false,
        )?;
    if install_kitty {
        let msg = install::install_kitty(true)?;
        writeln!(p.out, "{msg}")?;
    } else {
        writeln!(
            p.out,
            "  {}",
            style::dim(
                color,
                "Tip: run `taskvoice install kitty`, `taskvoice install shell`, `taskvoice install hotkey`, or `taskvoice install agy` anytime."
            )
        )?;
    }

    writeln!(
        p.out,
        "  {}",
        style::cyan(
            color,
            "Next step: run `taskvoice doctor` to verify mic, ASR, LLM, and Taskwarrior."
        )
    )?;
    Ok(())
}

/// Say whether Taskwarrior is installed. A missing one does not stop the setup.
fn report_taskwarrior(p: &mut Prompter<'_>, tw: &TaskwarriorClient) -> io::Result<()> {
    let color = p.color;
    match tw.version() {
        Ok(version) => {
            let at = tw
                .resolved_bin_path()
                .map(|path| format!(" at {}", path.display()))
                .unwrap_or_default();
            writeln!(
                p.out,
                "   {}\n",
                style::dim(color, &format!("Taskwarrior: task {version}{at}"))
            )
        }
        Err(TaskwarriorError::NotFound { .. }) => writeln!(
            p.out,
            "   {}\n",
            style::amber(
                color,
                &format!(
                    "Taskwarrior (`task`) was not found, and taskvoice saves everything through it: install it (`brew install task` on macOS, `sudo apt install taskwarrior` on Debian/Ubuntu) or set `{TASK_BIN_ENV}` to its path. Continuing with the setup."
                )
            )
        ),
        Err(err) => writeln!(
            p.out,
            "   {}\n",
            style::amber(
                color,
                &format!("Taskwarrior check failed ({err}). Continuing with the setup.")
            )
        ),
    }
}

/// An endpoint URL must be `http://` or `https://` with a host.
fn parse_endpoint_url(answer: &str) -> Result<String, String> {
    let trimmed = answer.trim();
    match reqwest::Url::parse(trimmed) {
        Ok(url) if matches!(url.scheme(), "http" | "https") && url.host_str().is_some() => {
            Ok(trimmed.to_string())
        }
        _ => Err(format!(
            "`{trimmed}` is not an http:// or https:// URL (for example http://127.0.0.1:8081/v1)"
        )),
    }
}

fn parse_non_empty(answer: &str) -> Result<String, String> {
    let trimmed = answer.trim();
    if trimmed.is_empty() {
        Err("this cannot be blank".to_string())
    } else {
        Ok(trimmed.to_string())
    }
}

fn parse_tag(answer: &str) -> Result<String, String> {
    crate::taskwarrior::sanitize_tag(answer).ok_or_else(|| {
        format!(
            "`{}` cannot be a Taskwarrior tag (use letters, digits, - or _, and not a reserved word)",
            answer.trim()
        )
    })
}

/// `None` for the OS default, else the device chosen by number or named.
fn parse_device_choice(answer: &str, devices: &[String]) -> Result<Option<String>, String> {
    let trimmed = answer.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("default") {
        return Ok(None);
    }
    if trimmed.chars().all(|c| c.is_ascii_digit()) {
        return match trimmed.parse::<usize>() {
            Ok(idx) if (1..=devices.len()).contains(&idx) => Ok(Some(devices[idx - 1].clone())),
            _ => Err(format!(
                "there is no device {trimmed}; enter a number from 1 to {}, a device name, or 'default'",
                devices.len()
            )),
        };
    }
    Ok(Some(trimmed.to_string()))
}

fn auth_prompt_default(existing_env: Option<&str>, existing_key: Option<&str>) -> String {
    if let Some(env_name) = existing_env.filter(|s| !s.trim().is_empty()) {
        if looks_like_literal_secret(env_name) {
            return "<saved inline key>".to_string();
        }
        return env_name.to_string();
    }
    if existing_key.is_some_and(|s| !s.trim().is_empty()) {
        return "<saved inline key>".to_string();
    }
    String::new()
}

/// Classify user input at the API key prompt into `(api_key, api_key_env)`.
/// - `"none"` / empty -> `(None, None)`
/// - `"<saved inline key>"` -> preserves previously saved inline key (or migrates a mis-saved secret in `api_key_env`)
/// - Literal secret (e.g. `sk-...`) -> `(Some(secret), None)`
/// - Valid POSIX env var name (e.g. `OPENAI_API_KEY`) -> `(None, Some(env_var))`
pub fn classify_auth_input(
    input: &str,
    existing_key: Option<&str>,
    existing_env: Option<&str>,
) -> (Option<String>, Option<String>) {
    let trimmed = input.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("none") {
        return (None, None);
    }
    if trimmed == "<saved inline key>" {
        let key = existing_key.map(ToString::to_string).or_else(|| {
            existing_env
                .filter(|s| looks_like_literal_secret(s))
                .map(ToString::to_string)
        });
        return (key, None);
    }
    if looks_like_literal_secret(trimmed) {
        let stripped = trimmed
            .strip_prefix("Bearer ")
            .or_else(|| trimmed.strip_prefix("bearer "))
            .unwrap_or(trimmed)
            .trim();
        (Some(stripped.to_string()), None)
    } else {
        (None, Some(trimmed.to_string()))
    }
}

/// Asks the wizard's questions on `out` and reads the answers from `input`.
pub struct Prompter<'a> {
    pub input: &'a mut dyn BufRead,
    pub out: &'a mut dyn Write,
    /// Read secret answers from the terminal without echo. Set only when stdin is a terminal;
    /// otherwise secret answers are read from `input` like any other.
    pub secret_from_terminal: bool,
    pub color: bool,
}

impl Prompter<'_> {
    fn show_label(&mut self, label: &str, default: &str) -> io::Result<()> {
        if default.is_empty() {
            write!(self.out, "{label}: ")?;
        } else {
            write!(self.out, "{label} [{default}]: ")?;
        }
        self.out.flush()
    }

    /// The answer, or `default` for a blank one. End of input aborts the wizard.
    pub fn ask(&mut self, label: &str, default: &str) -> io::Result<String> {
        self.show_label(label, default)?;
        let mut line = String::new();
        if self.input.read_line(&mut line)? == 0 {
            return Err(aborted());
        }
        Ok(answer_or_default(&line, default))
    }

    /// [`Prompter::ask`] for an answer that may be a secret: not echoed on a terminal.
    pub fn ask_secret(&mut self, label: &str, default: &str) -> io::Result<String> {
        if !self.secret_from_terminal {
            return self.ask(label, default);
        }
        self.show_label(label, default)?;
        let line = read_hidden_line(self.out)?;
        Ok(answer_or_default(&line, default))
    }

    /// Ask until `parse` accepts the answer, saying what was wrong with each rejected one.
    pub fn ask_valid<T>(
        &mut self,
        label: &str,
        default: &str,
        parse: impl Fn(&str) -> Result<T, String>,
    ) -> io::Result<T> {
        loop {
            let answer = self.ask(label, default)?;
            match parse(&answer) {
                Ok(value) => return Ok(value),
                Err(problem) => {
                    writeln!(self.out, "   {} {problem}", style::amber(self.color, "✗"))?
                }
            }
        }
    }

    /// A yes/no question; a blank answer is `default_yes`.
    pub fn confirm(&mut self, label: &str, default_yes: bool) -> io::Result<bool> {
        let default = if default_yes { "y" } else { "n" };
        self.ask_valid(label, default, |answer| {
            match answer.trim().to_ascii_lowercase().as_str() {
                "y" | "yes" => Ok(true),
                "n" | "no" => Ok(false),
                other => Err(format!("answer y or n, not `{other}`")),
            }
        })
    }

    /// Say what an API key answer was taken as, without showing a pasted key.
    fn describe_auth(
        &mut self,
        section: &str,
        answer: &str,
        key: Option<&str>,
        env_name: Option<&str>,
    ) -> io::Result<()> {
        let note = if key.is_some() && answer.trim() != "<saved inline key>" {
            format!("Detected literal API key — saving as `{section}.api_key` with chmod 600.")
        } else if let Some(name) = env_name {
            let unset = is_valid_env_var_name(name)
                && std::env::var(name).map_or(true, |v| v.trim().is_empty());
            if unset {
                format!(
                    "Using environment variable `{name}` — it is not set in this shell; export it before using taskvoice."
                )
            } else {
                format!("Using environment variable `{name}`.")
            }
        } else {
            return Ok(());
        };
        writeln!(self.out, "   {}", style::dim(self.color, &note))
    }
}

fn answer_or_default(line: &str, default: &str) -> String {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        default.to_string()
    } else {
        trimmed.to_string()
    }
}

fn aborted() -> io::Error {
    io::Error::new(
        io::ErrorKind::UnexpectedEof,
        "aborted onboarding on EOF (no changes written)",
    )
}

/// Read one line from the terminal in raw mode, so the typed or pasted text is not echoed.
/// Enter ends the line, Backspace deletes, Ctrl+U clears, Ctrl+C or Ctrl+D aborts.
fn read_hidden_line(out: &mut dyn Write) -> io::Result<String> {
    use crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
    use crossterm::terminal;

    struct RawMode;
    impl Drop for RawMode {
        fn drop(&mut self) {
            let _ = terminal::disable_raw_mode();
        }
    }

    terminal::enable_raw_mode()?;
    let raw_mode = RawMode;
    let mut line = String::new();
    let outcome = loop {
        let Event::Key(key) = event::read()? else {
            continue;
        };
        if key.kind == KeyEventKind::Release {
            continue;
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Enter => break Ok(()),
            KeyCode::Char('c' | 'd') if ctrl => break Err(aborted()),
            KeyCode::Char('u') if ctrl => line.clear(),
            KeyCode::Backspace => {
                line.pop();
            }
            KeyCode::Char(c) if !ctrl => line.push(c),
            _ => {}
        }
    };
    drop(raw_mode);
    writeln!(out)?;
    outcome.map(|()| line)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::io::Cursor;
    use tempfile::TempDir;

    fn no_devices() -> Vec<String> {
        Vec::new()
    }

    fn two_devices() -> Vec<String> {
        vec!["Built-in Microphone".into(), "USB Headset".into()]
    }

    fn environment(tmp: &TempDir, in_kitty: bool) -> InitEnvironment {
        InitEnvironment {
            in_kitty,
            taskwarrior: TaskwarriorClient::with_isolated_store(
                tmp.path().join("no-such-task"),
                &tmp.path().join("taskrc"),
                &tmp.path().join("data"),
            ),
            input_devices: no_devices,
        }
    }

    /// Run the wizard on `script` and return its result and everything it printed.
    fn run_scripted(
        config: &Path,
        env: &InitEnvironment,
        script: &str,
    ) -> (anyhow::Result<()>, String) {
        let mut input = Cursor::new(script.as_bytes().to_vec());
        let mut out = Vec::new();
        let result = {
            let mut prompter = Prompter {
                input: &mut input,
                out: &mut out,
                secret_from_terminal: false,
                color: false,
            };
            run_init_with(config, &mut prompter, env)
        };
        (result, String::from_utf8(out).unwrap())
    }

    /// Answers for a fresh config with no devices, outside Kitty: every default, then a key.
    const DEFAULTS_SCRIPT: &str = "\n\nsk-pasted-test-key\n\n\n\n\n\n";

    #[test]
    fn classify_auth_routes_env_vars_and_literal_keys_cleanly() {
        assert_eq!(
            classify_auth_input("OPENAI_API_KEY", None, None),
            (None, Some("OPENAI_API_KEY".into()))
        );
        assert_eq!(
            classify_auth_input("sk-abc123xyz", None, None),
            (Some("sk-abc123xyz".into()), None)
        );
        assert_eq!(
            classify_auth_input("Bearer sk-abc123xyz", None, None),
            (Some("sk-abc123xyz".into()), None)
        );
        assert_eq!(
            classify_auth_input("none", Some("sk-old"), None),
            (None, None)
        );
        assert_eq!(
            classify_auth_input("<saved inline key>", None, Some("sk-migrated")),
            (Some("sk-migrated".into()), None)
        );
    }

    #[test]
    fn run_init_refuses_to_clobber_malformed_existing_config() {
        let dir = tempfile::TempDir::new().unwrap();
        let broken = dir.path().join("config.toml");
        fs::write(&broken, "[asr\napi_key = \"sk-keep-me\"\n").unwrap();
        let err = run_init(Some(&broken), false).unwrap_err();
        assert!(
            err.to_string()
                .contains("Refusing to overwrite malformed config"),
            "unexpected err: {err}"
        );
        assert!(
            fs::read_to_string(&broken).unwrap().contains("sk-keep-me"),
            "malformed config must not be overwritten"
        );
    }

    #[test]
    fn kitty_questions_are_skipped_outside_kitty_and_missing_taskwarrior_is_reported() {
        let tmp = TempDir::new().unwrap();
        let config = tmp.path().join("config.toml");
        let (result, out) = run_scripted(&config, &environment(&tmp, false), DEFAULTS_SCRIPT);
        result.unwrap();

        assert!(!out.contains("Kitty overlay exit mode"), "{out}");
        assert!(!out.contains("kitty.conf"), "{out}");
        assert!(out.contains("4. Workflow Preferences\n"), "{out}");
        assert!(out.contains("Taskwarrior (`task`) was not found"), "{out}");
        assert!(out.contains("brew install task"), "{out}");
        assert!(out.contains("Continuing with the setup"), "{out}");
        let saved = Config::load_from_file(&config).unwrap();
        assert_eq!(saved.asr.api_key.as_deref(), Some("sk-pasted-test-key"));
        assert_eq!(saved.llm.base_url, Config::default().llm.base_url);
    }

    #[test]
    fn kitty_questions_are_asked_inside_kitty() {
        let tmp = TempDir::new().unwrap();
        let config = tmp.path().join("config.toml");
        // Defaults, then the overlay mode and "no" to appending to kitty.conf.
        let script = format!("{DEFAULTS_SCRIPT}pause\nn\n");
        let (result, out) = run_scripted(&config, &environment(&tmp, true), &script);
        result.unwrap();
        assert!(out.contains("Kitty overlay exit mode"), "{out}");
        assert!(out.contains("kitty.conf? [y/N]"), "{out}");
        let saved = Config::load_from_file(&config).unwrap();
        assert_eq!(saved.ui.overlay_exit, OverlayExit::Pause);
    }

    #[test]
    fn invalid_urls_and_device_numbers_are_asked_again() {
        let tmp = TempDir::new().unwrap();
        let config = tmp.path().join("config.toml");
        let mut env = environment(&tmp, false);
        env.input_devices = two_devices;
        let script = "localhost:8081/v1\nftp://asr.example/v1\nhttps://asr.example/v1\n\nnone\n\n\
                      not a url\nhttp://127.0.0.1:8080/v1\n\nnone\n7\n2\n\n";
        let (result, out) = run_scripted(&config, &env, script);
        result.unwrap();

        assert_eq!(
            out.matches("is not an http:// or https:// URL").count(),
            3,
            "{out}"
        );
        assert!(out.contains("there is no device 7"), "{out}");
        let saved = Config::load_from_file(&config).unwrap();
        assert_eq!(saved.asr.base_url, "https://asr.example/v1");
        assert_eq!(saved.llm.base_url, "http://127.0.0.1:8080/v1");
        assert_eq!(saved.audio.device.as_deref(), Some("USB Headset"));
    }

    #[test]
    fn declining_to_rewrite_an_existing_config_leaves_it_byte_identical() {
        let tmp = TempDir::new().unwrap();
        let config = tmp.path().join("config.toml");
        let original = "# my endpoints\n[asr]\nbase_url = \"http://10.0.0.5:8081/v1\" # GPU box\n\n[custom]\nkept = true\n";
        fs::write(&config, original).unwrap();

        for answer in ["\n", "n\n", "maybe\nno\n"] {
            let (result, out) = run_scripted(&config, &environment(&tmp, false), answer);
            result.unwrap();
            assert!(
                out.contains(
                    "comments, key order and any keys taskvoice does not know are dropped"
                ),
                "{out}"
            );
            assert!(out.contains("Rewrite it? [y/N]"), "{out}");
            assert!(out.contains("No changes written."), "{out}");
            assert!(!out.contains("1. Speech-to-Text"), "{out}");
            assert_eq!(fs::read_to_string(&config).unwrap(), original);
        }

        // Agreeing goes on to the questions, with the file's values as defaults.
        let script = format!("y\n{DEFAULTS_SCRIPT}");
        let (result, out) = run_scripted(&config, &environment(&tmp, false), &script);
        result.unwrap();
        assert!(
            out.contains("ASR base URL [http://10.0.0.5:8081/v1]"),
            "{out}"
        );
    }

    #[test]
    fn end_of_input_aborts_without_writing() {
        let tmp = TempDir::new().unwrap();
        let config = tmp.path().join("config.toml");
        let (result, _) = run_scripted(&config, &environment(&tmp, false), "\n\n");
        let err = result.unwrap_err();
        assert!(err.to_string().contains("no changes written"), "{err}");
        assert!(!config.exists());
    }

    #[test]
    fn secret_answers_fall_back_to_a_plain_read_without_a_terminal() {
        let mut input = Cursor::new(b"  sk-typed-secret  \n\n".to_vec());
        let mut out = Vec::new();
        let mut prompter = Prompter {
            input: &mut input,
            out: &mut out,
            secret_from_terminal: false,
            color: false,
        };
        assert_eq!(
            prompter.ask_secret("API key", "OPENAI_API_KEY").unwrap(),
            "sk-typed-secret"
        );
        assert_eq!(
            prompter.ask_secret("API key", "OPENAI_API_KEY").unwrap(),
            "OPENAI_API_KEY",
            "a blank answer keeps the default"
        );
        assert_eq!(
            prompter.ask_secret("API key", "").unwrap_err().kind(),
            io::ErrorKind::UnexpectedEof
        );
        let shown = String::from_utf8(out).unwrap();
        assert_eq!(
            shown.matches("API key [OPENAI_API_KEY]: ").count(),
            2,
            "{shown}"
        );
    }
}
