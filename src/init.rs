//! `taskvoice init`: the interactive setup wizard that writes `config.toml`.
//!
//! It checks that Taskwarrior is installed and has its configuration file (offering to let
//! `task` create it), then asks how you will capture (voice and typed text, typed text only, or
//! coding agents only). For each server it needs it offers the servers answering on this
//! computer with their models, presets for common local and cloud providers, and any other
//! address; then the model, the key (kept for that server only) and a connection test that
//! sends no text of yours (see the `servers` submodule). Then the microphone, the finding tag
//! and, inside Kitty, the overlay settings. A summary comes last, and nothing is written before
//! you confirm it.
//!
//! <kbd>Esc</kbd> goes back a question and <kbd>Ctrl</kbd>+<kbd>C</kbd> cancels; either way an
//! existing file stays as it was. Saving goes through [`ConfigDocument`] (owner-only `0600`):
//! only settings whose value changed are written, so a new file holds just what differs from
//! the defaults, and an existing file keeps its comments, order and unknown keys. A file that
//! does not parse is never touched. Questions and answers use [`Prompter`], so tests drive the
//! wizard with in-memory buffers.

mod prompter;
mod servers;

use std::io::{self, IsTerminal};
use std::path::Path;

use crate::audio::list_input_devices;
use crate::config::{
    Config, ConfigDocument, OverlayExit, ProviderSection, default_config_path,
    is_valid_env_var_name, looks_like_literal_secret, replace_provider_url, shown_model,
};
use crate::http::diagnostic_origin;
use crate::install;
use crate::kitty;
use crate::taskwarrior::{TASK_BIN_ENV, TaskwarriorClient, TaskwarriorError};
use crate::ui::{sanitize_display_text, style};

pub use prompter::Prompter;
use prompter::aborted;
pub use servers::LocalServer;
use servers::{Found, Models, PRESETS, TestResult};

/// What `init` needs from its surroundings, so tests can stand in for them.
pub struct InitEnvironment {
    /// Running inside Kitty: only then are the Kitty questions asked.
    pub in_kitty: bool,
    /// The Taskwarrior binary `init` checks for at the start.
    pub taskwarrior: TaskwarriorClient,
    /// Lists the microphone input devices (called once, at the microphone step).
    pub input_devices: fn() -> Vec<String>,
    /// Addresses on this computer to look for servers at.
    pub local_servers: Vec<LocalServer>,
    /// Lets Taskwarrior create its configuration file on the terminal; true when it is ready.
    pub initialize_taskwarrior: fn(&TaskwarriorClient) -> io::Result<bool>,
    /// The coding agents whose command is on `PATH`, as `(name, install target)`.
    pub agents_on_path: fn() -> Vec<(&'static str, &'static str)>,
}

/// Run the setup wizard (`taskvoice init`) on the terminal, writing `explicit_config` or the
/// default config path. An API key can be given as the name of an environment variable or pasted
/// inline; either way the file is written with mode `0600`. Inside Kitty it also offers to append
/// the overlay keybindings to `kitty.conf`.
pub async fn run_init(explicit_config: Option<&Path>, color: bool) -> anyhow::Result<()> {
    let config_path = match explicit_config {
        Some(p) => p.to_path_buf(),
        None => default_config_path()?,
    };
    let stdin = io::stdin();
    if !(stdin.is_terminal() && io::stdout().is_terminal()) {
        anyhow::bail!(
            "`taskvoice init` asks questions, so it needs a terminal; `taskvoice config set SETTING VALUE` changes one setting without one"
        );
    }
    let mut input = io::BufReader::new(stdin);
    let mut output = io::stdout();
    let mut prompter = Prompter {
        input: &mut input,
        out: &mut output,
        terminal: true,
        color,
    };
    let env = InitEnvironment {
        in_kitty: kitty::is_kitty(),
        taskwarrior: TaskwarriorClient::default(),
        input_devices: list_input_devices,
        local_servers: servers::default_local_servers(),
        initialize_taskwarrior: |tw| Ok(tw.run_first_time_setup()? && tw.check_ready().is_ok()),
        agents_on_path: install::agents_on_path,
    };
    run_init_with(&config_path, &mut prompter, &env).await
}

/// How the user will capture, which decides the servers the wizard asks about.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    Voice,
    Typed,
    Agents,
}

/// A server picked at a server question.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Choice {
    /// One of the servers found on this computer (index into `Draft::found`).
    Found(usize),
    /// The language model's server, for speech-to-text.
    SameAsLlm,
    /// The address already set.
    Keep,
    /// One of [`PRESETS`].
    Preset(usize),
    /// An address the user types.
    Other,
}

/// One question of the wizard.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Step {
    Taskwarrior,
    Mode,
    Server(ProviderSection),
    Address(ProviderSection),
    Model(ProviderSection),
    Key(ProviderSection),
    Test(ProviderSection),
    Language,
    Microphone,
    FindingTag,
    KittyExit,
    KittyKeys,
    Summary,
}

/// Where to go after a step.
enum Nav {
    /// To this step; the current one asked something, so Esc can come back to it.
    Next(Step),
    /// To this step; the current one asked nothing, so Esc skips over it.
    Pass(Step),
    Back,
    /// Back to an earlier step, forgetting the ones after it.
    Rewind(Step),
    Save,
    Discard,
}

