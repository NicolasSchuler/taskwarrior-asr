//! `taskvoice init`: the interactive setup wizard that writes `config.toml`.
//!
//! It checks that Taskwarrior is installed and has its configuration file (offering to let
//! `task` create it), then asks how you will capture (voice and typed text, typed text only, or
//! coding agents only). For each server it needs it offers the servers answering on this
//! computer with their models, presets for common local and cloud providers, any other address,
//! and skipping it for now (the default when nothing answers here: adding tasks by hand needs no
//! server); then the model and a connection test that sends no text of yours (see the `servers`
//! submodule). A server on this computer is tested without asking, and its key is asked for only
//! after it refused; for one elsewhere both are questions. After a failed test you choose the
//! server again, skip it or save it anyway. Then the microphone and, inside Kitty, the overlay
//! settings. A summary comes last, and nothing is written before you confirm it.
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
use crate::doctor::ServerFailure;
use crate::http::{diagnostic_origin, is_local_url};
use crate::install;
use crate::kitty;
use crate::taskwarrior::{TASK_BIN_ENV, TaskwarriorClient, TaskwarriorError};
use crate::ui::{sanitize_display_text, style};

pub use prompter::Prompter;
use prompter::{aborted, plain};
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
    /// None for now.
    Skip,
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
    Microphone,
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
    /// Left out for now, at the server question or after a failed test.
    skipped: PerServer<bool>,
    /// The key question was asked for the model chosen last.
    key_asked: PerServer<bool>,
    tests: PerServer<Option<TestResult>>,
    /// Whether the file has an `[asr]` / `[llm]` table.
    configured: PerServer<bool>,
    taskwarrior_needs_setup: bool,
    initialize_taskwarrior: bool,
    install_kitty: bool,
}

impl Draft {
    /// Whether the answers set up this server: the mode needs it and it was not skipped.
    /// Skipping the language model skips the speech server too, whose words need one.
    fn sets_up(&self, s: ProviderSection) -> bool {
        match (self.mode, s) {
            (Mode::Agents, _) | (Mode::Typed, ProviderSection::Asr) => false,
            (_, ProviderSection::Llm) => !self.skipped.llm,
            (Mode::Voice, ProviderSection::Asr) => !self.skipped.llm && !self.skipped.asr,
        }
    }

    /// Whether the saved file has settings for this server, from now or from before.
    fn has(&self, s: ProviderSection) -> bool {
        self.sets_up(s) || *self.configured.get(s)
    }

    /// The servers saved although their test failed, each with what to change.
    fn failed_tests(&self) -> Vec<(ProviderSection, String)> {
        [ProviderSection::Llm, ProviderSection::Asr]
            .into_iter()
            .filter(|s| self.sets_up(*s))
            .filter_map(|s| match self.tests.get(s) {
                Some(TestResult::Failed {
                    summary, next_step, ..
                }) => Some((s, next_step.as_ref().unwrap_or(summary).clone())),
                _ => None,
            })
            .collect()
    }
}

/// What the wizard calls a server.
fn server_name(s: ProviderSection) -> &'static str {
    match s {
        ProviderSection::Asr => "Speech server",
        ProviderSection::Llm => "Language model",
    }
}

/// The answer that leaves a server out, naming what works without it.
fn skip_label(s: ProviderSection) -> String {
    match s {
        ProviderSection::Llm => "Skip for now and add tasks by hand",
        ProviderSection::Asr => "Skip for now and type instead of speaking",
    }
    .to_string()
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
    p.say(
        &format!("Config path: {}", config_path.display()),
        style::muted,
    )?;
    writeln!(p.out)?;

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
        "[Enter] take the answer shown · [Esc] back · [Ctrl+C] leave, nothing is saved",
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
            skipped: PerServer::default(),
            key_asked: PerServer::default(),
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
        for line in install::install_kitty(true)?.lines() {
            p.say(line, plain)?;
        }
    }
    if d.initialize_taskwarrior && !crate::shutdown::termination_requested() {
        writeln!(p.out)?;
        p.say(
            "Taskwarrior asks next whether to create its configuration file: answer yes.",
            plain,
        )?;
        p.out.flush()?;
        match (env.initialize_taskwarrior)(&env.taskwarrior) {
            Ok(true) => writeln!(p.out, "{} Taskwarrior is ready.", style::green(color, "✓"))?,
            _ => {
                let mark = style::amber(color, "!");
                p.say(
                    &format!(
                        "{mark} Taskwarrior is not set up yet: run `task` once and answer yes."
                    ),
                    plain,
                )?;
            }
        }
    }
    next_steps(p, env, &d)?;
    Ok(())
}