/// A value per server.
#[derive(Debug, Default, Clone)]
struct PerServer<T> {
    asr: T,
    llm: T,
}

impl<T> PerServer<T> {
    fn get(&self, s: ProviderSection) -> &T {
        match s {
            ProviderSection::Asr => &self.asr,
            ProviderSection::Llm => &self.llm,
        }
    }

    fn get_mut(&mut self, s: ProviderSection) -> &mut T {
        match s {
            ProviderSection::Asr => &mut self.asr,
            ProviderSection::Llm => &mut self.llm,
        }
    }
}

/// The answers so far.
struct Draft {
    /// Snapshot of the config as loaded before the wizard ran, so backing up with Esc and
    /// switching modes or leaving a preset never saves abandoned edits.
    initial_cfg: Config,
    cfg: Config,
    mode: Mode,
    found: Option<Vec<Found>>,
    choice: PerServer<Option<Choice>>,
    tests: PerServer<Option<TestResult>>,
    /// Whether the file has an `[asr]` / `[llm]` table.
    configured: PerServer<bool>,
    taskwarrior_needs_setup: bool,
    initialize_taskwarrior: bool,
    install_kitty: bool,
}

/// The address, key settings and model of one server.
struct Fields<'a> {
    url: &'a mut String,
    key: &'a mut Option<String>,
    env: &'a mut Option<String>,
    model: &'a mut String,
}

fn fields(cfg: &mut Config, s: ProviderSection) -> Fields<'_> {
    match s {
        ProviderSection::Asr => Fields {
            url: &mut cfg.asr.base_url,
            key: &mut cfg.asr.api_key,
            env: &mut cfg.asr.api_key_env,
            model: &mut cfg.asr.model,
        },
        ProviderSection::Llm => Fields {
            url: &mut cfg.llm.base_url,
            key: &mut cfg.llm.api_key,
            env: &mut cfg.llm.api_key_env,
            model: &mut cfg.llm.model,
        },
    }
}

/// [`run_init`] with the config path, terminal and environment given explicitly.
pub async fn run_init_with(
    config_path: &Path,
    p: &mut Prompter<'_>,
    env: &InitEnvironment,
) -> anyhow::Result<()> {
    let color = p.color;
    // An empty file has nothing to keep, so it is set up like a new one.
    let existing_file = std::fs::metadata(config_path).is_ok_and(|meta| meta.len() > 0);
    let mut document = match ConfigDocument::open(config_path) {
        Ok(document) => document,
        Err(err) => {
            // `{:#}` keeps the I/O cause, which `ConfigError` reports as its source.
            let err = anyhow::Error::from(err);
            anyhow::bail!(
                "{err:#}\nRefusing to overwrite malformed config automatically — fix the syntax error or move {} aside before running `taskvoice init`.",
                config_path.display()
            );
        }
    };
    let cfg = document.settings().clone();

    writeln!(p.out, "{}", style::cyan(color, "◆ taskvoice init — setup"))?;
    writeln!(
        p.out,
        "  {}\n",
        style::muted(color, &format!("Config path: {}", config_path.display()))
    )?;

    if existing_file {
        p.say(
            "This file already exists. Saving changes only the settings you answer differently; its comments and other settings stay as they are.",
            style::amber,
        )?;
        if p.confirm("   Update it? [y/N]", false)? != Some(true) {
            writeln!(p.out, "No changes written.")?;
            return Ok(());
        }
        writeln!(p.out)?;
    }

    let taskwarrior_needs_setup = report_taskwarrior(p, &env.taskwarrior)?;
    p.say(
        "Enter keeps the value in [brackets] · Esc goes back · Ctrl+C cancels without saving",
        style::muted,
    )?;

    let configured = PerServer {
        asr: document.contains("asr"),
        llm: document.contains("llm"),
    };
    let mode = if configured.llm && !configured.asr {
        Mode::Typed
    } else {
        Mode::Voice
    };
    let initial_cfg = cfg.clone();
    let mut wizard = Wizard {
        p,
        env,
        d: Draft {
            initial_cfg,
            cfg,
            mode,
            found: None,
            choice: PerServer::default(),
            tests: PerServer::default(),
            configured,
            taskwarrior_needs_setup,
            initialize_taskwarrior: false,
            install_kitty: false,
        },
    };
    let first = if taskwarrior_needs_setup {
        Step::Taskwarrior
    } else {
        Step::Mode
    };
    if !wizard.run(first).await? {
        writeln!(wizard.p.out, "No changes written.")?;
        return Ok(());
    }
    if crate::shutdown::termination_requested() {
        return Err(aborted().into());
    }
    wizard.restore_excluded_sections();
    let Wizard { p, d, .. } = wizard;

    document.update(&d.cfg);
    document.save()?;
    writeln!(
        p.out,
        "\n{} Saved {}",
        style::green(color, "✓"),
        config_path.display()
    )?;
    if d.install_kitty && !crate::shutdown::termination_requested() {
        let msg = install::install_kitty(true)?;
        writeln!(p.out, "{msg}")?;
    }
    if d.initialize_taskwarrior && !crate::shutdown::termination_requested() {
        writeln!(
            p.out,
            "\nTaskwarrior asks next whether to create its configuration file: answer yes."
        )?;
        p.out.flush()?;
        match (env.initialize_taskwarrior)(&env.taskwarrior) {
            Ok(true) => writeln!(p.out, "{} Taskwarrior is ready.", style::green(color, "✓"))?,
            _ => writeln!(
                p.out,
                "{} Taskwarrior is not set up yet: run `task` once and answer yes.",
                style::amber(color, "!")
            )?,
        }
    }
    next_steps(p, env, d.mode)?;
    Ok(())
}