/// What to try once the file is saved, or what is missing when a saved server failed its test.
fn next_steps(p: &mut Prompter<'_>, env: &InitEnvironment, d: &Draft) -> io::Result<()> {
    const BY_HAND: &str = "taskvoice add \"Email the reviewers\"";
    const TYPED: &str = "taskvoice text \"email the reviewers by Friday\"";
    let color = p.color;
    let failed = d.failed_tests();
    let (llm, asr) = (d.has(ProviderSection::Llm), d.has(ProviderSection::Asr));
    if !failed.is_empty() {
        writeln!(p.out, "\n{}", style::amber(color, "Not ready yet"))?;
        for (s, fix) in &failed {
            p.say(
                &format!("{}: {}", server_name(*s), sanitize_display_text(fix)),
                plain,
            )?;
        }
        p.say_command("Then check again", "taskvoice doctor")?;
        if failed.iter().any(|(s, _)| *s == ProviderSection::Llm) {
            p.say_command("Until then, add tasks by hand", BY_HAND)?;
        } else {
            p.say_command("Until then, type instead of speaking", TYPED)?;
        }
    }
    let agents = (env.agents_on_path)();
    if failed.is_empty() || !agents.is_empty() {
        writeln!(p.out, "\n{}", style::white_bold(color, "Next"))?;
    }
    if failed.is_empty() {
        match d.mode {
            Mode::Agents => {}
            _ if !llm => {
                p.say_command("Add a task", BY_HAND)?;
                p.say_command("See your open tasks", "taskvoice today")?;
                p.say_command("Set up the servers later", "taskvoice init")?;
            }
            Mode::Voice if asr => {
                p.say_command("Check everything, the microphone too", "taskvoice doctor")?;
                p.say_command("Then record a capture", "taskvoice")?;
            }
            Mode::Voice | Mode::Typed => p.say_command("Try a typed capture", TYPED)?,
        }
        if d.mode == Mode::Voice && llm && !asr {
            p.say_command("Set up a speech server later", "taskvoice init")?;
        }
    }
    if agents.is_empty() && d.mode == Mode::Agents {
        p.say_command("Connect a coding agent", "taskvoice install claude")?;
        p.say(
            "(or codex, gemini, cursor, vscode, zed, claude-desktop, agy)",
            style::muted,
        )?;
    }
    for (name, target) in agents {
        p.say_command(
            &format!("Connect {name}"),
            &format!("taskvoice install {target}"),
        )?;
    }
    p.say(
        "Hotkey, shell and terminal setups: `taskvoice install`. Other settings, such as the spoken language: `taskvoice config`.",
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
                        "   This is the first question; Ctrl+C leaves without saving."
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
            Step::Microphone => self.microphone(),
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
            "Voice and typed text (a speech server and a language model)".to_string(),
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
            Mode::Agents => self.after_servers(),
            _ => Step::Server(ProviderSection::Llm),
        }))
    }

    /// The question after the ones about server `s`.
    fn after_server(&self, s: ProviderSection) -> Step {
        match s {
            ProviderSection::Llm if self.d.mode == Mode::Voice && !self.d.skipped.llm => {
                Step::Server(ProviderSection::Asr)
            }
            ProviderSection::Asr if self.d.sets_up(s) => Step::Microphone,
            _ => self.after_servers(),
        }
    }

    /// The question after everything about servers and recording.
    fn after_servers(&self) -> Step {
        if self.env.in_kitty {
            Step::KittyExit
        } else {
            Step::Summary
        }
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
                self.heading(server_name(s))?;
                self.note(
                    "It turns what you say or type into task changes. Any OpenAI-compatible chat server works.",
                )?;
            }
            ProviderSection::Asr => {
                self.heading(server_name(s))?;
                self.note(
                    "It turns your recordings into words. Any OpenAI-compatible transcription server works.",
                )?;
            }
        }
        let found = self.found().await?;
        if found.is_empty() {
            self.note(match s {
                ProviderSection::Llm => {
                    "No server answers on this computer's usual ports. Adding tasks by hand works without one."
                }
                ProviderSection::Asr => "No server answers on this computer's usual ports.",
            })?;
        }
        let mut options: Vec<(String, Choice)> = Vec::new();
        let earlier = *self.d.choice.get(s);
        let configured = *self.d.configured.get(s);
        let keep_url = if configured {
            fields(&mut self.d.initial_cfg, s).url.clone()
        } else {
            fields(&mut self.d.cfg, s).url.clone()
        };
        if configured || earlier.is_some_and(|choice| choice != Choice::Skip) {
            options.push((
                format!("Keep the current server ({})", diagnostic_origin(&keep_url)),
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
        options.push((skip_label(s), Choice::Skip));

        // Enter skips when nothing here can serve yet. For speech, the language model's server
        // was just chosen, so that stays the first suggestion.
        let suggested =
            if s == ProviderSection::Llm && !*self.d.configured.get(s) && found.is_empty() {
                Choice::Skip
            } else {
                options[0].1
            };
        let default = options
            .iter()
            .position(|(_, o)| *o == earlier.unwrap_or(suggested))
            .unwrap_or(0);
        let labels: Vec<String> = options.iter().map(|(label, _)| label.clone()).collect();
        let Some(i) = self.p.choose("   Server", &labels, default)? else {
            return Ok(Nav::Back);
        };
        let choice = options[i].1;
        *self.d.choice.get_mut(s) = Some(choice);
        *self.d.tests.get_mut(s) = None;
        *self.d.skipped.get_mut(s) = choice == Choice::Skip;
        if choice == Choice::Skip {
            return Ok(Nav::Next(self.after_server(s)));
        }
        let llm_url = self.d.cfg.llm.base_url.clone();
        let llm_key = self.d.cfg.llm.api_key.clone();
        let llm_env = self.d.cfg.llm.api_key_env.clone();
        let next_url = match choice {
            Choice::Found(k) => Some(found[k].base_url.clone()),
            Choice::SameAsLlm => Some(llm_url),
            Choice::Preset(k) => Some(PRESETS[k].base_url.to_string()),
            Choice::Keep | Choice::Other | Choice::Skip => None,
        };
        if let Some(next_url) = next_url {
            let f = fields(&mut self.d.cfg, s);
            let had_key = f.key.is_some() || f.env.is_some();
            let changed = replace_provider_url(f.url, next_url, f.key, f.env);
            // The provider's own model for this. A server that stays the same keeps its model,
            // unless the preset itself was chosen. Moving to a non-preset server restores the
            // baseline model so an abandoned preset's model name does not leak across servers.
            let preset = match choice {
                Choice::Preset(k) => Some(&PRESETS[k]),
                Choice::SameAsLlm if changed => servers::preset_at(f.url),
                _ => None,
            };
            if let Some(model) = preset.and_then(|preset| preset.model(s)) {
                *f.model = model.to_string();
            } else if changed {
                *f.model = match s {
                    ProviderSection::Asr => self.d.initial_cfg.asr.model.clone(),
                    ProviderSection::Llm => self.d.initial_cfg.llm.model.clone(),
                };
            }
            if choice == Choice::SameAsLlm {
                // Step::Key(Asr) is skipped for SameAsLlm, so always mirror the current LLM key.
                *f.key = llm_key;
                *f.env = llm_env;
            } else if changed && had_key {
                self.note("The server changed, so the key saved for the old one is not used.")?;
            }
            // If the LLM changed after an earlier ASR visit used it, clear that stale ASR choice.
            if s == ProviderSection::Llm && changed && self.d.choice.asr == Some(Choice::SameAsLlm)
            {
                self.d.choice.asr = None;
                self.d.tests.asr = None;
                self.d.key_asked.asr = false;
                self.d.cfg.asr = self.d.initial_cfg.asr.clone();
            }
        }
        match (choice, s) {
            (Choice::Keep, ProviderSection::Llm) => {
                // Returning to "Keep" after trying another server/preset restores the saved
                // section in full; repeating "Keep" preserves edits made on this server.
                if configured && earlier != Some(Choice::Keep) {
                    self.d.cfg.llm = self.d.initial_cfg.llm.clone();
                }
            }
            (Choice::Keep, ProviderSection::Asr) => {
                if configured && earlier != Some(Choice::Keep) {
                    self.d.cfg.asr = self.d.initial_cfg.asr.clone();
                }
            }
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
        let changed = replace_provider_url(f.url, next, f.key, f.env);
        if changed {
            *f.model = servers::preset_at(f.url)
                .and_then(|preset| preset.model(s))
                .map(str::to_string)
                .unwrap_or_else(|| match s {
                    ProviderSection::Asr => self.d.initial_cfg.asr.model.clone(),
                    ProviderSection::Llm => self.d.initial_cfg.llm.model.clone(),
                });
            if had_key {
                self.note("The server changed, so the key saved for the old one is not used.")?;
            }
            if s == ProviderSection::Llm && self.d.choice.asr == Some(Choice::SameAsLlm) {
                self.d.choice.asr = None;
                self.d.tests.asr = None;
                self.d.key_asked.asr = false;
                self.d.cfg.asr = self.d.initial_cfg.asr.clone();
            }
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
                    self.p.say_option(i + 1, id)?;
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
        *self.d.key_asked.get_mut(s) = false;
        if s == ProviderSection::Asr {
            self.settle_language()?;
        }
        // The key of the language model's server is used for speech too. Another server on this
        // computer rarely wants one: it is asked for only when the server said so.
        let wants_key = match *self.d.choice.get(s) {
            Some(Choice::SameAsLlm) => false,
            Some(Choice::Found(k)) => self
                .d
                .found
                .as_ref()
                .is_some_and(|f| f[k].models == Models::NeedsKey),
            _ => !is_local_url(fields(&mut self.d.cfg, s).url),
        };
        Ok(Nav::Next(if wants_key {
            Step::Key(s)
        } else {
            Step::Test(s)
        }))
    }

    /// Keep the spoken language an existing file sets, unless the speech model chosen takes none.
    fn settle_language(&mut self) -> io::Result<()> {
        let language = self.d.initial_cfg.asr.language.clone();
        let asr = &self.d.cfg.asr;
        let takes_none = servers::preset_at(&asr.base_url).is_some_and(|preset| {
            !preset.language_field && preset.asr_model == Some(asr.model.as_str())
        });
        if takes_none && language.is_some() {
            let model = asr.model.clone();
            self.note(&format!(
                "{model} finds the spoken language itself, so `asr.language` is removed."
            ))?;
        }
        self.d.cfg.asr.language = language.filter(|_| !takes_none);
        Ok(())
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
        *self.d.key_asked.get_mut(s) = true;
        let f = fields(&mut self.d.cfg, s);
        (*f.key, *f.env) = answer;
        Ok(Nav::Next(Step::Test(s)))
    }

    async fn test(&mut self, s: ProviderSection) -> io::Result<Nav> {
        *self.d.skipped.get_mut(s) = false;
        let next = self.after_server(s);
        let override_var = s.api_key_var();
        if std::env::var(override_var).is_ok_and(|v| !v.trim().is_empty()) {
            self.note(&format!(
                "Not tested: {override_var} is set in this shell and would be sent instead of the key you chose."
            ))?;
            *self.d.tests.get_mut(s) = Some(TestResult::Skipped(format!("{override_var} is set")));
            return Ok(Nav::Pass(next));
        }
        // A server elsewhere is contacted only with the user's agreement.
        let url = fields(&mut self.d.cfg, s).url.clone();
        let origin = diagnostic_origin(&url);
        let here = is_local_url(&url);
        // Without that question, Esc after the test goes to the question before it.
        let go = |step| {
            if here {
                Nav::Pass(step)
            } else {
                Nav::Next(step)
            }
        };
        if !here {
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
        self.note(&format!("Testing {origin}… (Ctrl+C leaves)"))?;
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
                Ok(go(next))
            }
            TestResult::Failed {
                failure,
                summary,
                next_step,
            } => {
                let f = fields(&mut self.d.cfg, s);
                let sent_a_key = f.key.is_some() || f.env.is_some();
                let what = match failure {
                    ServerFailure::KeyRefused if sent_a_key => {
                        "The server refused the key.".to_string()
                    }
                    ServerFailure::KeyRefused => "The server wants a key.".to_string(),
                    ServerFailure::KeyMissing | ServerFailure::Other => {
                        sanitize_display_text(&summary)
                    }
                };
                let mark = style::amber(self.p.color, "✗");
                self.p.say(&format!("{mark} {what}"), plain)?;
                match failure {
                    ServerFailure::KeyRefused | ServerFailure::KeyMissing => {
                        if *self.d.key_asked.get(s) {
                            self.failed_test(s, Some(Step::Key(s)))
                        } else {
                            Ok(go(Step::Key(s)))
                        }
                    }
                    ServerFailure::Other => {
                        if let Some(step) = next_step {
                            self.note(&format!("To fix: {}", sanitize_display_text(&step)))?;
                        }
                        self.failed_test(s, None)
                    }
                }
            }
            TestResult::Skipped(_) => Ok(Nav::Next(next)),
        }
    }

    /// Ask what to do about a server whose test failed. `key` is the key question, offered first
    /// when the server refused the key.
    fn failed_test(&mut self, s: ProviderSection, key: Option<Step>) -> io::Result<Nav> {
        let mut options = vec![
            (
                "Choose the server again".to_string(),
                Nav::Rewind(Step::Server(s)),
            ),
            // Skipping either server ends the questions about servers.
            (skip_label(s), Nav::Next(self.after_servers())),
            (
                "Save it anyway".to_string(),
                Nav::Next(self.after_server(s)),
            ),
        ];
        if let Some(key) = key {
            options.insert(0, ("Enter the key again".to_string(), Nav::Rewind(key)));
        }
        let labels: Vec<String> = options.iter().map(|(label, _)| label.clone()).collect();
        let Some(i) = self.p.choose("   What now?", &labels, 0)? else {
            return Ok(Nav::Back);
        };
        *self.d.skipped.get_mut(s) = labels[i] == skip_label(s);
        Ok(options.swap_remove(i).1)
    }

    fn microphone(&mut self) -> io::Result<Nav> {
        self.heading("Microphone")?;
        if cfg!(not(feature = "microphone")) {
            self.note(
                "This taskvoice binary was built without microphone support (`--file`, `taskvoice text`, and MCP still work; reinstall with default features to record from a microphone).",
            )?;
            return Ok(Nav::Pass(self.after_servers()));
        }
        let devices = (self.env.input_devices)();
        if devices.is_empty() {
            self.p.say(
                "No input devices found; using the system default.",
                style::amber,
            )?;
            return Ok(Nav::Pass(self.after_servers()));
        }
        for (idx, name) in devices.iter().enumerate() {
            self.p.say_option(idx + 1, &sanitize_display_text(name))?;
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
        Ok(Nav::Next(self.after_servers()))
    }

    fn kitty_exit(&mut self) -> io::Result<Nav> {
        self.heading("Kitty")?;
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

    /// Restore the sections of servers left out by the selected mode or skipped from
    /// `initial_cfg`, so edits made before going back or skipping (including pasted API keys) are
    /// never silently saved. Called only once the user confirms saving, so pressing Esc from the
    /// summary never wipes the server they were configuring.
    fn restore_excluded_sections(&mut self) {
        if !self.d.sets_up(ProviderSection::Llm) {
            self.d.cfg.llm = self.d.initial_cfg.llm.clone();
            self.d.choice.llm = None;
            self.d.tests.llm = None;
            self.d.key_asked.llm = false;
        }
        if !self.d.sets_up(ProviderSection::Asr) {
            self.d.cfg.asr = self.d.initial_cfg.asr.clone();
            self.d.cfg.audio = self.d.initial_cfg.audio.clone();
            self.d.choice.asr = None;
            self.d.tests.asr = None;
            self.d.key_asked.asr = false;
        }
    }

    fn summary(&mut self) -> io::Result<Nav> {
        self.heading("Summary")?;
        let mut rows: Vec<(&str, String)> = vec![(
            "Capture",
            match self.d.mode {
                Mode::Agents => "coding agents only",
                _ if !self.d.has(ProviderSection::Llm) => "tasks added by hand",
                Mode::Voice if self.d.has(ProviderSection::Asr) => "voice and typed text",
                Mode::Voice | Mode::Typed => "typed text",
            }
            .to_string(),
        )];
        let asked: &[ProviderSection] = match self.d.mode {
            Mode::Voice => &[ProviderSection::Llm, ProviderSection::Asr],
            Mode::Typed => &[ProviderSection::Llm],
            Mode::Agents => &[],
        };
        for &s in asked {
            rows.push((server_name(s), self.describe_server(s)));
        }
        if self.d.sets_up(ProviderSection::Asr) {
            let device = self.d.cfg.audio.device.clone();
            rows.push((
                "Microphone",
                device.map_or_else(
                    || "system default".to_string(),
                    |d| sanitize_display_text(&d),
                ),
            ));
        }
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
        if !self.d.sets_up(s) {
            return if self.d.has(s) {
                "skipped; its settings stay as they are".to_string()
            } else {
                "skipped for now".to_string()
            };
        }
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
            p.say(
                &format!("{name} is set and overrides file settings at runtime."),
                style::amber,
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
    p.say(&note, style::muted)
}

#[cfg(test)]
mod tests;