/// What to try once the file is saved.
fn next_steps(p: &mut Prompter<'_>, env: &InitEnvironment, mode: Mode) -> io::Result<()> {
    let color = p.color;
    writeln!(p.out, "\n{}", style::white_bold(color, "Next"))?;
    match mode {
        Mode::Voice => {
            writeln!(
                p.out,
                "   Check everything, the microphone too:  {}",
                style::cyan(color, "taskvoice doctor")
            )?;
            writeln!(
                p.out,
                "   Then record a capture:                 {}",
                style::cyan(color, "taskvoice")
            )?;
        }
        Mode::Typed => writeln!(
            p.out,
            "   Try a typed capture:  {}",
            style::cyan(color, "taskvoice text \"email the reviewers by Friday\"")
        )?,
        Mode::Agents => {}
    }
    let agents = (env.agents_on_path)();
    if agents.is_empty() {
        if mode == Mode::Agents {
            writeln!(
                p.out,
                "   Connect a coding agent:  {}",
                style::cyan(color, "taskvoice install claude")
            )?;
            writeln!(
                p.out,
                "   {}",
                style::muted(
                    color,
                    "(or codex, gemini, cursor, vscode, zed, claude-desktop, agy)"
                )
            )?;
        }
    } else {
        for (name, target) in agents {
            writeln!(
                p.out,
                "   Connect {name}:  {}",
                style::cyan(color, &format!("taskvoice install {target}"))
            )?;
        }
    }
    p.say(
        "More: `taskvoice install shell`, `install hotkey`, `install kitty`, `install tmux`.",
        style::muted,
    )
}

struct Wizard<'w, 'p> {
    p: &'w mut Prompter<'p>,
    env: &'w InitEnvironment,
    d: Draft,
}

impl Wizard<'_, '_> {
    /// Ask from `first` until the summary; true to save.
    async fn run(&mut self, first: Step) -> io::Result<bool> {
        let mut history: Vec<Step> = Vec::new();
        let mut step = first;
        loop {
            if crate::shutdown::termination_requested() {
                return Err(aborted());
            }
            match self.step(step).await? {
                Nav::Next(next) => {
                    history.push(step);
                    step = next;
                }
                Nav::Pass(next) => step = next,
                Nav::Back => match history.pop() {
                    Some(previous) => step = previous,
                    None => writeln!(
                        self.p.out,
                        "   This is the first question; Ctrl+C cancels without saving."
                    )?,
                },
                Nav::Rewind(target) => {
                    while let Some(previous) = history.pop() {
                        if previous == target {
                            break;
                        }
                    }
                    step = target;
                }
                Nav::Save => return Ok(true),
                Nav::Discard => return Ok(false),
            }
        }
    }

    async fn step(&mut self, step: Step) -> io::Result<Nav> {
        match step {
            Step::Taskwarrior => self.taskwarrior(),
            Step::Mode => self.mode(),
            Step::Server(s) => self.server(s).await,
            Step::Address(s) => self.address(s),
            Step::Model(s) => self.model(s),
            Step::Key(s) => self.key(s),
            Step::Test(s) => self.test(s).await,
            Step::Language => self.language(),
            Step::Microphone => self.microphone(),
            Step::FindingTag => self.finding_tag(),
            Step::KittyExit => self.kitty_exit(),
            Step::KittyKeys => self.kitty_keys(),
            Step::Summary => self.summary(),
        }
    }

    fn heading(&mut self, text: &str) -> io::Result<()> {
        writeln!(self.p.out, "\n{}", style::white_bold(self.p.color, text))
    }

    fn note(&mut self, text: &str) -> io::Result<()> {
        self.p.say(text, style::muted)
    }

    fn taskwarrior(&mut self) -> io::Result<Nav> {
        self.note("Taskwarrior can create it after saving; it asks you first.")?;
        let Some(yes) = self.p.confirm(
            "   Let Taskwarrior create its configuration file? [Y/n]",
            true,
        )?
        else {
            return Ok(Nav::Back);
        };
        self.d.initialize_taskwarrior = yes;
        Ok(Nav::Next(Step::Mode))
    }

    fn mode(&mut self) -> io::Result<Nav> {
        self.heading("How will you capture?")?;
        let options = [
            "Voice and typed text (speech-to-text and a language model)".to_string(),
            "Typed text only (a language model)".to_string(),
            "Coding agents only (no servers needed)".to_string(),
        ];
        let modes = [Mode::Voice, Mode::Typed, Mode::Agents];
        let default = modes.iter().position(|m| *m == self.d.mode).unwrap_or(0);
        let Some(i) = self.p.choose("   Choice", &options, default)? else {
            return Ok(Nav::Back);
        };
        self.d.mode = modes[i];
        Ok(Nav::Next(match self.d.mode {
            Mode::Agents => Step::FindingTag,
            _ => Step::Server(ProviderSection::Llm),
        }))
    }

    /// The servers found on this computer, searched for the first time they are needed.
    async fn found(&mut self) -> io::Result<Vec<Found>> {
        if self.d.found.is_none() {
            self.note("Looking for servers on this computer…")?;
            self.p.out.flush()?;
            self.d.found = Some(servers::discover(&self.env.local_servers).await);
        }
        Ok(self.d.found.clone().unwrap_or_default())
    }

    async fn server(&mut self, s: ProviderSection) -> io::Result<Nav> {
        match s {
            ProviderSection::Llm => {
                self.heading("Language model (OpenAI-compatible chat)")?;
                self.note("It turns what you say or type into task changes.")?;
            }
            ProviderSection::Asr => {
                self.heading("Speech-to-text (OpenAI-compatible transcription)")?;
                self.note("It turns your recordings into words.")?;
            }
        }
        let found = self.found().await?;
        if found.is_empty() {
            self.note("No server answers on this computer's usual ports.")?;
        }
        let mut options: Vec<(String, Choice)> = Vec::new();
        let current_url = fields(&mut self.d.cfg, s).url.clone();
        if *self.d.configured.get(s) || self.d.choice.get(s).is_some() {
            options.push((
                format!(
                    "Keep the current server ({})",
                    diagnostic_origin(&current_url)
                ),
                Choice::Keep,
            ));
        }
        for (i, server) in found.iter().enumerate() {
            options.push((server.describe(), Choice::Found(i)));
        }
        if s == ProviderSection::Asr {
            options.push((
                format!(
                    "The language model's server ({})",
                    diagnostic_origin(&self.d.cfg.llm.base_url)
                ),
                Choice::SameAsLlm,
            ));
        }
        for (i, preset) in PRESETS.iter().enumerate() {
            let running = found
                .iter()
                .any(|f| f.base_url.trim_end_matches('/') == preset.base_url);
            if preset.model(s).is_none() || running {
                continue;
            }
            let host = servers::host_and_port(preset.base_url);
            let where_ = if preset.cloud {
                format!("cloud, {host}")
            } else {
                format!("not running, {host}")
            };
            options.push((format!("{} ({where_})", preset.label), Choice::Preset(i)));
        }
        options.push((
            "Another server (enter its address)".to_string(),
            Choice::Other,
        ));

        let default = self
            .d
            .choice
            .get(s)
            .and_then(|c| options.iter().position(|(_, o)| *o == c))
            .unwrap_or(0);
        let labels: Vec<String> = options.iter().map(|(label, _)| label.clone()).collect();
        let Some(i) = self.p.choose("   Server", &labels, default)? else {
            return Ok(Nav::Back);
        };
        let choice = options[i].1;
        let llm_url = self.d.cfg.llm.base_url.clone();
        let llm_key = self.d.cfg.llm.api_key.clone();
        let llm_env = self.d.cfg.llm.api_key_env.clone();
        let next_url = match choice {
            Choice::Found(k) => Some(found[k].base_url.clone()),
            Choice::SameAsLlm => Some(llm_url),
            Choice::Preset(k) => Some(PRESETS[k].base_url.to_string()),
            Choice::Keep | Choice::Other => None,
        };
        if let Some(next_url) = next_url {
            let f = fields(&mut self.d.cfg, s);
            let had_key = f.key.is_some() || f.env.is_some();
            let changed = replace_provider_url(f.url, next_url, f.key, f.env);
            // The provider's own model for this. A server that stays the same keeps its model,
            // unless the preset itself was chosen.
            let preset = match choice {
                Choice::Preset(k) => Some(&PRESETS[k]),
                Choice::SameAsLlm if changed => servers::preset_at(f.url),
                _ => None,
            };
            if let Some(model) = preset.and_then(|preset| preset.model(s)) {
                *f.model = model.to_string();
            }
            if choice == Choice::SameAsLlm {
                // Step::Key(Asr) is skipped for SameAsLlm, so always mirror the current LLM key.
                *f.key = llm_key;
                *f.env = llm_env;
            } else if changed && had_key {
                self.note("The server changed, so the key saved for the old one is not used.")?;
            }
        }
        match (choice, s) {
            (Choice::Preset(k), ProviderSection::Llm) => {
                // Only what the provider documents: its way to turn thinking off, and no
                // `chat_template_kwargs`, which some cloud servers refuse.
                let preset = PRESETS[k];
                self.d.cfg.llm.reasoning_effort = preset.reasoning_effort.map(str::to_string);
                if preset.cloud {
                    self.d.cfg.llm.disable_thinking = false;
                } else {
                    self.d.cfg.llm.disable_thinking = self.d.initial_cfg.llm.disable_thinking;
                }
            }
            (_, ProviderSection::Llm) => {
                // Leaving a cloud/local preset via Esc restores the baseline thinking fields.
                self.d.cfg.llm.reasoning_effort = self.d.initial_cfg.llm.reasoning_effort.clone();
                self.d.cfg.llm.disable_thinking = self.d.initial_cfg.llm.disable_thinking;
            }
            (Choice::Preset(k), ProviderSection::Asr) => {
                self.d.cfg.asr.send_prompt = PRESETS[k].send_prompt;
            }
            (Choice::SameAsLlm, ProviderSection::Asr) => {
                self.d.cfg.asr.send_prompt = servers::preset_at(&self.d.cfg.asr.base_url)
                    .map_or(self.d.initial_cfg.asr.send_prompt, |p| p.send_prompt);
            }
            (_, ProviderSection::Asr) => {
                self.d.cfg.asr.send_prompt = self.d.initial_cfg.asr.send_prompt;
            }
        }
        *self.d.choice.get_mut(s) = Some(choice);
        *self.d.tests.get_mut(s) = None;
        Ok(Nav::Next(if choice == Choice::Other {
            Step::Address(s)
        } else {
            Step::Model(s)
        }))
    }

    fn address(&mut self, s: ProviderSection) -> io::Result<Nav> {
        let url = fields(&mut self.d.cfg, s).url.clone();
        // Keep credentials embedded in old URLs out of wizard output.
        let origin = diagnostic_origin(&url);
        let default = if ["/v1", "/v1/", "/", ""]
            .iter()
            .any(|suffix| url == format!("{origin}{suffix}"))
        {
            url.clone()
        } else {
            format!("saved address at {origin}")
        };
        let Some(next) = self.p.ask_valid("   Server address", &default, |answer| {
            parse_endpoint_url(if answer == default { &url } else { answer })
        })?
        else {
            return Ok(Nav::Back);
        };
        let f = fields(&mut self.d.cfg, s);
        let had_key = f.key.is_some() || f.env.is_some();
        if replace_provider_url(f.url, next, f.key, f.env) && had_key {
            self.note(
                "The server changed. Enter a key for this server or leave it blank for no saved key.",
            )?;
        }
        Ok(Nav::Next(Step::Model(s)))
    }

    /// The models the chosen server listed, if it was found on this computer.
    fn listed_models(&self, s: ProviderSection) -> Option<Vec<String>> {
        let url = match s {
            ProviderSection::Asr => &self.d.cfg.asr.base_url,
            ProviderSection::Llm => &self.d.cfg.llm.base_url,
        };
        self.d
            .found
            .as_deref()?
            .iter()
            .find(|f| f.base_url.trim_end_matches('/') == url.trim_end_matches('/'))
            .and_then(|f| match &f.models {
                Models::Listed(ids) if !ids.is_empty() => Some(ids.clone()),
                _ => None,
            })
    }

    fn model(&mut self, s: ProviderSection) -> io::Result<Nav> {
        const SHOWN: usize = 12;
        let current = fields(&mut self.d.cfg, s).model.clone();
        let chosen = match self.listed_models(s) {
            Some(ids) => {
                let ordered = servers::order_for(s, &ids);
                let shown = &ordered[..ordered.len().min(SHOWN)];
                for (i, id) in shown.iter().enumerate() {
                    writeln!(self.p.out, "   [{}] {id}", i + 1)?;
                }
                if ordered.len() > SHOWN {
                    self.note(&format!(
                        "…and {} more; type a name to use one of them.",
                        ordered.len() - SHOWN
                    ))?;
                }
                let default = shown
                    .iter()
                    .position(|id| *id == current)
                    .map_or_else(|| "1".to_string(), |i| (i + 1).to_string());
                self.p
                    .ask_valid("   Model (number or name)", &default, |answer| match answer
                        .trim()
                        .parse::<usize>(
                    ) {
                        Ok(n) if (1..=shown.len()).contains(&n) => Ok(shown[n - 1].clone()),
                        Ok(_) => Err(format!(
                            "enter a number from 1 to {}, or a model name",
                            shown.len()
                        )),
                        Err(_) => parse_non_empty(answer),
                    })?
            }
            // A key pasted here earlier is not offered (or shown) again.
            None => self.p.ask_valid(
                "   Model",
                if shown_model(&current) == current {
                    &current
                } else {
                    ""
                },
                parse_non_empty,
            )?,
        };
        let Some(model) = chosen else {
            return Ok(Nav::Back);
        };
        *fields(&mut self.d.cfg, s).model = model;
        let found_without_key = match *self.d.choice.get(s) {
            Some(Choice::Found(k)) => self
                .d
                .found
                .as_ref()
                .is_some_and(|f| f[k].models != Models::NeedsKey),
            _ => false,
        };
        let same_as_llm = *self.d.choice.get(s) == Some(Choice::SameAsLlm);
        Ok(Nav::Next(if found_without_key || same_as_llm {
            Step::Test(s)
        } else {
            Step::Key(s)
        }))
    }

    fn key(&mut self, s: ProviderSection) -> io::Result<Nav> {
        let suggested = match *self.d.choice.get(s) {
            Some(Choice::Preset(k)) => PRESETS[k].key_env,
            _ => None,
        };
        let f = fields(&mut self.d.cfg, s);
        let (key, env_name) = (f.key.clone(), f.env.clone());
        let Some(answer) = ask_auth(self.p, s, key.as_deref(), env_name.as_deref(), suggested)?
        else {
            return Ok(Nav::Back);
        };
        let f = fields(&mut self.d.cfg, s);
        (*f.key, *f.env) = answer;
        Ok(Nav::Next(Step::Test(s)))
    }

    async fn test(&mut self, s: ProviderSection) -> io::Result<Nav> {
        let next = match (s, self.d.mode) {
            (ProviderSection::Llm, Mode::Voice) => Step::Server(ProviderSection::Asr),
            (ProviderSection::Llm, _) => Step::FindingTag,
            (ProviderSection::Asr, _) => Step::Language,
        };
        let override_var = s.api_key_var();
        if std::env::var(override_var).is_ok_and(|v| !v.trim().is_empty()) {
            self.note(&format!(
                "Not tested: {override_var} is set in this shell and would be sent instead of the key you chose."
            ))?;
            *self.d.tests.get_mut(s) = Some(TestResult::Skipped(format!("{override_var} is set")));
            return Ok(Nav::Pass(next));
        }
        // A server found on this computer has answered already; anything else is contacted
        // only with the user's agreement.
        let found_here = match *self.d.choice.get(s) {
            Some(Choice::Found(_)) => true,
            Some(Choice::SameAsLlm) => matches!(self.d.choice.llm, Some(Choice::Found(_))),
            _ => false,
        };
        let origin = diagnostic_origin(fields(&mut self.d.cfg, s).url);
        if !found_here {
            let what = match s {
                ProviderSection::Asr => "one second of silence",
                ProviderSection::Llm => "a one-line test prompt",
            };
            self.note(&format!(
                "The test sends {what} to {origin} with the key you chose, and none of your text."
            ))?;
            let Some(yes) = self.p.confirm("   Test the connection now? [Y/n]", true)? else {
                return Ok(Nav::Back);
            };
            if !yes {
                *self.d.tests.get_mut(s) = Some(TestResult::Skipped("you skipped it".into()));
                return Ok(Nav::Next(next));
            }
        }
        self.note(&format!("Testing {origin}… (Ctrl+C cancels)"))?;
        self.p.out.flush()?;
        let Some(result) =
            servers::run_test(&self.d.cfg, s, crate::shutdown::termination_requested).await
        else {
            return Err(aborted());
        };
        *self.d.tests.get_mut(s) = Some(result.clone());
        match result {
            TestResult::Passed(summary) => {
                let mark = style::green(self.p.color, "✓");
                self.p.say(
                    &format!("{mark} {}", sanitize_display_text(&summary)),
                    plain,
                )?;
                Ok(if found_here {
                    Nav::Pass(next)
                } else {
                    Nav::Next(next)
                })
            }
            TestResult::Failed { summary, next_step } => {
                let mark = style::amber(self.p.color, "✗");
                self.p.say(
                    &format!("{mark} {}", sanitize_display_text(&summary)),
                    plain,
                )?;
                if let Some(step) = next_step {
                    self.note(&format!("To fix: {}", sanitize_display_text(&step)))?;
                }
                self.note("Keep them anyway, or answer n to choose the server again.")?;
                let Some(keep) = self
                    .p
                    .confirm("   Keep these settings anyway? [Y/n]", true)?
                else {
                    return Ok(Nav::Back);
                };
                Ok(if keep {
                    Nav::Next(next)
                } else {
                    Nav::Rewind(Step::Server(s))
                })
            }
            TestResult::Skipped(_) => Ok(Nav::Next(next)),
        }
    }

    fn language(&mut self) -> io::Result<Nav> {
        let mut current = self.d.cfg.asr.language.clone().unwrap_or_default();
        let asr = &self.d.cfg.asr;
        if let Some(preset) = servers::preset_at(&asr.base_url)
            && !preset.language_field
            && preset.asr_model == Some(asr.model.as_str())
        {
            let model = asr.model.clone();
            self.note(&format!(
                "{model} takes no `language` field, so leave this blank."
            ))?;
            current.clear();
        }
        let Some(lang) = self.p.ask(
            "   Spoken language (e.g. en, de; blank: detected)",
            &current,
        )?
        else {
            return Ok(Nav::Back);
        };
        self.d.cfg.asr.language = (!lang.trim().is_empty()).then(|| lang.trim().to_string());
        Ok(Nav::Next(Step::Microphone))
    }

    fn microphone(&mut self) -> io::Result<Nav> {
        self.heading("Microphone")?;
        if cfg!(not(feature = "microphone")) {
            self.note(
                "This taskvoice binary was built without microphone support (`--file`, `taskvoice text`, and MCP still work; reinstall with default features to record from a microphone).",
            )?;
            return Ok(Nav::Next(Step::FindingTag));
        }
        let devices = (self.env.input_devices)();
        if devices.is_empty() {
            writeln!(
                self.p.out,
                "   {}",
                style::amber(
                    self.p.color,
                    "No input devices found; using the system default."
                )
            )?;
            return Ok(Nav::Pass(Step::FindingTag));
        }
        for (idx, name) in devices.iter().enumerate() {
            writeln!(
                self.p.out,
                "   [{}] {}",
                idx + 1,
                sanitize_display_text(name)
            )?;
        }
        let current = self
            .d
            .cfg
            .audio
            .device
            .clone()
            .unwrap_or_else(|| "default".into());
        let Some(device) = self.p.ask_valid(
            "   Device (number, name or 'default')",
            &current,
            |answer| parse_device_choice(answer, &devices),
        )?
        else {
            return Ok(Nav::Back);
        };
        self.d.cfg.audio.device = device;
        Ok(Nav::Next(Step::FindingTag))
    }

    fn finding_tag(&mut self) -> io::Result<Nav> {
        self.heading(if self.env.in_kitty {
            "Workflow and Kitty"
        } else {
            "Workflow"
        })?;
        let current = self.d.cfg.behavior.finding_tag.clone();
        let Some(tag) = self.p.ask_valid(
            "   Tag for logged findings (e.g. finding, note)",
            &current,
            parse_tag,
        )?
        else {
            return Ok(Nav::Back);
        };
        self.d.cfg.behavior.finding_tag = tag;
        Ok(Nav::Next(if self.env.in_kitty {
            Step::KittyExit
        } else {
            Step::Summary
        }))
    }

    fn kitty_exit(&mut self) -> io::Result<Nav> {
        let current = match self.d.cfg.ui.overlay_exit {
            OverlayExit::Notify => "notify",
            OverlayExit::Pause => "pause",
            OverlayExit::Instant => "instant",
        };
        let Some(mode) = self.p.ask_valid(
            "   Kitty overlay exit mode (notify | pause | instant)",
            current,
            |answer| {
                OverlayExit::parse(answer)
                    .ok_or_else(|| format!("`{answer}` is not one of notify, pause or instant"))
            },
        )?
        else {
            return Ok(Nav::Back);
        };
        self.d.cfg.ui.overlay_exit = mode;
        Ok(Nav::Next(Step::KittyKeys))
    }

    fn kitty_keys(&mut self) -> io::Result<Nav> {
        self.note(&format!(
            "Kitty overlay keys: {}; any you already use are skipped.",
            install::kitty_keys()
        ))?;
        let Some(yes) = self.p.confirm(
            "   Append them to kitty.conf after saving? [y/N]",
            self.d.install_kitty,
        )?
        else {
            return Ok(Nav::Back);
        };
        self.d.install_kitty = yes;
        Ok(Nav::Next(Step::Summary))
    }

    /// Restore any sections excluded by the selected mode from `initial_cfg`, so edits made
    /// before pressing Esc back to `Mode` (including pasted API keys) are never silently saved.
    fn restore_excluded_sections(&mut self) {
        match self.d.mode {
            Mode::Voice => {}
            Mode::Typed => {
                self.d.cfg.asr = self.d.initial_cfg.asr.clone();
                self.d.cfg.audio = self.d.initial_cfg.audio.clone();
            }
            Mode::Agents => {
                self.d.cfg.llm = self.d.initial_cfg.llm.clone();
                self.d.cfg.asr = self.d.initial_cfg.asr.clone();
                self.d.cfg.audio = self.d.initial_cfg.audio.clone();
            }
        }
    }

    fn summary(&mut self) -> io::Result<Nav> {
        self.restore_excluded_sections();
        self.heading("Summary")?;
        let mut rows: Vec<(&str, String)> = vec![(
            "Capture",
            match self.d.mode {
                Mode::Voice => "voice and typed text",
                Mode::Typed => "typed text",
                Mode::Agents => "coding agents only",
            }
            .to_string(),
        )];
        if self.d.mode != Mode::Agents {
            rows.push(("Language model", self.describe_server(ProviderSection::Llm)));
        }
        if self.d.mode == Mode::Voice {
            rows.push(("Speech-to-text", self.describe_server(ProviderSection::Asr)));
            let device = self.d.cfg.audio.device.clone();
            rows.push((
                "Microphone",
                device.map_or_else(
                    || "system default".to_string(),
                    |d| sanitize_display_text(&d),
                ),
            ));
        }
        rows.push(("Finding tag", self.d.cfg.behavior.finding_tag.clone()));
        if self.d.install_kitty {
            rows.push(("Kitty", "append the overlay keys to kitty.conf".to_string()));
        }
        if self.d.taskwarrior_needs_setup {
            rows.push((
                "Taskwarrior",
                if self.d.initialize_taskwarrior {
                    "let `task` create its configuration file".to_string()
                } else {
                    "not set up yet (run `task` once)".to_string()
                },
            ));
        }
        for (name, value) in rows {
            self.p.say_row(name, &value)?;
        }
        let Some(save) = self.p.confirm("   Save these settings? [Y/n]", true)? else {
            return Ok(Nav::Back);
        };
        Ok(if save { Nav::Save } else { Nav::Discard })
    }

    /// `model at origin · key · test`, without the key itself.
    fn describe_server(&mut self, s: ProviderSection) -> String {
        let test = match self.d.tests.get(s) {
            Some(TestResult::Passed(_)) => "test passed".to_string(),
            Some(TestResult::Failed { .. }) => "test failed".to_string(),
            Some(TestResult::Skipped(why)) => format!("not tested ({why})"),
            None => "not tested".to_string(),
        };
        let f = fields(&mut self.d.cfg, s);
        let key = match (f.env.as_deref(), f.key.as_deref()) {
            (Some(name), _) if is_valid_env_var_name(name) && !looks_like_literal_secret(name) => {
                format!("key from ${name}")
            }
            (Some(_), _) | (None, Some(_)) => "key saved in the file".to_string(),
            (None, None) => "no key".to_string(),
        };
        format!(
            "{} at {} · {key} · {test}",
            sanitize_display_text(shown_model(f.model)),
            diagnostic_origin(f.url)
        )
    }
}

/// Text as it is, for [`Prompter::say`] with marks painted in already.
fn plain(_color: bool, text: &str) -> String {
    text.to_string()
}

/// Say whether Taskwarrior is installed and ready. A missing one does not stop the setup.
/// Returns whether Taskwarrior is installed but has no configuration file yet.
fn report_taskwarrior(p: &mut Prompter<'_>, tw: &TaskwarriorClient) -> io::Result<bool> {
    let (text, needs_setup) = match tw.version() {
        Ok(version) => {
            let at = tw
                .resolved_bin_path()
                .map(|path| format!(" at {}", path.display()))
                .unwrap_or_default();
            match tw.check_ready() {
                Ok(()) => {
                    p.say(
                        &format!("Taskwarrior: task {version}{at} (ready)"),
                        style::muted,
                    )?;
                    return Ok(false);
                }
                Err(err) if TaskwarriorClient::lacks_rc_file(&err) => (
                    format!(
                        "Taskwarrior: task {version}{at} is installed but has no configuration file yet, so it cannot save tasks."
                    ),
                    true,
                ),
                Err(err) => (
                    format!(
                        "Taskwarrior: task {version}{at} is installed but cannot read its tasks ({}). Run `task` to see why. Continuing with the setup.",
                        err.log_summary()
                    ),
                    false,
                ),
            }
        }
        Err(TaskwarriorError::NotFound { .. }) => (
            format!(
                "Taskwarrior (`task`) was not found, and taskvoice saves everything through it: install it (`brew install task` on macOS, `sudo apt install taskwarrior` on Debian/Ubuntu) or set `{TASK_BIN_ENV}` to its path. Continuing with the setup."
            ),
            false,
        ),
        Err(err) => (
            format!(
                "Taskwarrior check failed ({}). Continuing with the setup.",
                err.log_summary()
            ),
            false,
        ),
    };
    p.say(&text, style::amber)?;
    Ok(needs_setup)
}

/// An endpoint URL must be `http://` or `https://` with a host.
fn parse_endpoint_url(answer: &str) -> Result<String, String> {
    let trimmed = answer.trim();
    match reqwest::Url::parse(trimmed) {
        Ok(url) if matches!(url.scheme(), "http" | "https") && url.host_str().is_some() => {
            Ok(trimmed.to_string())
        }
        _ => Err(match crate::config::check_base_url(trimmed) {
            Err(Some(suggestion)) => {
                format!("That is not an http:// or https:// URL; did you mean {suggestion}?")
            }
            _ => "That is not an http:// or https:// URL (for example http://127.0.0.1:8080/v1)"
                .to_string(),
        }),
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
    crate::domain::sanitize_tag(answer).ok_or_else(|| {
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
            return if is_valid_env_var_name(env_name) {
                "<saved variable name>".to_string()
            } else {
                "<saved inline key>".to_string()
            };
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

/// Ask for `section`'s key: the name of a variable that holds it, or the key itself (hidden on
/// a terminal). `suggested` is the variable a provider's own tools use, offered when no key is
/// saved for this server. `None` means back.
fn ask_auth(
    p: &mut Prompter<'_>,
    section: ProviderSection,
    key: Option<&str>,
    env_name: Option<&str>,
    suggested: Option<&str>,
) -> io::Result<Option<(Option<String>, Option<String>)>> {
    let mut default = auth_prompt_default(env_name, key);
    let blank = if !default.is_empty() {
        "Enter keeps the saved key"
    } else if let Some(var) = suggested {
        default = var.to_string();
        "Enter uses that variable"
    } else {
        "Enter saves no key"
    };
    p.say(
        &format!(
            "Key: the name of an environment variable that holds it, or the key itself (not shown as you type). {blank}; 'none' removes it."
        ),
        style::muted,
    )?;
    let Some(answer) = p.ask_secret("   API key", &default)? else {
        return Ok(None);
    };
    let (new_key, new_env) = if answer == default && env_name.is_some_and(is_valid_env_var_name) {
        // A config may use both a variable and an inline fallback. Preserve both on
        // rerun, including valid lower-case variable names that happen to be unset.
        (key.map(str::to_owned), env_name.map(str::to_owned))
    } else {
        classify_auth_input(&answer, key, env_name)
    };
    describe_auth(p, section, &answer, new_key.as_deref(), new_env.as_deref())?;
    for name in [section.api_key_var(), section.base_url_var()] {
        if std::env::var(name).is_ok_and(|v| !v.trim().is_empty()) {
            writeln!(
                p.out,
                "   {name} is set and overrides file settings at runtime."
            )?;
        }
    }
    Ok(Some((new_key, new_env)))
}

/// Say what an API key answer was taken as, without showing a pasted key.
fn describe_auth(
    p: &mut Prompter<'_>,
    section: ProviderSection,
    answer: &str,
    key: Option<&str>,
    env_name: Option<&str>,
) -> io::Result<()> {
    let note = if env_name.is_some_and(looks_like_literal_secret) {
        "The saved key variable is unset. Check the variable before using taskvoice.".to_string()
    } else if key.is_some() && env_name.is_none() && answer.trim() != "<saved inline key>" {
        format!(
            "Saving the pasted key as `{}.api_key` in the config file, readable only by you.",
            section.key()
        )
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
    writeln!(p.out, "   {}", style::muted(p.color, &note))
}

#[cfg(test)]
mod tests;
