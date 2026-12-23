//! Command-line interface: the clap definitions of every command and flag, and the validation of
//! flag combinations clap cannot express itself ([`Cli::try_parse_validated_from`]).
//!
//! This module only parses; [`crate::run`] and [`crate::commands`] act on the result. The `///`
//! comments on the clap types and their fields are the `--help` text users see, so edit them as
//! user documentation. Global flags that change what a capture does must also be forwarded to the
//! detached hotkey worker (see the comment on [`Cli`]).

use std::ffi::OsString;
use std::path::PathBuf;

use anyhow::bail;
use chrono::{DateTime, Datelike, Days, Local, NaiveDate, Utc, Weekday};
use clap::error::{ContextKind, ContextValue, ErrorKind};
use clap::parser::ValueSource;
use clap::{ArgMatches, Args, CommandFactory, FromArgMatches, Parser, Subcommand, ValueEnum};

use crate::config::SpeakerLabels;
use crate::domain::{InputError, Priority, normalize_due, sanitize_project, sanitize_tag};
use crate::install::{
    HotkeyTool, InstallTarget, ShellKind, SkillDestination, install_targets, print_only_note,
};
use crate::text::search::parse_date_bound;
use crate::ui::views::wrap_prose;

/// Heading under which every subcommand's help lists the options shared by all commands, so they
/// are not interleaved with the subcommand's own options.
const GLOBAL: &str = "Global options";

/// Heading for the options of a command that few people need: `--help` lists them after the
/// common ones, `-h` leaves them out.
const ADVANCED: &str = "Advanced";

const TOP_LEVEL_EXAMPLES: &str = "\
Examples:
  taskvoice                               Record, review and save a capture
  taskvoice --file memo.m4a               Transcribe a recording instead
  taskvoice text \"email the reviewers by Friday\"
  taskvoice add \"Run ablation\" --due +3d --priority H
  taskvoice meeting --title \"Weekly sync\" Record a meeting; Enter stops it
  taskvoice today                         Your open tasks
  taskvoice inbox                         Captures that wait for you

New here? `taskvoice try` shows Review and undo on practice tasks. Then
`taskvoice init` sets up your servers and `taskvoice doctor` checks them.
`taskvoice COMMAND --help` shows a command's options and examples.";

/// What `taskvoice -h` says after its short list.
const MORE_HELP: &str = "\
`taskvoice --help` lists every command.
`taskvoice COMMAND --help` explains one.";

const TODAY_EXAMPLES: &str = "\
Examples:
  taskvoice today                  Tasks of this repository's project
  taskvoice today --all            Tasks of every project
  taskvoice today --plain          Print the list (also when redirected)

Keys: ↑/↓ or k/j select · Enter details · s start or stop · d done
  w wait 7 days · W wait 30 days · p priority · a note · e title
  x then y delete · u undo · ? every key · Esc or q quit";

const TRIAGE_EXAMPLES: &str = "\
Examples:
  taskvoice triage                     Tasks untouched for 14 days or more
  taskvoice triage --stale-days 30     ... for 30 days or more
  taskvoice triage --all               Across every project

Keys: Enter or n keep · j next · k back · d done · s start · w/W wait 7/30 days
  p priority · a note · e title · x then y delete · u undo · ? keys · q quit";

const DONE_EXAMPLES: &str = "\
Examples:
  taskvoice done 12                     Task 12
  taskvoice done tokenizer test         The task with both words; asks if unsure
  taskvoice done tokenizer --all        Search every project
  taskvoice done flaky --yes --first    The best full match, without asking";

const UNDO_EXAMPLES: &str = "\
Examples:
  taskvoice undo --dry-run             What undoing the newest change would do
  taskvoice undo                       Undo it; run again to go further back
  taskvoice undo --skip-conflicts      Undo what can be, drop what conflicts

Undo covers every project and tool (hotkey, agents): preview with --dry-run.";

const ASK_EXAMPLES: &str = "\
Examples:
  taskvoice ask \"what is due this week?\"
  taskvoice ask                              Speak the question
  taskvoice ask --all \"what did I find about warm-up?\"
  taskvoice ask --sources \"why did the baseline fail?\"";

const FINDINGS_EXAMPLES: &str = "\
Examples:
  taskvoice findings                      The newest findings of this project
  taskvoice findings lr warm-up           Findings with both words
  taskvoice findings -t lora --since 7    Tagged lora, from the last 7 days
  taskvoice findings --all -v             Every project, with notes";

const NOTE_EXAMPLES: &str = "\
Examples:
  taskvoice note \"lr=1e-2 diverges on fp16\"
  taskvoice note \"Warm-up stops the loss spikes\" -t training
  taskvoice note \"Tokenizer drops the BOS token\" --ref src/tok.py:42";

const RECORD_EXAMPLES: &str = "\
Examples:
  taskvoice record                      Record until Enter, review, then save
  taskvoice                             The same: recording is the default
  taskvoice record --file memo.wav      Transcribe a saved recording instead
  taskvoice record -i \"only deadlines\"  Say what matters in this one
  taskvoice record --yes                Save without review";

const MEETING_EXAMPLES: &str = "\
Examples:
  taskvoice meeting --title \"Weekly sync\"    Record live; Enter stops
  taskvoice meeting --system-audio           Record a call (mic and computer)
  taskvoice meeting --file call.wav          Summarize a recording
  taskvoice meeting --transcript notes.txt   Summarize a transcript
  taskvoice meeting -a \"Ana,Ben\" --no-tasks  Name attendees; no tasks
  taskvoice meeting list
  taskvoice meeting show latest
  taskvoice meeting reprocess latest --yes
  taskvoice meeting share latest -o notes.md

The options above are for recording or processing a new meeting. Options of
`list`, `show`, `reprocess`, `share` and `delete` go after the subcommand, as in
`taskvoice meeting list --all`.";

const TEXT_EXAMPLES: &str = "\
Examples:
  taskvoice text \"email the reviewers tomorrow; lr=1e-2 diverged on fp16\"
  echo \"fix the flaky test\" | taskvoice text --yes
  taskvoice text --json --yes \"rerun the ablation\"

Without a terminal to review on (pipes, scripts) or with --json, pass --yes.";

const ADD_EXAMPLES: &str = "\
Examples:
  taskvoice add \"Run ablation\" --due +3d --priority H -t gpu
  taskvoice add \"Renew passport\" --global --due 2027-01-15
  taskvoice add \"Review PR\" --wait tomorrow";

const TOGGLE_EXAMPLES: &str = "\
Examples:
  taskvoice toggle                 Press once to record, again to save it
  taskvoice toggle -i \"deadlines\"  Instructions for the capture it starts
  taskvoice install hotkey         The tools that can bind it to a global key

New tasks and findings are saved without Review; changes to existing tasks\nwait in `taskvoice inbox`. `taskvoice undo` reverts the last capture.";

const RETRY_EXAMPLES: &str = "\
Examples:
  taskvoice retry --list         What is waiting (and why)
  taskvoice retry                Retry the newest saved capture
  taskvoice retry <NAME> --yes   Retry one (file name or prefix) without review
  taskvoice retry <NAME> --drop  Discard one

`taskvoice inbox` lists and opens the same captures, together with those you
queued for later. `retry` stays for scripts.";

const INBOX_EXAMPLES: &str = "\
Examples:
  taskvoice inbox --list      What waits, numbered from the oldest
  taskvoice inbox             Open the oldest
  taskvoice inbox 2           Open number 2
  taskvoice inbox 2 --drop    Discard number 2; shows it and asks first
  taskvoice toggle --inbox    Queue a hotkey capture instead of saving it

Numbers change when the list does. In a script, give the file name, which
`taskvoice inbox --json` lists.";

const IMPORT_EXAMPLES: &str = "\
Examples:
  taskvoice import ~/Sync/memos          Queue new recordings for review
  taskvoice import ~/Sync/memos -p home  The same, for project home
  taskvoice import ~/Sync/memos --json   What was imported, skipped or failed

Each file is imported once; the folder is never changed.
See docs/integrations.md.";

const MCP_EXAMPLES: &str = "\
Examples:
  claude mcp add taskvoice -- taskvoice mcp
  taskvoice mcp --read-only
  taskvoice mcp --lock-project paper";

const STATUS_EXAMPLES: &str = "\
Examples:
  taskvoice status
  taskvoice status --oneline --cooldown 60m  For `taskvoice install shell`
  taskvoice status --json";

const PAUSE_EXAMPLES: &str = "\
Examples:
  taskvoice pause \"Baseline passed. Next: compare the two tokenizer outputs\"
  taskvoice resume          The note, your task then and what changed since
  taskvoice resume --clear  Show the note once more and delete it

The note stays in the state directory, readable only by you; nothing reads it
but `resume`.";

const CONFIG_EXAMPLES: &str = "\
Examples:
  taskvoice config path                      Which file taskvoice reads
  taskvoice config get                       What you changed (or --all)
  taskvoice config get llm.model             The value in effect, keys hidden
  taskvoice config set llm.base_url http://localhost:8080/v1
  taskvoice config set vocabulary \"RoPE, FlashAttention-3\"
  taskvoice config set llm.api_key -         Paste a key; it is not shown
  taskvoice config unset asr.timeout_secs    Back to the default
  taskvoice config example > my-config.toml  Every setting with its default

`set` and `unset` change only that setting and keep the file's comments.";

const TRUST_EXAMPLES: &str = "\
Examples:
  taskvoice trust              Approve this repository's settings that need it
  taskvoice trust ~/src/paper  The same for another repository
  taskvoice trust --list       Every decision and whether the settings changed
  taskvoice trust --revoke     Stop using them; interactive captures ask again

`instructions` and `vocabulary` need approval because they are sent to your
models, and `sync_markdown` and `meetings_dir` because they write your tasks
and meeting notes into the repository. `project`, `tags` and the other
settings in `.taskvoice.toml` apply without it.";

#[derive(Debug, Parser)]
#[command(
    name = "taskvoice",
    version,
    about = "Turn speech or typed text into Taskwarrior tasks and findings (facts to remember), filed under the Git repo you're in.",
    long_about = "Turn speech or typed text into Taskwarrior tasks and findings (facts to remember), filed under the Git repo you're in.\nRun `taskvoice` without a command to record from the microphone (same as `taskvoice record`).",
    propagate_version = true,
    after_help = MORE_HELP,
    after_long_help = TOP_LEVEL_EXAMPLES
)]
pub struct Cli {
    // `taskvoice toggle` starts the hotkey capture worker as a separate process: a global flag
    // that changes what a capture does must also be forwarded to it in
    // `toggle::launcher::capture_worker_command` (`src/toggle/launcher.rs`), or the worker silently ignores it.
    /// Never ask: save proposed changes without review, drop or delete without confirmation
    /// (`meeting delete`), and let `done` fail on an ambiguous match instead of prompting. A
    /// capture leaves out repository text you have not approved; `trust --yes` approves it.
    #[arg(short = 'y', long, global = true, help_heading = GLOBAL, hide_short_help = true)]
    pub yes: bool,

    /// Disable animations and ANSI styling (clean line-oriented output). `ui.plain = true` in the
    /// config (or TASKVOICE_PLAIN=1) makes it permanent.
    #[arg(long, global = true, help_heading = GLOBAL, hide_short_help = true)]
    pub plain: bool,

    /// Print the result as JSON on stdout instead of text. Every command whose help lists this
    /// option has JSON output; `init`, `install`, `mcp`, `try`, `completions` and `man` do not.
    #[arg(long, global = true, help_heading = GLOBAL, hide_short_help = true)]
    pub json: bool,

    /// Running in a Kitty overlay window (as `taskvoice install kitty` sets up): after success,
    /// close it the way `ui.overlay_exit` says; after an error, keep it open until a key.
    #[arg(long, global = true, help_heading = GLOBAL, hide_short_help = true)]
    pub overlay: bool,

    /// Override the detected Taskwarrior project name.
    #[arg(
        short = 'p',
        long,
        global = true,
        value_name = "PROJECT",
        value_parser = parse_project,
        conflicts_with = "no_project",
        help_heading = GLOBAL,
        hide_short_help = true
    )]
    pub project: Option<String>,

    /// Disable automatic Git repository project binding (record/operate globally).
    #[arg(long, global = true, help_heading = GLOBAL, hide_short_help = true)]
    pub no_project: bool,

    /// Suppress desktop and Kitty notifications.
    #[arg(long, global = true, help_heading = GLOBAL, hide_short_help = true)]
    pub no_notify: bool,

    /// Print per-stage latency breakdown after capture, ask, or meeting.
    #[arg(long, global = true, help_heading = GLOBAL, hide_short_help = true)]
    pub timings: bool,

    /// Path to an alternate taskvoice config.toml file.
    #[arg(
        long,
        global = true,
        value_name = "PATH",
        env = CONFIG_ENV,
        hide_env_values = true,
        help_heading = GLOBAL,
        hide_short_help = true
    )]
    pub config: Option<PathBuf>,

    /// Extra instructions for the language model when it sorts a capture into tasks or
    /// summarizes a meeting (bare `taskvoice`, `record`, `text`, `meeting`, `meeting reprocess`,
    /// `inbox`, `toggle`).
    #[arg(
        short = 'i',
        long = "instructions",
        alias = "focus",
        global = true,
        value_name = "TEXT",
        help_heading = GLOBAL,
        hide_short_help = true
    )]
    pub instructions: Option<String>,

    /// When the language model cannot sort a capture made with `--yes` or the hotkey into tasks
    /// (unreachable, key rejected, timed out, or an unusable reply), save the words as one task
    /// anyway. Without it such a capture waits in `taskvoice inbox` and taskvoice exits with
    /// an error. For a meeting, finish with exit code 0 on a note without a summary.
    #[arg(long, global = true, help_heading = GLOBAL, hide_short_help = true)]
    pub allow_fallback: bool,

    /// Attach the clipboard's text to the new tasks of this capture as a `clipboard: …` note
    /// (bare `taskvoice`, `record`, `text`). It is read once when the capture starts, shown in
    /// Review and not sent to a model by the capture; at most 2000 characters are kept. Needs
    /// Review, so not with `--yes` (`--dry-run` shows it too).
    #[arg(long, global = true, help_heading = GLOBAL, hide_short_help = true)]
    pub clipboard: bool,

    /// Transcribe an existing audio file (any format your speech server accepts) instead of
    /// recording from the microphone. Only for bare `taskvoice` and `taskvoice record`.
    #[arg(long, value_name = "AUDIO_PATH", hide_short_help = true)]
    pub file: Option<PathBuf>,

    #[command(subcommand)]
    pub command: Option<Command>,

    /// What parsing changed in a value without an error, such as `-p "My Paper"` becoming project
    /// `My-Paper`, as lines to show the user (see `normalization_notes`).
    #[arg(skip)]
    pub notes: Vec<String>,
}

// Variants are listed in the order `--help` shows them: setup, capture, review, reporting,
// integration.
#[derive(Debug, Subcommand)]
pub enum Command {
    /// Set up the servers and the microphone, step by step.
    ///
    /// Asks for the language model and speech servers (it lists the ones running on this
    /// computer and common providers, and tests them before saving) and the microphone, and
    /// writes the config file. Every step can be skipped: adding tasks by hand needs no server.
    Init,

    /// Check the config, servers, microphone and integrations.
    ///
    /// Checks the config, Taskwarrior, the microphone, saved captures, the hotkey worker and
    /// integrations, and sends a small test request to each server. It shows the problems, how
    /// many checks passed and what to do next; a server you have not set up is no problem.
    Doctor(DoctorArgs),

    /// Show or change settings, or print the example config file.
    #[command(after_help = CONFIG_EXAMPLES)]
    Config(ConfigArgs),

    /// Approve a repository's `.taskvoice.toml` settings that need it.
    ///
    /// Approve, list or revoke the `instructions` and `vocabulary` a repository's
    /// `.taskvoice.toml` sends to your models, and its `sync_markdown` and `meetings_dir`, which
    /// write into the repository.
    #[command(after_help = TRUST_EXAMPLES)]
    Trust(TrustArgs),

    /// Remember spellings, such as LoRA for what is heard as "Laura".
    ///
    /// List, add or remove the spellings captures send with your vocabulary, such as `LoRA` for
    /// what the speech server hears as "Laura".
    #[command(after_help = SPELLINGS_EXAMPLES)]
    Spellings(SpellingsArgs),

    /// Record a capture, review it and save it (the default command).
    ///
    /// Records from the microphone until you stop, turns the words into text and then into
    /// tasks, shows the proposed changes in Review and saves what you confirm to Taskwarrior.
    #[command(after_help = RECORD_EXAMPLES)]
    Record(RecordArgs),

    /// Capture typed or piped text instead of speech.
    ///
    /// The language model proposes changes from the text, Review shows them, and what you
    /// confirm is saved to Taskwarrior.
    #[command(after_help = TEXT_EXAMPLES)]
    Text(TextArgs),

    /// Turn a meeting into a summary, decisions and tasks.
    ///
    /// Records a meeting (or reads an audio or transcript file) and turns it into a Markdown
    /// note with a summary, decisions and proposed tasks.
    #[command(visible_alias = "meet", after_help = MEETING_EXAMPLES)]
    Meeting(MeetingArgs),

    /// Add a task directly, without a model.
    ///
    /// The task goes under the current repository's project unless `--global` or `-p` says
    /// otherwise, and is saved at once.
    #[command(after_help = ADD_EXAMPLES)]
    Add(QuickAddArgs),

    /// Log a finding (a fact to remember) without a model.
    ///
    /// The finding goes under the current repository's project unless `--global` or `-p` says
    /// otherwise, and is saved at once.
    #[command(after_help = NOTE_EXAMPLES)]
    Note(QuickNoteArgs),

    /// Start or stop a hotkey capture, saved without Review.
    ///
    /// Bind it to a global hotkey: the first press starts a background recording, the next
    /// one stops it. New tasks and findings are saved without Review; changes to existing tasks
    /// wait in the inbox.
    #[command(after_help = TOGGLE_EXAMPLES)]
    Toggle(ToggleArgs),

    /// Internal background audio capture worker spawned by `taskvoice toggle`.
    #[command(name = "_capture-worker", hide = true)]
    CaptureWorker(CaptureWorkerArgs),

    /// Your open tasks, with one-key actions.
    ///
    /// Shows your open tasks grouped by due date, active and overdue ones first, and acts on them
    /// with single keys. With `--plain`, or with its output redirected, it prints a list instead.
    #[command(visible_alias = "focus", after_help = TODAY_EXAMPLES)]
    Today(TodayArgs),

    /// Go through tasks nobody touched for a while, one at a time.
    ///
    /// Shows one card per open task: done, wait, change the priority, keep or drop it.
    #[command(after_help = TRIAGE_EXAMPLES)]
    Triage(TriageArgs),

    /// Complete a task by number, UUID or words (no model).
    #[command(after_help = DONE_EXAMPLES)]
    Done(DoneArgs),

    /// Undo the newest change; again to go further back.
    ///
    /// Undoes the most recent change from any command or project, including the hotkey and
    /// coding agents. A task changed since is not overwritten: undo says why it stops.
    #[command(after_help = UNDO_EXAMPLES)]
    Undo(UndoArgs),

    /// Retry, list or drop captures saved after a failure (`inbox` does this too).
    ///
    /// A capture is saved after a failure when a server failed, the model could not sort it into
    /// tasks, a write failed, or it was interrupted.
    #[command(hide = true, after_help = RETRY_EXAMPLES)]
    Retry(RetryArgs),

    /// Open the captures that wait for you: queued or failed.
    ///
    /// Lists and opens the captures that are not finished: those queued for later (the hotkey in
    /// inbox mode, `import`, `harvest`) and those saved after a failure. Each opens in Review,
    /// and nothing of it is saved to your tasks before you confirm it there. `--yes` saves a
    /// capture that failed without Review, if you give its file name; a queued one always waits
    /// for you.
    #[command(after_help = INBOX_EXAMPLES)]
    Inbox(InboxArgs),

    /// Queue new recordings from a folder (phone memos) in the inbox.
    ///
    /// Transcribes new audio files from a folder (a phone's synced voice memos) into the inbox,
    /// where they wait for Review. Files are only read, each is imported once, and files that
    /// may still be syncing wait for the next run.
    #[command(after_help = IMPORT_EXAMPLES)]
    Import(ImportArgs),

    /// Ask a spoken or typed question about your tasks and findings.
    #[command(after_help = ASK_EXAMPLES)]
    Ask(AskArgs),

    /// List and search findings.
    ///
    /// Lists the findings of the current repository (or of all projects with `--all`), newest
    /// first, or those that contain every word searched for.
    #[command(visible_alias = "notes", after_help = FINDINGS_EXAMPLES)]
    Findings(FindingsArgs),

    /// A short task summary for this repository.
    ///
    /// `--oneline` fits a shell prompt hook (`taskvoice install shell`).
    #[command(after_help = STATUS_EXAMPLES)]
    Status(StatusArgs),

    /// A Markdown digest of what was done and found.
    ///
    /// Prints recently completed tasks and findings as Markdown; `--summarize` adds a summary
    /// written by the language model.
    Digest(DigestArgs),

    /// A stand-up report: done, due today and blocked (no model).
    ///
    /// Prints what was done since the last working day, today's active, due and overdue tasks,
    /// and what is blocked.
    Standup(StandupArgs),

    /// Latency stats for recent runs, stage by stage.
    Perf(PerfArgs),

    /// A brief of open tasks and findings, for you or an agent.
    Context(ContextArgs),

    /// Note where you left off before switching to other work.
    #[command(after_help = PAUSE_EXAMPLES)]
    Pause(PauseArgs),

    /// Show the pause note and what changed since.
    ///
    /// Shows this project's pause note with the task you were on and what changed since.
    #[command(after_help = PAUSE_EXAMPLES)]
    Resume(ResumeArgs),

    /// Run the MCP server for coding agents.
    ///
    /// Lets coding agents read and update your tasks and findings over stdio. Register it with
    /// your agent (`taskvoice install claude`, `codex`, `gemini`, …).
    #[command(after_help = MCP_EXAMPLES)]
    Mcp(McpArgs),

    /// Propose findings from a coding agent's session (a hook runs it).
    ///
    /// Run by a coding agent's session-end hook (`taskvoice install claude-harvest` or
    /// `codex-harvest`) with the hook's input on stdin. When `agents.harvest_sessions` is on, it
    /// sends the end of the session's conversation to your language model and queues the findings and tasks
    /// it proposes in the inbox for Review; nothing reaches Taskwarrior before that. It returns
    /// at once and notes in worker.log what it did.
    #[command(after_help = HARVEST_EXAMPLES)]
    Harvest(HarvestArgs),

    /// Internal: the background worker `taskvoice harvest` starts.
    #[command(name = "_harvest", hide = true)]
    HarvestWorker(HarvestWorkerArgs),

    /// Print or install hotkey, shell, terminal and agent setups.
    ///
    /// Prints the setup for a terminal, your shell, a global hotkey, a coding agent or the
    /// reusable agent skill (`skill`); with `--apply`, where offered, writes it after showing
    /// what changes.
    #[command(after_help = INSTALL_EXAMPLES)]
    Install(InstallArgs),

    /// A short tour on practice tasks; needs no server.
    ///
    /// Shows Review, the receipt and undo on practice tasks in a temporary folder. No server is
    /// used, nothing is sent, and your own tasks and settings are not touched.
    Try,

    /// Internal: the tour `taskvoice try` runs in its practice folder.
    #[command(name = "_try-tour", hide = true)]
    TryTour(TryTourArgs),

    /// Print the tab-completion script for a shell.
    ///
    /// Homebrew, the .deb and .rpm packages and Nix install it already.
    #[command(after_help = COMPLETIONS_EXAMPLES)]
    Completions(CompletionsArgs),

    /// Print the man page, or write one per command.
    ///
    /// Prints the taskvoice(1) man page, or with `--dir` writes a page for every command.
    #[command(after_help = MAN_EXAMPLES)]
    Man(ManArgs),
}

const SPELLINGS_EXAMPLES: &str = "\
Examples:
  taskvoice spellings                         Each spelling and where it applies
  taskvoice spellings add LoRA --heard Laura  Use LoRA in this repository
  taskvoice spellings add PyTorch --global    Use PyTorch in every project
  taskvoice spellings remove LoRA             Forget the one for this project

Spellings are kept in spellings.json in the state directory and sent only as
vocabulary hints. `behavior.remember_spellings = false` stops using them
without deleting them.";

const HARVEST_EXAMPLES: &str = "\
Examples:
  taskvoice config set agents.harvest_sessions true   Allow it (off by default)
  taskvoice install claude-harvest --apply            Add the Claude Code hook
  taskvoice install codex-harvest                     Print the Codex hook
  taskvoice inbox                                     Review what it proposed

Only messages of you and the agent are sent, without tool calls or tool output.
Known forms of keys and passwords are replaced; one written in prose is not.
See docs/coding-agents.md.";

const INSTALL_EXAMPLES: &str = "\
Examples:
  taskvoice install                         Every target, by what it is for
  taskvoice install hotkey                  The hotkey tools for this system
  taskvoice install hotkey --tool skhd      The recipe for one of them
  taskvoice install claude --apply          Register the MCP server
  taskvoice install skill                   Print the reusable SKILL.md
  taskvoice install skill --apply           Install to ~/.agents/skills/
  taskvoice install skill --apply --to claude
  taskvoice install shell --shell zsh       Ready-to-eval shell hook";

const COMPLETIONS_EXAMPLES: &str = "\
Examples:
  taskvoice completions zsh > ~/.zfunc/_taskvoice
  taskvoice completions bash \\
    > ~/.local/share/bash-completion/completions/taskvoice
  taskvoice completions fish > ~/.config/fish/completions/taskvoice.fish

For zsh, add ~/.zfunc to fpath before compinit.";

const MAN_EXAMPLES: &str = "\
Examples:
  taskvoice man --dir ~/.local/share/man/man1  One page per command
  taskvoice man > taskvoice.1

Then `man taskvoice` or `man taskvoice-meeting`.";

#[derive(Debug, Args)]
pub struct TryTourArgs {
    /// The practice folder `taskvoice try` made; the tour refuses to run anywhere else.
    #[arg(long, value_name = "DIR")]
    pub dir: PathBuf,
}

#[derive(Debug, Args)]
pub struct CompletionsArgs {
    /// Shell to print the completion script for.
    #[arg(value_enum)]
    pub shell: clap_complete::Shell,
}

#[derive(Debug, Args)]
pub struct ManArgs {
    /// Write taskvoice.1 and one page per command (taskvoice-record.1, …) into this directory,
    /// creating it, instead of printing taskvoice(1).
    #[arg(long, value_name = "DIR")]
    pub dir: Option<PathBuf>,
}

/// How a termination signal (SIGTERM, SIGHUP, SIGINT) is handled while a command runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Signals {
    /// No watcher: the signal's default action ends the process. Commands that neither put the
    /// terminal in raw mode nor hold a capture or a write; the hotkey worker installs its own.
    Default,
    /// Watched, so the command ends through its normal exit path (terminal restored, capture
    /// preserved, receipt saved); a success after the signal becomes `stopped by <signal>`
    /// unless the command had already delivered its work.
    Stop,
    /// Watched; the command checks for the signal itself and its own result stands (`init`).
    HandledByCommand,
    /// Watched; SIGTERM is the normal way to stop it, not a failure (`mcp`).
    Shutdown,
}

impl Signals {
    /// Whether the command gets the termination watcher.
    pub(crate) fn watched(self) -> bool {
        self != Self::Default
    }
}

/// What the composition root (`crate::run`) does around one command. [`Command::policy`] is the
/// one table of these, so a new command decides every row there.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CommandPolicy {
    /// Runs before the config loads, so it works with a config that does not load (`init`,
    /// `config`, `trust`).
    pub(crate) before_config: bool,
    pub(crate) signals: Signals,
    /// Runs the language model that sorts a capture into tasks or summarizes a meeting, the only one
    /// `-i/--instructions` and `--allow-fallback` affect.
    pub(crate) runs_model_pass: bool,
    /// Sends a repository's `.taskvoice.toml` text (`instructions`, `vocabulary`) to a model, so
    /// its approval matters and what was withheld is reported afterwards (with `sync_markdown`
    /// and `meetings_dir`; commands that only refresh the brief report it when they do).
    pub(crate) sends_repository_text: bool,
    /// Asks, before it starts, whether to send a repository's new or changed text.
    pub(crate) asks_about_repository_text: bool,
    /// Runs without a terminal (the hotkey worker): notices go to the worker log.
    pub(crate) detached: bool,
    /// Prints the warnings from loading the config on stderr (unless `--json`). Not for
    /// `status --oneline`, a shell hook that runs on every directory change, or `doctor`, which
    /// shows them in its configuration row.
    pub(crate) prints_config_warnings: bool,
}

impl CommandPolicy {
    /// Reads, prints or installs something: no signal watcher, no model.
    const PLAIN: Self = Self {
        before_config: false,
        signals: Signals::Default,
        runs_model_pass: false,
        sends_repository_text: false,
        asks_about_repository_text: false,
        detached: false,
        prints_config_warnings: true,
    };
    /// Holds the terminal or writes tasks, without a model.
    const WATCHED: Self = Self {
        signals: Signals::Stop,
        ..Self::PLAIN
    };
    /// Records or reads a capture and has the model sort it into tasks in the foreground.
    const CAPTURE: Self = Self {
        signals: Signals::Stop,
        runs_model_pass: true,
        sends_repository_text: true,
        asks_about_repository_text: true,
        ..Self::PLAIN
    };
    /// Runs the model on a capture or meeting saved earlier, without asking about the
    /// repository's text first.
    const REPROCESS: Self = Self {
        asks_about_repository_text: false,
        ..Self::CAPTURE
    };

    /// The policy for `command`; `None` (bare `taskvoice`) records like `record`.
    pub(crate) fn of(command: Option<&Command>) -> Self {
        command.map_or(Self::CAPTURE, Command::policy)
    }
}

impl Command {
    /// What `crate::run` does around this command. Exhaustive on purpose: no `_` arm.
    pub(crate) fn policy(&self) -> CommandPolicy {
        let before_config = CommandPolicy {
            before_config: true,
            ..CommandPolicy::PLAIN
        };
        match self {
            Self::Init => CommandPolicy {
                signals: Signals::HandledByCommand,
                ..before_config
            },
            Self::Config(args) => CommandPolicy {
                signals: match &args.action {
                    ConfigCommand::Set { value, .. } if value == "-" => Signals::Stop,
                    _ => Signals::Default,
                },
                ..before_config
            },
            Self::Completions(_) | Self::Man(_) => before_config,
            Self::Trust(_) => CommandPolicy {
                signals: Signals::Stop,
                ..before_config
            },
            // Waits for its tour and removes the practice folder however the tour ended.
            Self::Try => CommandPolicy {
                signals: Signals::HandledByCommand,
                ..before_config
            },
            Self::TryTour(_) => CommandPolicy::WATCHED,
            Self::Record(_) | Self::Text(_) => CommandPolicy::CAPTURE,
            Self::Meeting(args) => match args.action {
                None => CommandPolicy::CAPTURE,
                Some(MeetingCommand::Reprocess(_)) => CommandPolicy::REPROCESS,
                Some(
                    MeetingCommand::List(_)
                    | MeetingCommand::Show(_)
                    | MeetingCommand::Share(_)
                    | MeetingCommand::Delete(_),
                ) => CommandPolicy::WATCHED,
            },
            Self::Retry(args) if args.list || args.drop => CommandPolicy::WATCHED,
            Self::Retry(_) => CommandPolicy::REPROCESS,
            Self::Inbox(args) if args.list || args.drop => CommandPolicy::WATCHED,
            Self::Inbox(_) => CommandPolicy::REPROCESS,
            // Transcribes into the inbox; the model sees the words only when one is opened.
            Self::Import(_) => CommandPolicy::WATCHED,
            Self::Ask(_) => CommandPolicy {
                runs_model_pass: false,
                ..CommandPolicy::CAPTURE
            },
            Self::Add(_)
            | Self::Note(_)
            | Self::Done(_)
            | Self::Undo(_)
            | Self::Today(_)
            | Self::Triage(_) => CommandPolicy::WATCHED,
            // `toggle` only starts and stops the worker; the worker sends the text.
            Self::Toggle(_) => CommandPolicy {
                runs_model_pass: true,
                ..CommandPolicy::PLAIN
            },
            Self::CaptureWorker(_) => CommandPolicy {
                signals: Signals::Default,
                asks_about_repository_text: false,
                detached: true,
                ..CommandPolicy::CAPTURE
            },
            Self::Status(args) => CommandPolicy {
                prints_config_warnings: !args.oneline,
                ..CommandPolicy::PLAIN
            },
            Self::Doctor(_) => CommandPolicy {
                prints_config_warnings: false,
                ..CommandPolicy::WATCHED
            },
            Self::Mcp(_) => CommandPolicy {
                signals: Signals::Shutdown,
                ..CommandPolicy::PLAIN
            },
            // Run by an agent's hook: loads the config itself, so that one which does not load
            // is noted in worker.log, starts the worker and returns.
            Self::Harvest(_) => CommandPolicy {
                detached: true,
                prints_config_warnings: false,
                ..before_config
            },
            // Sends the session's end and the repository's approved text to the model, detached.
            Self::HarvestWorker(_) => CommandPolicy {
                sends_repository_text: true,
                detached: true,
                prints_config_warnings: false,
                ..CommandPolicy::PLAIN
            },
            Self::Findings(_)
            | Self::Digest(_)
            | Self::Standup(_)
            | Self::Perf(_)
            | Self::Context(_)
            | Self::Spellings(_)
            | Self::Install(_) => CommandPolicy::PLAIN,
            // A private file in the state directory, written atomically; no task changes.
            Self::Pause(_) | Self::Resume(_) => CommandPolicy::PLAIN,
        }
    }
}

#[derive(Debug, Args, Default)]
pub struct RecordArgs {
    /// Transcribe an existing audio file (any format your speech server accepts) instead of
    /// recording from the microphone.
    #[arg(long, value_name = "AUDIO_PATH")]
    pub file: Option<PathBuf>,

    /// With `--file`: print the proposed items, checked and with the tasks they change looked up,
    /// instead of Review, and write nothing. Ignores `--yes`; works with `--json`.
    #[arg(long)]
    pub dry_run: bool,
}

/// Options of `taskvoice meeting` itself. They apply to recording or processing a new meeting
/// only, so they are rejected when a nested subcommand (`list`, `show`, …) is given; see
/// `Cli::flag_problem`.
#[derive(Debug, Args, Default)]
pub struct MeetingArgs {
    /// The meeting's title (the language model writes one if you leave it out).
    #[arg(long, value_name = "TITLE")]
    pub title: Option<String>,

    /// Who takes part, separated by commas or given more than once: helps to spell the names and
    /// to give each task its owner.
    #[arg(short = 'a', long = "attendees", value_name = "NAMES")]
    pub attendees: Vec<String>,

    /// Summarize a recording instead of recording now (long WAV files are split up).
    #[arg(long, value_name = "AUDIO_PATH")]
    pub file: Option<PathBuf>,

    /// Summarize a written transcript instead (`-` reads standard input).
    #[arg(long, value_name = "TEXT_PATH", conflicts_with = "file")]
    pub transcript: Option<PathBuf>,

    /// Write the note to this file, in Markdown.
    #[arg(short = 'o', long, value_name = "MD_PATH")]
    pub output: Option<PathBuf>,

    /// Also record what this computer plays (the other side of a call), mixed with the
    /// microphone. Off unless given; tell everyone in the call. The source is
    /// `meeting.system_audio_device` (macOS: default output when unset).
    #[arg(long, conflicts_with_all = ["file", "transcript"])]
    pub system_audio: bool,

    /// Write only the note; do not propose tasks.
    #[arg(long)]
    pub no_tasks: bool,

    /// Record from this microphone or loopback device instead of `audio.device`.
    #[arg(long, value_name = "DEVICE", help_heading = ADVANCED, hide_short_help = true)]
    pub device: Option<String>,

    /// Seconds of audio sent to the speech server at a time (overrides the config).
    #[arg(
        long,
        value_name = "SECS",
        value_parser = parse_count_u64,
        allow_negative_numbers = true,
        help_heading = ADVANCED,
        hide_short_help = true
    )]
    pub chunk_secs: Option<u64>,

    /// Transcribe only after the recording stops, not while it runs.
    #[arg(long, help_heading = ADVANCED, hide_short_help = true)]
    pub no_live_transcribe: bool,

    /// Keep the recorded audio after it was transcribed.
    #[arg(long, help_heading = ADVANCED, hide_short_help = true)]
    pub keep_audio: bool,

    /// Ask the speech server to tell speakers apart for this meeting: `off`, `diarized_json`
    /// (OpenAI style) or `diarize` (Mistral style); overrides `meeting.speakers`.
    #[arg(
        long,
        value_name = "MODE",
        value_parser = parse_speaker_labels,
        conflicts_with = "transcript",
        help_heading = ADVANCED,
        hide_short_help = true
    )]
    pub speakers: Option<SpeakerLabels>,

    /// Also propose a one-line summary of the meeting as a finding in Review.
    #[arg(long, help_heading = ADVANCED, hide_short_help = true)]
    pub log_summary: bool,

    #[command(subcommand)]
    pub action: Option<MeetingCommand>,
}

#[derive(Debug, Subcommand)]
pub enum MeetingCommand {
    /// List saved meetings with their date, title and status.
    ///
    /// Each row shows the meeting ID, date, duration, project, title and status.
    #[command(visible_alias = "ls")]
    List(MeetingListArgs),

    /// Show a saved meeting's summary (`latest` or an ID prefix).
    Show(MeetingShowArgs),

    /// Transcribe what failed again and summarize a meeting anew.
    ///
    /// Only the parts of the recording that failed or were never transcribed are sent again; then the
    /// saved meeting is summarized again.
    Reprocess(MeetingReprocessArgs),

    /// A copy of a meeting's note to share, on stdout or in a file.
    ///
    /// It leaves out the transcript, bookmarks, meeting ID, warnings and task numbers, and shows
    /// your home folder as `~`.
    Share(MeetingShareArgs),

    /// Delete a saved meeting and its stored audio, if any.
    #[command(visible_alias = "rm")]
    Delete(MeetingDeleteArgs),
}

#[derive(Debug, Args, Default)]
pub struct MeetingListArgs {
    /// Show meetings across all projects instead of scoping to the active repository.
    #[arg(long)]
    pub all: bool,

    /// Maximum number of recent meetings to display.
    #[arg(short = 'n', long, default_value_t = 20, value_parser = parse_count, allow_negative_numbers = true)]
    pub limit: usize,
}

#[derive(Debug, Args)]
pub struct MeetingShowArgs {
    /// Meeting ID, unique ID prefix, or `latest` (defaults to `latest`).
    #[arg(default_value = "latest")]
    pub id: String,

    /// Search across all projects instead of scoping to the active repository.
    #[arg(long)]
    pub all: bool,

    /// Include the full timestamped transcript below the summary.
    #[arg(long)]
    pub transcript: bool,

    /// Print raw Markdown without terminal ANSI styling.
    #[arg(long)]
    pub raw: bool,
}

#[derive(Debug, Args)]
pub struct MeetingReprocessArgs {
    /// Meeting ID, unique ID prefix, or `latest` (defaults to `latest`).
    #[arg(default_value = "latest")]
    pub id: String,

    /// Search across all projects instead of scoping to the active repository.
    #[arg(long)]
    pub all: bool,

    /// Override meeting title during reprocessing.
    #[arg(long, value_name = "TITLE")]
    pub title: Option<String>,

    /// Override attendee names (comma-separated or repeatable).
    #[arg(short = 'a', long = "attendees", value_name = "NAMES")]
    pub attendees: Vec<String>,

    /// Write the updated Markdown summary to this path.
    #[arg(short = 'o', long, value_name = "MD_PATH")]
    pub output: Option<PathBuf>,

    /// Update only the note; do not propose tasks.
    #[arg(long)]
    pub no_tasks: bool,

    /// Propose the tasks again even if some of this meeting were saved before.
    #[arg(long)]
    pub recommit: bool,

    /// Also propose a one-line meeting summary as a finding in Review.
    #[arg(long)]
    pub log_summary: bool,

    /// Ask the speech server to tell speakers apart in any parts still to transcribe:
    /// `off`, `diarized_json` (OpenAI style), or `diarize` (Mistral style). Defaults to the
    /// meeting's original mode, else `meeting.speakers`.
    #[arg(long, value_name = "MODE", value_parser = parse_speaker_labels)]
    pub speakers: Option<SpeakerLabels>,

    /// Ask the model again for this one section of the note and replace only it: the rest of the
    /// note, including your own edits, stays byte for byte. Refused when the note no longer
    /// clearly has that section. Writes no tasks.
    #[arg(
        long,
        value_enum,
        value_name = "SECTION",
        conflicts_with_all = ["title", "attendees", "output", "recommit", "log_summary", "speakers"]
    )]
    pub section: Option<MeetingSection>,
}

/// A section of a meeting note that `meeting reprocess --section` writes again.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum MeetingSection {
    /// The executive summary.
    Summary,
    /// The key decisions.
    Decisions,
    /// The discussion topics.
    Topics,
    /// The action items and findings.
    Actions,
    /// The open questions.
    Questions,
}

#[derive(Debug, Args)]
pub struct MeetingShareArgs {
    /// Meeting ID, unique ID prefix, or `latest` (defaults to `latest`).
    #[arg(default_value = "latest")]
    pub id: String,

    /// Search across all projects instead of scoping to the active repository.
    #[arg(long)]
    pub all: bool,

    /// Write the copy to this file instead of printing it. Shows the exact text first and asks
    /// (without a terminal, pass `--yes`). Never replaces a meeting's own note.
    #[arg(short = 'o', long, value_name = "PATH")]
    pub output: Option<PathBuf>,

    /// Include the transcript.
    #[arg(long)]
    pub transcript: bool,

    /// Include the bookmarks and the notes typed with them.
    #[arg(long)]
    pub bookmarks: bool,
}

#[derive(Debug, Args)]
pub struct MeetingDeleteArgs {
    /// Meeting ID or unique ID prefix to delete.
    pub id: String,

    /// Search across all projects instead of scoping to the active repository.
    #[arg(long)]
    pub all: bool,

    /// Also delete the exported Markdown note file if it still exists.
    #[arg(long)]
    pub delete_markdown: bool,
}

#[derive(Debug, Args)]
pub struct TextArgs {
    /// What you would say, in your own words (reads stdin if omitted and stdin is piped).
    #[arg(value_name = "INPUT")]
    pub input: Vec<String>,

    /// Print the proposed items, checked and with the tasks they change looked up, instead of
    /// Review, and write nothing. Ignores `--yes`; works with `--json`.
    #[arg(long)]
    pub dry_run: bool,
}

#[derive(Debug, Args)]
pub struct QuickAddArgs {
    /// Task description (reads stdin if omitted and stdin is piped).
    #[arg(value_name = "TEXT")]
    pub text: Vec<String>,

    /// Due date: `today`, `tomorrow`, a weekday such as `fri`, `friday` or `next friday` (the
    /// next one, never today), `next week` (in 7 days), `+Nd` (N days), `+Nw` (N weeks),
    /// `YYYY-MM-DD` or `YYYY-MM-DDTHH:MM[:SS]` (a bare date gets `behavior.default_due_time`).
    #[arg(long, value_name = "DATE", value_parser = parse_date_flag)]
    pub due: Option<String>,

    /// Hide the task until this date, in the same forms as `--due` (a bare date means 09:00).
    #[arg(long, value_name = "DATE", value_parser = parse_date_flag)]
    pub wait: Option<String>,

    /// Priority (`H`, `M`, or `L`).
    #[arg(long, value_name = "H|M|L", value_parser = parse_priority_flag)]
    pub priority: Option<String>,

    /// Additional tag(s) to attach (repeatable).
    #[arg(short = 't', long = "tag", value_name = "TAG", value_parser = parse_tag_flag)]
    pub tags: Vec<String>,

    /// Create as a global task (no project) even when inside a Git repository.
    #[arg(long)]
    pub global: bool,
}

#[derive(Debug, Args)]
pub struct QuickNoteArgs {
    /// Finding text (reads stdin if omitted and stdin is piped).
    #[arg(value_name = "TEXT")]
    pub text: Vec<String>,

    /// Additional tag(s) to attach (repeatable).
    #[arg(short = 't', long = "tag", value_name = "TAG", value_parser = parse_tag_flag)]
    pub tags: Vec<String>,

    /// Log as a global finding (no project) even when inside a Git repository.
    #[arg(long)]
    pub global: bool,

    /// Code the finding is about: a file or folder in the repository, relative to the current
    /// folder or the repository root, optionally with a line or range (`src/x.rs:42`,
    /// `src/x.rs:40-52`). Saved as a `ref: PATH:LINE@COMMIT` annotation (repeatable, up to 10).
    #[arg(long = "ref", value_name = "PATH[:LINE[-END]]")]
    pub refs: Vec<String>,
}

#[derive(Debug, Args, Default)]
pub struct TodayArgs {
    /// Show tasks across all projects instead of scoping to the active repo.
    #[arg(long)]
    pub all: bool,
}

#[derive(Debug, Args, Default)]
pub struct TriageArgs {
    /// Go through the tasks of every project instead of only this repository's.
    #[arg(long)]
    pub all: bool,

    /// Minimum untouched age in days before a task enters triage.
    #[arg(long, default_value_t = 14, value_parser = parse_stale_days, allow_negative_numbers = true)]
    pub stale_days: u64,
}

#[derive(Debug, Args)]
pub struct DoneArgs {
    /// Task numeric ID, UUID, or words from its description or tags. A task that contains
    /// every word (or the whole phrase) is completed; when only some words match, `done` shows
    /// the closest tasks with the words found and missing, and asks first.
    #[arg(value_name = "ID_OR_QUERY")]
    pub query: Vec<String>,

    /// Search across all projects instead of only the active repository.
    #[arg(long)]
    pub all: bool,

    /// When several tasks contain every word of the query, complete the top-ranked one instead
    /// of failing (`--yes` alone refuses an ambiguous query). A weak match, where some words
    /// are missing, is never completed without asking.
    #[arg(long)]
    pub first: bool,
}

/// The coding agent whose session `taskvoice harvest` reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum HarvestAgent {
    /// Claude Code (`SessionEnd` hook).
    Claude,
    /// OpenAI Codex (`SessionEnd` hook).
    Codex,
}

impl HarvestAgent {
    /// The agent's name for people.
    pub fn label(self) -> &'static str {
        match self {
            Self::Claude => "Claude Code",
            Self::Codex => "Codex",
        }
    }

    /// The value of `--agent`.
    pub fn name(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
        }
    }
}

#[derive(Debug, Args)]
pub struct HarvestArgs {
    /// The agent whose hook runs this.
    #[arg(long, value_enum, value_name = "AGENT")]
    pub agent: HarvestAgent,
}

#[derive(Debug, Args)]
pub struct HarvestWorkerArgs {
    #[arg(long, value_enum)]
    pub agent: HarvestAgent,

    /// The session's transcript, as the hook named it.
    #[arg(long, value_name = "PATH")]
    pub transcript: PathBuf,
}

/// Limits for `taskvoice mcp`, enforced on every call (not only by hiding tools).
#[derive(Debug, Args, Default)]
pub struct McpArgs {
    /// Offer only the tools that read: listing, searching and meeting notes. Calls to tools that
    /// change tasks are refused.
    #[arg(long)]
    pub read_only: bool,

    /// Confine every call to this project and its subprojects: other projects, `all_projects`,
    /// `any_project`, and `cwd` or `project` arguments that point elsewhere are refused.
    #[arg(long, value_name = "PROJECT", value_parser = parse_project)]
    pub lock_project: Option<String>,
}

#[derive(Debug, Args, Default)]
pub struct ToggleArgs {
    /// Override working directory recorded in PID metadata.
    #[arg(long, hide = true)]
    pub cwd: Option<PathBuf>,

    /// Start recording unless a recording runs already (for push-to-talk: bind it to the key
    /// going down). Repeating it does nothing.
    #[arg(long, conflicts_with = "stop")]
    pub start: bool,

    /// Stop the recording if one runs, and save it (bind it to the key going up). Without a
    /// recording it does nothing, and a `--start` pressed before it but still starting is
    /// stopped too.
    #[arg(long)]
    pub stop: bool,

    /// Save nothing yet: the whole capture waits in `taskvoice inbox`, whatever
    /// `behavior.hotkey_inbox` says.
    #[arg(long, conflicts_with = "no_inbox")]
    pub inbox: bool,

    /// Save everything at once, changes to existing tasks included, even when
    /// `behavior.hotkey_inbox` is on.
    #[arg(long)]
    pub no_inbox: bool,
}

#[derive(Debug, Args)]
pub struct CaptureWorkerArgs {
    /// Working directory captured when recording started.
    #[arg(long)]
    pub cwd: Option<PathBuf>,

    /// Explicit PID file path for worker lifecycle management.
    #[arg(long)]
    pub pid_file: Option<PathBuf>,

    /// Queue the whole capture in the inbox (as `toggle --inbox`).
    #[arg(long, conflicts_with = "no_inbox")]
    pub inbox: bool,

    /// Save the whole capture (as `toggle --no-inbox`).
    #[arg(long)]
    pub no_inbox: bool,
}

#[derive(Debug, Args)]
pub struct AskArgs {
    /// Question to ask; if omitted, captures a spoken question from the microphone.
    #[arg(value_name = "QUESTION")]
    pub question: Vec<String>,

    /// Query across all Taskwarrior projects instead of scoping to the active repo.
    #[arg(long)]
    pub all: bool,

    /// Use an existing audio file for the spoken question.
    #[arg(long, value_name = "PATH", conflicts_with = "question")]
    pub file: Option<PathBuf>,

    /// After the answer, show each task or finding it cites in full: its description, every
    /// annotation, its dates and the UUID to open it with. A terminal shows a one-line list
    /// without it; `--json` always includes `sources`.
    #[arg(long)]
    pub sources: bool,
}

#[derive(Debug, Args)]
pub struct FindingsArgs {
    /// Words to search for. Every word must appear in the description, project, a tag or an
    /// annotation; letter case is ignored and words are matched exactly as typed (`LR`, `C++`,
    /// `lr=1e-2`). A word of one or two characters must stand alone. Put a phrase in double
    /// quotes, and `--` before a word that starts with a dash.
    #[arg(value_name = "QUERY")]
    pub query: Vec<String>,

    /// Only findings with this tag; repeat to require several (e.g. `-t lora -t opt`).
    #[arg(short = 't', long, value_name = "TAG", value_parser = parse_tag_flag)]
    pub tag: Vec<String>,

    /// Only findings logged on or after DATE: `YYYY-MM-DD`, `today`, `yesterday`, or a number
    /// of days back (`7` or `7d`).
    #[arg(long, value_name = "DATE", value_parser = parse_date_bound_flag)]
    pub since: Option<NaiveDate>,

    /// Only findings logged on or before DATE (same forms as `--since`).
    #[arg(long, value_name = "DATE", value_parser = parse_date_bound_flag)]
    pub until: Option<NaiveDate>,

    /// Only findings logged on a Git branch: `--branch=NAME`, or `--branch` alone for the
    /// branch the repository is on now.
    #[arg(
        long,
        value_name = "NAME",
        num_args = 0..=1,
        require_equals = true,
        default_missing_value = ""
    )]
    pub branch: Option<String>,

    /// Display attached annotations (`git:`, `transcript:`, etc.) beneath each finding.
    #[arg(short = 'v', long)]
    pub verbose: bool,

    /// Show findings across all projects instead of only the active repository.
    #[arg(long)]
    pub all: bool,

    /// Maximum number of recent findings to display.
    #[arg(short = 'n', long, default_value_t = 25, value_parser = parse_count, allow_negative_numbers = true)]
    pub limit: usize,
}

#[derive(Debug, Args, Default)]
pub struct StatusArgs {
    /// Print a single compact line, for the shell hook from `taskvoice install shell`.
    #[arg(long)]
    pub oneline: bool,

    /// Stay silent when status was already shown for this repository within this window:
    /// `30s`, `60m`, `2h`, or a bare number of minutes (`30` = 30 minutes).
    #[arg(long, value_name = "DURATION", value_parser = parse_cooldown_flag, allow_negative_numbers = true)]
    pub cooldown: Option<u64>,
}

#[derive(Debug, Args)]
pub struct DigestArgs {
    /// Lookback window in days.
    #[arg(long, default_value_t = 7, value_parser = parse_lookback, allow_negative_numbers = true)]
    pub since: u64,

    /// Include all projects instead of only the active repository.
    #[arg(long)]
    pub all: bool,

    /// Ask the language model for a summary in 3–5 points (the digest is still printed, with a
    /// warning, when the model does not answer).
    #[arg(long)]
    pub summarize: bool,
}

#[derive(Debug, Args, Default)]
pub struct StandupArgs {
    /// Report what was done since this day instead of since the last working day: `YYYY-MM-DD`,
    /// `yesterday`, or a number of days ago (`3` or `3d`).
    #[arg(long, value_name = "DAY", value_parser = parse_standup_since, allow_negative_numbers = true)]
    pub since: Option<StandupSince>,

    /// Include all projects instead of only the active repository.
    #[arg(long)]
    pub all: bool,
}

/// The first day `taskvoice standup --since` reports on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StandupSince {
    Day(NaiveDate),
    DaysAgo(u64),
}

impl StandupSince {
    /// The day this names, counting from `today`.
    pub(crate) fn day(self, today: NaiveDate) -> Option<NaiveDate> {
        match self {
            Self::Day(day) => Some(day),
            Self::DaysAgo(days) => today.checked_sub_days(Days::new(days)),
        }
    }
}

fn parse_standup_since(raw: &str) -> Result<StandupSince, String> {
    let raw = raw.trim();
    if is_negative_number(raw.strip_suffix(['d', 'D']).unwrap_or(raw)) {
        return Err(NEGATIVE.into());
    }
    if raw.eq_ignore_ascii_case("yesterday") {
        return Ok(StandupSince::DaysAgo(1));
    }
    let days = raw.strip_suffix(['d', 'D']).unwrap_or(raw);
    if let Ok(days) = days.parse::<u64>() {
        lookback_cutoff(days).map_err(|err| err.to_string())?;
        return Ok(StandupSince::DaysAgo(days));
    }
    NaiveDate::parse_from_str(raw, "%Y-%m-%d")
        .map(StandupSince::Day)
        .map_err(|_| "expected YYYY-MM-DD, `yesterday` or a number of days such as `3d`".into())
}

#[derive(Debug, Args)]
pub struct PerfArgs {
    /// Maximum records after applying --since (0 means no limit).
    #[arg(long, default_value_t = 50, value_parser = parse_count, allow_negative_numbers = true)]
    pub last: usize,

    /// Only include records from the last N days (0 starts at the current instant).
    #[arg(long, value_name = "DAYS", value_parser = parse_lookback, allow_negative_numbers = true)]
    pub since: Option<u64>,
}

#[derive(Debug, Args, Default)]
pub struct RetryArgs {
    /// File name or prefix of the saved capture to retry or drop (defaults to the newest).
    #[arg(value_name = "NAME")]
    pub id: Option<String>,

    /// List saved captures and their metadata without retrying.
    #[arg(long, conflicts_with_all = ["drop", "id"])]
    pub list: bool,

    /// Delete/discard the targeted saved capture instead of retrying it (without NAME, asks for confirmation unless --yes).
    #[arg(long)]
    pub drop: bool,

    /// Print the saved capture's proposed items, checked and with the tasks they change looked
    /// up, instead of Review, and write nothing: the capture stays queued. Ignores `--yes`;
    /// works with `--json`.
    #[arg(long, conflicts_with_all = ["list", "drop"])]
    pub dry_run: bool,
}

#[derive(Debug, Args, Default)]
pub struct InboxArgs {
    /// The capture to open or discard: its number in the list, or its file name or the start of
    /// it (default: the oldest).
    #[arg(value_name = "N|NAME")]
    pub name: Option<String>,

    /// List what waits, oldest first: its number, when, the project, where it came from or what
    /// failed, and the start of the words.
    #[arg(long, conflicts_with_all = ["drop", "name"])]
    pub list: bool,

    /// Discard the capture for good instead of opening it. Shows it and asks first, unless you
    /// give the file name.
    #[arg(long)]
    pub drop: bool,
}

#[derive(Debug, Args, Default)]
pub struct ImportArgs {
    /// The folder to take new recordings from (not its subfolders).
    #[arg(value_name = "DIR")]
    pub dir: PathBuf,
}

#[derive(Debug, Args, Default)]
pub struct UndoArgs {
    /// Preview which changes would be reverted without modifying Taskwarrior.
    #[arg(long)]
    pub dry_run: bool,

    /// Revert what can still be reverted and drop the changes that conflict with a task's
    /// current state (for example a task you edited since) from undo history, so the next
    /// `undo` reaches older changes. Without it, nothing is dropped.
    #[arg(long)]
    pub skip_conflicts: bool,

    /// Also show the batch ID (`--json` always includes it).
    #[arg(short = 'v', long)]
    pub verbose: bool,
}

#[derive(Debug, Args, Default)]
pub struct DoctorArgs {
    /// Show every check, also those that passed or were skipped (`--json` always does).
    #[arg(long)]
    pub all: bool,

    /// Skip the microphone check (useful in CI or on a machine without a microphone). Setting
    /// `TASKVOICE_DOCTOR_SKIP_MIC` to true, yes, on or 1 does the same.
    #[arg(long)]
    pub skip_mic: bool,

    /// Skip the speech server: send nothing to it.
    #[arg(long)]
    pub skip_asr: bool,

    /// Skip the language model: send nothing to its server.
    #[arg(long)]
    pub skip_llm: bool,

    /// Also send a test notification the way captures do, and say which notifier took it.
    #[arg(long)]
    pub notify: bool,
}

#[derive(Debug, Args, Default)]
pub struct TrustArgs {
    /// The repository, a folder in it, or its `.taskvoice.toml`; defaults to the repository you
    /// are in.
    #[arg(value_name = "PATH", conflicts_with = "list")]
    pub path: Option<PathBuf>,

    /// List every approval and refusal, and whether the settings changed since.
    #[arg(long, conflicts_with = "revoke")]
    pub list: bool,

    /// Forget the decision: the settings are no longer used, and interactive captures ask
    /// again.
    #[arg(long)]
    pub revoke: bool,
}

#[derive(Debug, Args, Default)]
pub struct SpellingsArgs {
    #[command(subcommand)]
    pub action: Option<SpellingsCommand>,
}

#[derive(Debug, Subcommand)]
pub enum SpellingsCommand {
    /// List the remembered spellings and where each applies (the default).
    List,

    /// Remember how a word is spelled, for this project's captures.
    ///
    /// `-p` names another project; `--global` uses the spelling in every project.
    Add {
        /// The word as it should be written, for example `LoRA`.
        #[arg(value_name = "SPELLING")]
        spelling: String,

        /// What the speech server wrote instead, kept for the list (never sent).
        #[arg(long, value_name = "WORDS")]
        heard: Option<String>,

        /// Use the spelling in every project.
        #[arg(long)]
        global: bool,
    },

    /// Forget a spelling remembered for this project.
    ///
    /// `-p` names another project; `--global` forgets the one for every project.
    #[command(visible_alias = "rm")]
    Remove {
        /// The spelling to forget; letter case does not matter.
        #[arg(value_name = "SPELLING")]
        spelling: String,

        /// Forget the one remembered for every project instead.
        #[arg(long)]
        global: bool,
    },
}

#[derive(Debug, Args)]
pub struct ConfigArgs {
    #[command(subcommand)]
    pub action: ConfigCommand,
}

#[derive(Debug, Subcommand)]
pub enum ConfigCommand {
    /// Print the path of the config file taskvoice reads.
    ///
    /// That is `--config`, `TASKVOICE_CONFIG` or the default, whether or not the file exists yet.
    Path,

    /// Print one setting, or those you changed; never a key.
    ///
    /// Without a name, lists the settings that differ from their defaults and whether the config
    /// file or the environment sets each. The values are the ones in effect; API keys are never
    /// shown.
    Get {
        /// The setting, as `table.key` (for example `asr.timeout_secs`), or `vocabulary`.
        #[arg(value_name = "SETTING")]
        setting: Option<String>,
        /// List every setting, also those at their default (`--json` always does).
        #[arg(long, conflicts_with = "setting")]
        all: bool,
    },

    /// Change one setting in the config file.
    ///
    /// Keeps the file's comments and other settings; creates the file (readable only by you)
    /// when there is none.
    Set {
        /// The setting, as `table.key` (for example `llm.base_url`).
        #[arg(value_name = "SETTING")]
        setting: String,
        /// The new value: text, a whole number, true/false, or comma-separated terms for
        /// `vocabulary`. `-` reads it from standard input (not shown on a terminal), which keeps
        /// a key out of your shell history.
        #[arg(value_name = "VALUE", allow_hyphen_values = true)]
        value: String,
    },

    /// Remove a setting from the config file, so its default applies again.
    Unset {
        /// The setting, as `table.key`.
        #[arg(value_name = "SETTING")]
        setting: String,
    },

    /// Open the config file in your editor, then check it.
    ///
    /// The editor is `$VISUAL` or `$EDITOR` (`vi` by default).
    Edit,

    /// Print the example config file with every setting and its default.
    ///
    /// Each setting comes with a comment that explains it.
    Example,
}

#[derive(Debug, Args)]
pub struct ContextArgs {
    /// Include tasks and findings across all projects instead of only the active repo.
    #[arg(long)]
    pub all: bool,

    /// Print nothing and exit 0 outside a Git repository (for coding-agent session hooks).
    #[arg(long, conflicts_with = "all")]
    pub repo_only: bool,

    /// Output format for the context brief.
    #[arg(long, value_enum, default_value_t = ContextFormat::Md)]
    pub format: ContextFormat,

    /// Leave findings out of the context brief.
    #[arg(long)]
    pub no_findings: bool,

    /// Maximum number of open tasks to include (unlimited when omitted).
    #[arg(long, value_parser = parse_count, allow_negative_numbers = true)]
    pub limit: Option<usize>,

    /// Maximum number of recent findings to include.
    #[arg(long, default_value_t = 15, value_parser = parse_count, allow_negative_numbers = true)]
    pub findings_limit: usize,
}

#[derive(Debug, Args, Default)]
pub struct PauseArgs {
    /// What you were doing and what comes next (reads stdin if omitted and stdin is piped).
    #[arg(value_name = "NOTE")]
    pub note: Vec<String>,
}

#[derive(Debug, Args, Default)]
pub struct ResumeArgs {
    /// Delete the note after showing it.
    #[arg(long)]
    pub clear: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum ContextFormat {
    Md,
    Json,
}

#[derive(Debug, Args)]
pub struct InstallArgs {
    /// What to set up. Without it, `taskvoice install` lists every target by what it is for.
    #[arg(value_enum)]
    pub target: InstallTarget,

    /// Make the change instead of printing it: append free keys to kitty.conf (`kitty`), run the
    /// agent's own `mcp add` command (`claude`, `codex`, `gemini`, `agy`), add one entry to its
    /// JSON settings, keeping the rest and a backup (`cursor`, `vscode`, `claude-desktop`), add
    /// the session-end hook the same way (`claude-harvest`, `codex-harvest`), or write the
    /// reusable agent skill (`skill`). The other targets only print text.
    #[arg(long)]
    pub apply: bool,

    /// With `install shell`: print a hook for this shell that is active once loaded, e.g.
    /// `eval "$(taskvoice install shell --shell zsh)"` in ~/.zshrc.
    #[arg(long, value_enum, value_name = "SHELL")]
    pub shell: Option<ShellKind>,

    /// With `install hotkey`: print the recipe for this tool.
    #[arg(long, value_enum, value_name = "NAME")]
    pub tool: Option<HotkeyTool>,

    /// With `install skill --apply`: destination for `taskvoice/SKILL.md` (defaults to `agents`,
    /// i.e. ~/.agents/skills/taskvoice/SKILL.md).
    #[arg(long, value_enum, value_name = "DESTINATION")]
    pub to: Option<SkillDestination>,

    /// With `install skill --apply`: install `taskvoice/SKILL.md` inside this skills folder
    /// instead of a built-in destination.
    #[arg(long, value_name = "DIR", conflicts_with = "to")]
    pub dir: Option<PathBuf>,
}

/// The date forms `--due` / `--wait` accept, one example each, for error messages. Their help
/// describes them.
pub const CLI_DATE_FORMS: &str = "`tomorrow`, a weekday such as `fri`, `next week`, `+3d`, `+2w`, `2027-01-15` or `2027-01-15T14:30`";

/// Clap value parser for `--due` / `--wait`: rejects a value [`resolve_cli_date`] cannot read
/// while parsing arguments, naming the flag and the accepted forms. The value is resolved again
/// when the command runs, with the configured default time of day.
pub fn parse_date_flag(raw: &str) -> Result<String, String> {
    // Midday cannot fall into a daylight-saving gap, so only the form is checked here.
    resolve_cli_date_or_reason(raw, "12:00:00").map(|_| raw.trim().to_string())
}

/// Resolve shorthand dates (`today`, `tomorrow`, `friday`, `next week`, `+7d`, `+2w`) or ISO
/// dates for CLI flags.
pub fn resolve_cli_date(raw: &str, default_due_time: &str) -> anyhow::Result<String> {
    resolve_cli_date_or_reason(raw, default_due_time)
        .map_err(|reason| anyhow::anyhow!("invalid date `{}`: {reason}", raw.trim()))
}

/// How many days after `today` the next `name` (`mon` or `monday`, in lower case) is: 1 to 7, so
/// the name of today's weekday means a week from now. `None` for anything else.
fn days_until_weekday(name: &str, today: Weekday) -> Option<u64> {
    const NAMES: [&str; 7] = [
        "monday",
        "tuesday",
        "wednesday",
        "thursday",
        "friday",
        "saturday",
        "sunday",
    ];
    let wanted = NAMES
        .iter()
        .position(|day| *day == name || day[..3] == *name)?;
    let ahead = (wanted + 7 - today.num_days_from_monday() as usize) % 7;
    Some(if ahead == 0 { 7 } else { ahead as u64 })
}

/// [`resolve_cli_date`], with the reason a value is rejected.
fn resolve_cli_date_or_reason(raw: &str, default_due_time: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    let lower = trimmed.to_ascii_lowercase();
    let today = Local::now().date_naive();

    let days = match lower.as_str() {
        "today" => Some(0),
        "tomorrow" => Some(1),
        _ if lower.starts_with('+') => {
            let offset = &lower[1..];
            let (n, factor) = if let Some(n) = offset.strip_suffix('d') {
                (n, 1)
            } else if let Some(n) = offset.strip_suffix('w') {
                (n, 7)
            } else {
                return Err(format!("expected {CLI_DATE_FORMS}"));
            };
            if n.is_empty() || !n.bytes().all(|byte| byte.is_ascii_digit()) {
                return Err(format!("expected {CLI_DATE_FORMS}"));
            }
            Some(
                n.parse::<u64>()
                    .ok()
                    .and_then(|n| n.checked_mul(factor))
                    .ok_or_else(|| {
                        format!("expected {CLI_DATE_FORMS} within the supported date range")
                    })?,
            )
        }
        name => match name.strip_prefix("next ").map(str::trim_start) {
            Some("week") => Some(7),
            // People disagree whether "next Friday" skips the coming one; here it never does.
            next_day => days_until_weekday(next_day.unwrap_or(name), today.weekday()),
        },
    };
    let candidate = match days {
        Some(days) => today
            .checked_add_days(Days::new(days))
            .ok_or_else(|| "relative date is outside the supported range".to_string())?
            .format("%Y-%m-%d")
            .to_string(),
        None => trimmed.to_string(),
    };

    normalize_due(&candidate, default_due_time).map_err(|err| match err {
        // `normalize_due` reports a value it cannot read as the value itself, and a date-time
        // that does not exist locally (a daylight-saving gap) with the reason appended.
        InputError::InvalidDue { raw: detail } if detail != candidate => detail,
        _ => format!("expected {CLI_DATE_FORMS}"),
    })
}

/// Parse cooldown durations such as `60m`, `2h`, `30s`, or bare minutes (`60`).
pub fn parse_cooldown_secs(raw: &str) -> anyhow::Result<u64> {
    let trimmed = raw.trim().to_ascii_lowercase();
    if trimmed.is_empty() || trimmed == "0" {
        return Ok(0);
    }
    let (number, unit_secs) = if let Some(s) = trimmed.strip_suffix('s') {
        (s, 1)
    } else if let Some(m) = trimmed.strip_suffix('m') {
        (m, 60)
    } else if let Some(h) = trimmed.strip_suffix('h') {
        (h, 3600)
    } else {
        (trimmed.as_str(), 60)
    };
    match number.trim().parse::<u64>() {
        Ok(n) => n
            .checked_mul(unit_secs)
            .ok_or_else(|| anyhow::anyhow!("duration exceeds the supported range")),
        Err(_) => bail!("invalid duration `{}`: {COOLDOWN_FORMS}", raw.trim()),
    }
}

const COOLDOWN_FORMS: &str =
    "expected `30s`, `60m`, `2h`, or a bare number of minutes (`30` = 30 minutes)";

/// Clap value parser for `status --cooldown`, in seconds.
pub fn parse_cooldown_flag(raw: &str) -> Result<u64, String> {
    if is_negative_number(raw) {
        return Err(NEGATIVE.into());
    }
    if raw.trim().is_empty() {
        return Err(format!("invalid duration ``: {COOLDOWN_FORMS}"));
    }
    parse_cooldown_secs(raw).map_err(|err| err.to_string())
}

fn parse_priority_flag(raw: &str) -> Result<String, String> {
    Priority::parse_loose(raw)
        .map(|p| p.as_str().to_string())
        .ok_or_else(|| format!("invalid priority `{}` (expected H, M, or L)", raw.trim()))
}

/// Clap value parser for `findings --since` / `--until`, relative to today's local date.
fn parse_date_bound_flag(raw: &str) -> Result<NaiveDate, String> {
    parse_date_bound(raw, Local::now().date_naive())
}

fn parse_tag_flag(raw: &str) -> Result<String, String> {
    sanitize_tag(raw).ok_or_else(|| format!("invalid or reserved Taskwarrior tag `{raw}`"))
}

/// Digest and performance windows share the same UTC cutoff. Recheck at execution
/// because callers can construct argument structs without going through clap.
pub(crate) fn lookback_cutoff(days: u64) -> anyhow::Result<DateTime<Utc>> {
    Utc::now()
        .checked_sub_days(Days::new(days))
        .ok_or_else(|| anyhow::anyhow!("lookback exceeds the supported date range"))
}

fn parse_lookback(raw: &str) -> Result<u64, String> {
    if is_negative_number(raw) {
        return Err(NEGATIVE.into());
    }
    let days = raw
        .parse::<u64>()
        .map_err(|_| "expected a nonnegative number of days")?;
    lookback_cutoff(days).map_err(|err| err.to_string())?;
    Ok(days)
}

/// The message for a negative number given to a flag that counts something. The flags accept
/// negative numbers (`allow_negative_numbers`) only to say this, instead of clap's "unexpected
/// argument '-1'".
const NEGATIVE: &str = "must be 0 or more";

fn is_negative_number(raw: &str) -> bool {
    raw.trim()
        .strip_prefix('-')
        .is_some_and(|digits| !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()))
}

/// Clap value parser for a count: a whole number of 0 or more.
fn parse_count(raw: &str) -> Result<usize, String> {
    parse_count_u64(raw).and_then(|n| usize::try_from(n).map_err(|_| "is too large".to_string()))
}

/// [`parse_count`] for a `u64`.
fn parse_count_u64(raw: &str) -> Result<u64, String> {
    if is_negative_number(raw) {
        return Err(NEGATIVE.into());
    }
    raw.trim()
        .parse::<u64>()
        .map_err(|_| "expected a whole number of 0 or more".to_string())
}

/// Clap value parser for `triage --stale-days`: a count of days Taskwarrior's date filter can
/// still subtract.
fn parse_stale_days(raw: &str) -> Result<u64, String> {
    let days = parse_count_u64(raw)?;
    if days > i64::MAX as u64 {
        return Err("is too large".into());
    }
    Ok(days)
}

fn parse_speaker_labels(raw: &str) -> Result<SpeakerLabels, String> {
    SpeakerLabels::parse(raw).ok_or_else(|| "expected off, diarized_json or diarize".to_string())
}

fn parse_project(raw: &str) -> Result<String, String> {
    sanitize_project(raw).ok_or_else(|| "expected a valid Taskwarrior project name".to_string())
}

/// The commands `taskvoice -h` lists after `taskvoice` itself: what a new user needs. Everything
/// else is in `taskvoice --help` ([`HELP_GROUPS`]).
const EVERYDAY_COMMANDS: &[&str] = &["add", "today", "ask", "undo", "try", "init"];

/// `taskvoice --help` lists the commands in these groups, in this order. Every visible command
/// is in exactly one group (a test checks it), so a new command needs a place here.
const HELP_GROUPS: &[(&str, &[&str])] = &[
    ("Capture", &["text", "inbox", "toggle", "import"]),
    (
        "Daily work",
        &[
            "today", "triage", "add", "note", "done", "undo", "ask", "findings", "status",
            "digest", "standup", "pause", "resume",
        ],
    ),
    ("Meetings", &["meeting"]),
    (
        "Setup & health",
        &["try", "init", "doctor", "config", "install"],
    ),
    (
        "Advanced",
        &[
            "record",
            "trust",
            "spellings",
            "perf",
            "context",
            "mcp",
            "harvest",
            "completions",
            "man",
        ],
    ),
];

/// Every global option, by argument ID. A command's help lists only those its entry in
/// [`GLOBALS_SHOWN`] names; the others are still accepted where they were, only not listed.
const GLOBAL_OPTIONS: &[&str] = &[
    "yes",
    "plain",
    "json",
    "overlay",
    "project",
    "no_project",
    "no_notify",
    "timings",
    "config",
    "instructions",
    "allow_fallback",
    "clipboard",
];

/// What a new capture uses: every global option.
const CAPTURE_GLOBALS: &[&str] = GLOBAL_OPTIONS;
/// What reprocessing saved words or a meeting uses: a capture's options but the clipboard.
const REPROCESS_GLOBALS: &[&str] = &[
    "yes",
    "plain",
    "json",
    "overlay",
    "project",
    "no_project",
    "no_notify",
    "timings",
    "config",
    "instructions",
    "allow_fallback",
];
/// What a command that lists or changes the tasks of a project uses.
const PROJECT_GLOBALS: &[&str] = &["plain", "json", "project", "no_project", "config"];

/// The global options each command's help lists, by command path (`meeting list`). A nested
/// command without an entry lists its parent's. Every visible top-level command has an entry
/// (a test checks it).
const GLOBALS_SHOWN: &[(&str, &[&str])] = &[
    ("record", CAPTURE_GLOBALS),
    ("text", CAPTURE_GLOBALS),
    ("meeting", REPROCESS_GLOBALS),
    ("meeting list", PROJECT_GLOBALS),
    ("meeting show", PROJECT_GLOBALS),
    (
        "meeting share",
        &["yes", "plain", "json", "project", "no_project", "config"],
    ),
    (
        "meeting delete",
        &["yes", "plain", "json", "project", "no_project", "config"],
    ),
    (
        "toggle",
        &[
            "json",
            "project",
            "no_project",
            "no_notify",
            "config",
            "instructions",
            "allow_fallback",
        ],
    ),
    ("inbox", REPROCESS_GLOBALS),
    ("import", PROJECT_GLOBALS),
    (
        "today",
        &[
            "plain",
            "json",
            "overlay",
            "project",
            "no_project",
            "config",
        ],
    ),
    (
        "triage",
        &[
            "plain",
            "json",
            "overlay",
            "project",
            "no_project",
            "config",
        ],
    ),
    (
        "add",
        &[
            "plain",
            "json",
            "project",
            "no_project",
            "no_notify",
            "config",
        ],
    ),
    (
        "note",
        &[
            "plain",
            "json",
            "project",
            "no_project",
            "no_notify",
            "config",
        ],
    ),
    (
        "done",
        &[
            "yes",
            "plain",
            "json",
            "project",
            "no_project",
            "no_notify",
            "config",
        ],
    ),
    ("undo", &["plain", "json", "config"]),
    (
        "ask",
        &[
            "plain",
            "json",
            "overlay",
            "project",
            "no_project",
            "no_notify",
            "timings",
            "config",
        ],
    ),
    ("findings", PROJECT_GLOBALS),
    ("status", PROJECT_GLOBALS),
    ("digest", PROJECT_GLOBALS),
    ("standup", PROJECT_GLOBALS),
    ("pause", PROJECT_GLOBALS),
    ("resume", PROJECT_GLOBALS),
    ("context", PROJECT_GLOBALS),
    ("spellings", PROJECT_GLOBALS),
    ("perf", &["plain", "json", "config"]),
    ("doctor", PROJECT_GLOBALS),
    ("init", &["plain", "config"]),
    ("config", &["plain", "json", "config"]),
    ("config edit", &["plain", "config"]),
    ("config example", &[]),
    ("trust", &["yes", "plain", "json"]),
    ("install", &[]),
    ("mcp", &["project", "no_project", "config"]),
    ("harvest", &["project", "no_project", "config"]),
    ("try", &["plain"]),
    ("completions", &[]),
    ("man", &[]),
];

/// The terminal width help is written for: the grouped command list and every example block
/// are checked against it, so they never wrap in an 80-column terminal.
const HELP_WIDTH: usize = 80;

/// The clap command of [`Cli`] with what the derive cannot express: `-h` lists the
/// [`EVERYDAY_COMMANDS`] and `--help` every command by [`HELP_GROUPS`], and each command lists
/// only the global options in [`GLOBALS_SHOWN`], all of which stay accepted. Parsing, `--help`
/// and the man pages are made from it.
pub(crate) fn command() -> clap::Command {
    with_help_layout(Cli::command())
}

/// `cmd` (the derive's [`Cli`] command, adjusted) built, with the help layout of [`command`].
pub(crate) fn with_help_layout(mut cmd: clap::Command) -> clap::Command {
    // Global options reach the subcommands while the command is built; only then can each
    // subcommand's copies be hidden.
    cmd.build();
    let paths: Vec<Vec<String>> = subcommand_paths(&cmd);
    for path in paths {
        let shown = globals_shown(&path);
        let names: Vec<&str> = path.iter().map(String::as_str).collect();
        let sub = subcommand_mut(&mut cmd, &names);
        // `mut_args` keeps the arguments in place: the built command maps each flag to its
        // position, which `mut_arg` (remove, then append) would leave pointing elsewhere.
        *sub = std::mem::take(sub).mut_args(|arg| {
            let id = arg.get_id().as_str();
            if GLOBAL_OPTIONS.contains(&id) && !shown.contains(&id) {
                arg.hide(true)
            } else {
                arg
            }
        });
    }
    let (everyday, groups) = (everyday_commands(&cmd), grouped_commands(&cmd));
    // clap's list of subcommands knows no groups, so the lists stand in for `{before-help}`,
    // which can differ between `-h` and `--help`.
    cmd.before_help(everyday)
        .before_long_help(groups)
        .help_template(
            "{about-with-newline}\n{usage-heading} {usage}\n\n{before-help}Options:\n{options}{after-help}",
        )
}

/// The path of every visible subcommand, nested ones included (`["meeting", "list"]`).
fn subcommand_paths(cmd: &clap::Command) -> Vec<Vec<String>> {
    let mut paths = Vec::new();
    for sub in cmd.get_subcommands().filter(|sub| !sub.is_hide_set()) {
        if sub.get_name() == "help" {
            continue;
        }
        let path = vec![sub.get_name().to_string()];
        for mut nested in subcommand_paths(sub) {
            nested.insert(0, path[0].clone());
            paths.push(nested);
        }
        paths.push(path);
    }
    paths
}

/// The global options the help of the command at `path` lists: its entry in [`GLOBALS_SHOWN`],
/// else its parent's.
pub(crate) fn globals_shown(path: &[String]) -> &'static [&'static str] {
    (1..=path.len())
        .rev()
        .find_map(|len| {
            let key = path[..len].join(" ");
            GLOBALS_SHOWN
                .iter()
                .find(|(name, _)| *name == key)
                .map(|(_, shown)| *shown)
        })
        .unwrap_or(GLOBAL_OPTIONS)
}

/// The summary `cmd`'s help gives for its command `name`.
fn summary_of(cmd: &clap::Command, name: &str) -> String {
    cmd.find_subcommand(name)
        .and_then(clap::Command::get_about)
        .map(ToString::to_string)
        .unwrap_or_default()
}

/// The command list of `taskvoice -h`: `taskvoice` itself and the [`EVERYDAY_COMMANDS`].
fn everyday_commands(cmd: &clap::Command) -> String {
    let mut rows = vec![(
        "taskvoice".to_string(),
        "Record what you say, review it and save it".to_string(),
    )];
    rows.extend(
        EVERYDAY_COMMANDS
            .iter()
            .map(|name| (format!("taskvoice {name}"), summary_of(cmd, name))),
    );
    command_rows(&rows)
}

/// The command list of `taskvoice --help`: one heading per [`HELP_GROUPS`] entry, then a row
/// per command with its summary and visible aliases.
fn grouped_commands(cmd: &clap::Command) -> String {
    let width = HELP_GROUPS
        .iter()
        .flat_map(|(_, names)| names.iter())
        .map(|name| name.len())
        .max()
        .unwrap_or(0);
    HELP_GROUPS
        .iter()
        .map(|(heading, names)| {
            let rows: Vec<(String, String)> = names
                .iter()
                .map(|name| {
                    let aliases: Vec<&str> = cmd
                        .find_subcommand(name)
                        .map(|sub| sub.get_visible_aliases().collect())
                        .unwrap_or_default();
                    let aliases = if aliases.is_empty() {
                        String::new()
                    } else {
                        format!(" [alias: {}]", aliases.join(", "))
                    };
                    (
                        format!("{name:<width$}"),
                        format!("{}{aliases}", summary_of(cmd, name)),
                    )
                })
                .collect();
            format!("{heading}:\n{}", command_rows(&rows))
        })
        .collect::<Vec<_>>()
        .join("\n\n")
}

/// Two aligned columns, a row per line.
fn command_rows(rows: &[(String, String)]) -> String {
    let width = rows.iter().map(|(name, _)| name.len()).max().unwrap_or(0);
    rows.iter()
        .map(|(name, summary)| format!("  {name:<width$}  {summary}"))
        .collect::<Vec<_>>()
        .join("\n")
}

/// A conflict's usage line names only some of the options given (`taskvoice meeting
/// --system-audio --config <PATH>` for `meeting --system-audio --file x.wav`, `--config` coming
/// from the environment). Show the usage of the command the arguments name instead.
fn with_general_usage(
    mut err: clap::Error,
    cmd: &mut clap::Command,
    args: &[OsString],
) -> clap::Error {
    if err.kind() != ErrorKind::ArgumentConflict {
        return err;
    }
    let names = named_command(cmd, args, false);
    let path: Vec<&str> = names.iter().map(String::as_str).collect();
    let usage = subcommand_mut(cmd, &path).render_usage();
    err.insert(ContextKind::Usage, ContextValue::StyledStr(usage));
    err
}

/// `taskvoice install` without a target is a usage error, as `taskvoice config` alone is (on
/// stderr, exit code 2), but the answer to it is the list of targets, not clap's message.
fn with_install_targets(
    err: clap::Error,
    cmd: &mut clap::Command,
    args: &[OsString],
) -> clap::Error {
    use std::io::IsTerminal;
    // The target is the only thing `install` requires.
    if err.kind() != ErrorKind::MissingRequiredArgument
        || named_command(cmd, args, true) != ["install"]
    {
        return err;
    }
    let width = std::io::stderr()
        .is_terminal()
        .then(|| crate::tty::size().map_or(HELP_WIDTH, |(columns, _)| usize::from(columns)));
    let list: Vec<String> = match width {
        Some(width) => install_targets(Some(width))
            .lines()
            .map(|line| wrap_prose(line, width, 0))
            .collect(),
        None => install_targets(None).lines().map(str::to_string).collect(),
    };
    clap::Command::new("taskvoice")
        .override_help(list.join("\n") + "\n")
        .arg_required_else_help(true)
        .try_get_matches_from(["taskvoice"])
        .err()
        .unwrap_or(err)
}

/// Whether `word` is an option on `cmd` (or a global option on `root`) that consumes the next
/// argv token as its value.
fn option_takes_next_arg(root: &clap::Command, current: &clap::Command, word: &str) -> bool {
    let find_long = |name: &str| {
        current
            .get_arguments()
            .chain(root.get_arguments().filter(|arg| arg.is_global_set()))
            .find(|arg| {
                arg.get_long() == Some(name)
                    || arg.get_all_aliases().is_some_and(|a| a.contains(&name))
            })
    };
    let find_short = |ch: char| {
        current
            .get_arguments()
            .chain(root.get_arguments().filter(|arg| arg.is_global_set()))
            .find(|arg| arg.get_short() == Some(ch))
    };
    if let Some(long) = word.strip_prefix("--") {
        if long.contains('=') {
            return false;
        }
        return find_long(long).is_some_and(|arg| arg.get_action().takes_values());
    }
    if let Some(shorts) = word.strip_prefix('-')
        && !shorts.is_empty()
    {
        let mut chars = shorts.chars();
        while let Some(ch) = chars.next() {
            if let Some(arg) = find_short(ch)
                && arg.get_action().takes_values()
            {
                // Attached value (`-pfoo`) consumes the rest of this token; otherwise the next.
                return chars.next().is_none();
            }
        }
    }
    false
}

/// The path of the command that `args` name (`["meeting", "list"]`), skipping values of
/// value-taking options so a flag value like `-p install` or `--title list` is never mistaken for
/// a subcommand. When `visible_only` is true, hidden subcommands are ignored.
fn named_command(cmd: &mut clap::Command, args: &[OsString], visible_only: bool) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    let mut expect_value = false;
    for word in args.iter().skip(1).filter_map(|arg| arg.to_str()) {
        if expect_value {
            expect_value = false;
            continue;
        }
        if word == "--" {
            break;
        }
        let path: Vec<&str> = names.iter().map(String::as_str).collect();
        if word.starts_with('-') && word.len() > 1 {
            let current = subcommand_ref(cmd, &path);
            expect_value = option_takes_next_arg(cmd, current, word);
            continue;
        }
        let found = subcommand_ref(cmd, &path)
            .find_subcommand(word)
            .filter(|sub| !visible_only || !sub.is_hide_set())
            .map(|sub| sub.get_name().to_string());
        match found {
            Some(name) => names.push(name),
            None => break,
        }
    }
    names
}

fn subcommand_ref<'a>(mut cmd: &'a clap::Command, path: &[&str]) -> &'a clap::Command {
    for name in path {
        cmd = cmd
            .find_subcommand(name)
            .unwrap_or_else(|| panic!("subcommand `{name}` missing"));
    }
    cmd
}

impl Cli {
    /// Parse `args` like [`Parser::try_parse_from`], and also reject flag combinations that clap
    /// cannot express (see `Cli::flag_problem`) with a usage error. [`crate::parse_command_line`]
    /// parses the process arguments with it.
    pub fn try_parse_validated_from<I, T>(args: I) -> Result<Self, clap::Error>
    where
        I: IntoIterator<Item = T>,
        T: Into<OsString> + Clone,
    {
        let args: Vec<OsString> = args.into_iter().map(Into::into).collect();
        let mut cmd = command();
        let matches = match cmd.try_get_matches_from_mut(&args) {
            Ok(matches) => matches,
            Err(err) if suggests_hidden_alias(&err) => {
                // `--focus` stays accepted for older scripts, but suggesting it for a typo
                // (`today --bogus`) names a flag the help does not show, with a usage line for
                // `--instructions`. Parse again without it for the error to show.
                let mut without = with_help_layout(
                    Self::command().mut_arg("instructions", |arg| arg.alias(None)),
                );
                return Err(without.try_get_matches_from_mut(&args).err().unwrap_or(err));
            }
            Err(err) => {
                let err = with_general_usage(with_one_suggestion(err), &mut cmd, &args);
                let err = with_install_targets(err, &mut cmd, &args);
                return Err(explain_empty_config_env(err, &mut cmd));
            }
        };
        let mut cli = Self::from_arg_matches(&matches).map_err(|err| err.format(&mut cmd))?;
        cli.notes = normalization_notes(&matches);
        if let Some(problem) = cli.flag_problem(&matches) {
            // Show the usage of the (sub)command the problem was found in.
            let mut names = Vec::new();
            let mut current = &matches;
            while let Some((name, sub)) = current.subcommand() {
                names.push(name);
                current = sub;
            }
            return Err(
                subcommand_mut(&mut cmd, &names).error(ErrorKind::ArgumentConflict, problem)
            );
        }
        Ok(cli)
    }

    /// A flag that would be accepted and then silently ignored (or that contradicts another),
    /// described for the user, or `None`. Covers what clap's own `conflicts_with` cannot
    /// express: flags of the top-level command or of `meeting` combined with a subcommand, and
    /// global flags that only some subcommands use.
    fn flag_problem(&self, matches: &ArgMatches) -> Option<String> {
        let command = command_path(matches);

        if let Some(path) = &self.file {
            match &self.command {
                None => {}
                Some(Command::Record(args)) if args.file.is_some() => {
                    return Some(
                        "`--file` was given both before and after `record`; give it once"
                            .to_string(),
                    );
                }
                Some(Command::Record(_)) => {}
                Some(Command::Meeting(MeetingArgs { action: None, .. })) => {
                    return Some(format!(
                        "`--file` before the command only applies to recording a capture; for a meeting use `taskvoice meeting --file {}`",
                        path.display()
                    ));
                }
                Some(Command::Ask(_)) => {
                    return Some(format!(
                        "`--file` before the command only applies to recording a capture; for a spoken question use `taskvoice ask --file {}`",
                        path.display()
                    ));
                }
                Some(_) => {
                    return Some(format!(
                        "`--file` only applies to `taskvoice --file <AUDIO_PATH>` and `taskvoice record --file <AUDIO_PATH>`; `{command}` does not read an audio file"
                    ));
                }
            }
        }

        if let Some(Command::Record(args)) = &self.command
            && args.dry_run
            && args.file.is_none()
            && self.file.is_none()
        {
            return Some(
                "`record --dry-run` needs `--file <AUDIO_PATH>`: a dry run previews an audio file and never opens the microphone"
                    .to_string(),
            );
        }

        if !self.policy().runs_model_pass {
            let shown = match &self.command {
                Some(Command::Retry(args)) if args.list => "retry --list".to_string(),
                Some(Command::Retry(_)) => "retry --drop".to_string(),
                Some(Command::Inbox(args)) if args.list => "inbox --list".to_string(),
                Some(Command::Inbox(_)) => "inbox --drop".to_string(),
                _ => command.clone(),
            };
            if self.instructions.is_some() {
                return Some(format!(
                    "`-i/--instructions` has no effect on `{shown}`: only commands that sort a capture into tasks or summarize a meeting use it (bare `taskvoice`, `record`, `text`, `meeting`, `meeting reprocess`, `inbox`, `toggle`)"
                ));
            }
            if self.allow_fallback {
                return Some(format!(
                    "`--allow-fallback` has no effect on `{shown}`: only commands that sort a capture into tasks or summarize a meeting use it (bare `taskvoice`, `record`, `text`, `meeting`, `meeting reprocess`, `inbox`, `toggle`)"
                ));
            }
        }
        if self.allow_fallback && !self.yes && matches!(&self.command, Some(Command::Inbox(_))) {
            return Some(
                "`--allow-fallback` has no effect on `inbox` without `--yes`: Review asks what to do with the words"
                    .to_string(),
            );
        }

        if self.clipboard {
            let dry_run = match &self.command {
                None => false,
                Some(Command::Record(args)) => args.dry_run,
                Some(Command::Text(args)) => args.dry_run,
                Some(_) => {
                    return Some(format!(
                        "`--clipboard` has no effect on `{command}`: only a new capture attaches the clipboard (bare `taskvoice`, `record`, `text`)"
                    ));
                }
            };
            if self.yes && !dry_run {
                return Some(
                    "`--clipboard` attaches the clipboard only after Review has shown it, and `--yes` skips Review; leave out `--yes`, or preview with `--dry-run`"
                        .to_string(),
                );
            }
        }

        if self.project.is_some() && self.no_project {
            return Some(
                "`-p/--project` and `--no-project` contradict each other; give one of them"
                    .to_string(),
            );
        }

        let global = match &self.command {
            Some(Command::Add(args)) => args.global,
            Some(Command::Note(args)) => args.global,
            Some(Command::Spellings(args)) => matches!(
                args.action,
                Some(
                    SpellingsCommand::Add { global: true, .. }
                        | SpellingsCommand::Remove { global: true, .. }
                )
            ),
            _ => false,
        };
        if global && self.project.is_some() {
            return Some(format!(
                "`{command} --global` records without a project, so it cannot be combined with `-p/--project`; give one of them"
            ));
        }

        if let Some(Command::Mcp(args)) = &self.command
            && self.no_project
            && args.lock_project.is_some()
        {
            return Some(
                "`--no-project` and `--lock-project` contradict each other; give one of them"
                    .to_string(),
            );
        }

        if let Some(Command::Meeting(args)) = &self.command
            && args.action.is_some()
            && let Some(meeting_matches) = matches.subcommand_matches("meeting")
        {
            let given = given_own_flags::<MeetingArgs>(meeting_matches);
            if !given.is_empty() {
                return Some(format!(
                    "{} only apply to recording or processing a new meeting, not to `{command}`; options of `{command}` go after it (see `taskvoice {command} --help`)",
                    given.join(", ")
                ));
            }
        }

        if let Some(Command::Install(args)) = &self.command {
            if args.apply
                && let Some(note) = print_only_note(args.target)
            {
                return Some(note.to_string());
            }
            if args.shell.is_some() && args.target != InstallTarget::Shell {
                return Some("`--shell` only applies to `taskvoice install shell`".to_string());
            }
            if args.tool.is_some() && args.target != InstallTarget::Hotkey {
                return Some("`--tool` only applies to `taskvoice install hotkey`".to_string());
            }
            if args.to.is_some() && (args.target != InstallTarget::Skill || !args.apply) {
                return Some(
                    "`--to` only applies to `taskvoice install skill --apply`".to_string(),
                );
            }
            if args.dir.is_some() && (args.target != InstallTarget::Skill || !args.apply) {
                return Some(
                    "`--dir` only applies to `taskvoice install skill --apply`".to_string(),
                );
            }
        }

        None
    }
}

impl Cli {
    /// The policy of the command given, see [`Command::policy`].
    pub(crate) fn policy(&self) -> CommandPolicy {
        CommandPolicy::of(self.command.as_ref())
    }
}

/// The environment variable that names the config file, like `--config`.
pub const CONFIG_ENV: &str = "TASKVOICE_CONFIG";

/// Clap reports an empty `TASKVOICE_CONFIG` as a missing value for `--config`, a flag the user
/// never typed; say which variable is empty instead.
fn explain_empty_config_env(err: clap::Error, cmd: &mut clap::Command) -> clap::Error {
    let empty_env = std::env::var_os(CONFIG_ENV).is_some_and(|value| value.is_empty());
    let about_config = err
        .get(clap::error::ContextKind::InvalidArg)
        .is_some_and(|arg| arg.to_string().starts_with("--config"));
    if err.kind() == ErrorKind::InvalidValue && empty_env && about_config {
        return cmd.error(
            ErrorKind::InvalidValue,
            format!(
                "{CONFIG_ENV} is set but empty: unset it (`unset {CONFIG_ENV}`) to use the default config file, or set it to the path of a config file"
            ),
        );
    }
    err
}

/// The nested subcommand of `cmd` named by `names`, or the deepest one that exists.
fn subcommand_mut<'a>(cmd: &'a mut clap::Command, names: &[&str]) -> &'a mut clap::Command {
    match names.split_first() {
        Some((first, rest)) if cmd.find_subcommand(first).is_some() => {
            subcommand_mut(cmd.find_subcommand_mut(first).expect("checked above"), rest)
        }
        _ => cmd,
    }
}

/// The subcommand path of `matches` (`meeting list`), or `taskvoice` for the default command.
fn command_path(matches: &ArgMatches) -> String {
    let mut names = Vec::new();
    let mut current = matches;
    while let Some((name, sub)) = current.subcommand() {
        names.push(name);
        current = sub;
    }
    if names.is_empty() {
        "taskvoice".to_string()
    } else {
        names.join(" ")
    }
}

/// Whether clap suggests `--focus`, the hidden alias of `-i/--instructions` kept for scripts
/// written for 0.1.1, for an argument it does not know.
fn suggests_hidden_alias(err: &clap::Error) -> bool {
    err.kind() == ErrorKind::UnknownArgument
        && matches!(
            err.get(ContextKind::SuggestedArg),
            Some(ContextValue::String(suggested)) if suggested.starts_with("--focus")
        )
}

/// The values parsing changed without an error, described for the user: a project or tag with
/// spaces, capitals or a leading `+` is saved in the form Taskwarrior takes, and saying so keeps
/// `-p "My Paper"` from silently becoming project `My-Paper`.
fn normalization_notes(matches: &ArgMatches) -> Vec<String> {
    // (argument ID, global, what it names, its value parser, the part not worth a note)
    type Check = (
        &'static str,
        bool,
        &'static str,
        fn(&str) -> Option<String>,
        fn(&str) -> &str,
    );
    const CHECKS: [Check; 4] = [
        ("project", true, "project", sanitize_project, str::trim),
        (
            "lock_project",
            false,
            "project",
            sanitize_project,
            str::trim,
        ),
        ("tags", false, "tag", sanitize_tag, tag_as_typed),
        ("tag", false, "tag", sanitize_tag, tag_as_typed),
    ];
    fn tag_as_typed(raw: &str) -> &str {
        raw.trim().trim_start_matches(['+', '#'])
    }
    let mut notes = Vec::new();
    let mut level = Some(matches);
    while let Some(current) = level {
        let root = std::ptr::eq(current, matches);
        for (id, global, noun, sanitize, as_typed) in CHECKS {
            // Clap copies a global flag's value to every level: read it once, at the top.
            if (global && !root)
                || !current.ids().any(|known| known.as_str() == id)
                || current.value_source(id) != Some(ValueSource::CommandLine)
            {
                continue;
            }
            let Ok(Some(raw)) = current.try_get_raw(id) else {
                continue;
            };
            for raw in raw.filter_map(|value| value.to_str()) {
                if let Some(saved) = sanitize(raw)
                    && saved != as_typed(raw)
                {
                    notes.push(format!("{noun} `{}` is saved as `{saved}`", raw.trim()));
                }
            }
        }
        level = current.subcommand().map(|(_, sub)| sub);
    }
    notes.dedup();
    notes
}

/// Words typed where a command belongs, such as `taskvoice "send the draft tomorrow"`, which
/// were most likely meant for `taskvoice text`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FreeText {
    /// The words as one line, for the question and the hint.
    pub(crate) text: String,
    /// The same command line with `text` in front of the words.
    pub(crate) as_text_command: Vec<OsString>,
    /// The command clap finds closest to the first of several words, in case it was meant. Never
    /// for a sentence in quotes.
    pub(crate) closest: Option<String>,
    /// Two words of which the first resembles a command are as likely a typo as a task: they
    /// get both tips and no question.
    pub(crate) may_be_a_typo: bool,
}

impl FreeText {
    /// `err` with a tip naming the `taskvoice text` command that captures these words, for when
    /// there is no terminal to ask on.
    pub(crate) fn with_hint(&self, mut err: clap::Error) -> clap::Error {
        let tip = format!(
            "to turn these words into tasks, run `taskvoice text {}`",
            shell_word(&crate::ui::sanitize_display_text(&self.text))
        );
        err.insert(
            ContextKind::Suggested,
            ContextValue::StyledStrs(vec![tip.into()]),
        );
        err
    }
}

/// `text` as one shell word: unchanged when the shell would read it so, else in single quotes.
fn shell_word(text: &str) -> String {
    let plain = !text.is_empty()
        && text
            .chars()
            .all(|c| c.is_alphanumeric() || "/._-+@%,:=".contains(c));
    if plain {
        text.to_string()
    } else {
        format!("'{}'", text.replace('\'', "'\\''"))
    }
}

/// `err` with only the best of the commands clap suggests: for `tody` it lists `try` before
/// `today`, the closest last.
fn with_one_suggestion(mut err: clap::Error) -> clap::Error {
    if let Some(ContextValue::Strings(names)) = err.get(ContextKind::SuggestedSubcommand)
        && let Some(best) = names.last().cloned()
    {
        err.insert(ContextKind::SuggestedSubcommand, ContextValue::String(best));
    }
    err
}

/// The free text in `args` that `err` (from parsing `args`) refused as an unknown command, or
/// `None` when it is a mistyped command: the word stands alone or starts a list of flags. A
/// sentence in one argument (it has a space) counts, as do two or more plain words, even when
/// the first resembles a command: `send`, `start` and `don't forget` all do.
pub(crate) fn free_text(err: &clap::Error, args: &[OsString]) -> Option<FreeText> {
    if err.kind() != ErrorKind::InvalidSubcommand {
        return None;
    }
    let Some(ContextValue::String(first)) = err.get(ContextKind::InvalidSubcommand) else {
        return None;
    };
    let at = {
        let mut i = 1;
        let mut found = None;
        while i < args.len() {
            let Some(arg) = args[i].to_str() else {
                break;
            };
            if arg == "--" {
                break;
            }
            if matches!(
                arg,
                "-p" | "--project" | "-i" | "--instructions" | "--focus" | "--config" | "--file"
            ) {
                i += 2;
                continue;
            }
            if arg.starts_with('-') {
                i += 1;
                continue;
            }
            if arg == first.as_str() {
                found = Some(i);
            }
            break;
        }
        found?
    };
    let words: Vec<&str> = args[at..].iter().map_while(|arg| arg.to_str()).collect();
    let plain_words = words
        .iter()
        .take_while(|word| !word.starts_with('-'))
        .count();
    let sentence = first.trim().contains(char::is_whitespace);
    if !sentence && plain_words < 2 {
        return None;
    }
    let closest = match err.get(ContextKind::SuggestedSubcommand) {
        Some(ContextValue::String(name)) if !sentence => Some(name.clone()),
        _ => None,
    };
    let text = words[..plain_words.max(1)].join(" ");
    let mut as_text_command = args[..at].to_vec();
    as_text_command.push("text".into());
    as_text_command.extend_from_slice(&args[at..]);
    Some(FreeText {
        text,
        as_text_command,
        may_be_a_typo: closest.is_some() && plain_words == 2,
        closest,
    })
}

/// The flags declared by `A` itself (not global ones) that were given on the command line, as
/// `--long` names. Reading the declared arguments from `A` keeps this complete when a flag is
/// added.
fn given_own_flags<A: Args>(matches: &ArgMatches) -> Vec<String> {
    let own = A::augment_args(clap::Command::new("own-args"));
    own.get_arguments()
        .filter(|arg| matches.value_source(arg.get_id().as_str()) == Some(ValueSource::CommandLine))
        .map(|arg| match arg.get_long() {
            Some(long) => format!("`--{long}`"),
            None => format!("`{}`", arg.get_id()),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_project_flag_parses_and_conflicts_with_project() {
        let cli = Cli::try_parse_from(["taskvoice", "--overlay", "--no-project"]).unwrap();
        assert!(cli.overlay);
        assert!(cli.no_project);
        assert!(cli.project.is_none());

        let cli_rec =
            Cli::try_parse_from(["taskvoice", "record", "--no-project", "--overlay"]).unwrap();
        assert!(cli_rec.no_project);
        assert!(cli_rec.overlay);

        assert!(
            Cli::try_parse_from(["taskvoice", "--no-project", "--project", "demo"]).is_err(),
            "--no-project must conflict with --project"
        );
    }

    #[test]
    fn instructions_and_focus_aliases_parse_globally() {
        let c1 = Cli::try_parse_from(["taskvoice", "--focus", "extract deadlines only"]).unwrap();
        assert_eq!(c1.instructions.as_deref(), Some("extract deadlines only"));

        let c2 = Cli::try_parse_from([
            "taskvoice",
            "meeting",
            "reprocess",
            "latest",
            "--instructions",
            "focus on API decisions",
        ])
        .unwrap();
        assert_eq!(c2.instructions.as_deref(), Some("focus on API decisions"));

        let c3 =
            Cli::try_parse_from(["taskvoice", "text", "-i", "only bugs", "fix crash"]).unwrap();
        assert_eq!(c3.instructions.as_deref(), Some("only bugs"));
    }

    fn parse(args: &[&str]) -> Result<Cli, clap::Error> {
        Cli::try_parse_validated_from(std::iter::once("taskvoice").chain(args.iter().copied()))
    }

    fn rejection(args: &[&str]) -> String {
        match parse(args) {
            Ok(cli) => panic!("{args:?} should be rejected, parsed as {cli:?}"),
            Err(err) => err.to_string(),
        }
    }

    #[test]
    fn flags_that_would_be_ignored_are_rejected_with_the_right_form() {
        let cases: &[(&[&str], &str)] = &[
            // Top-level `--file` with a command that does not read it.
            (
                &["--file", "/nonexistent.wav", "status", "--oneline"],
                "`status` does not read an audio file",
            ),
            (
                &["--file", "x.wav", "meeting"],
                "use `taskvoice meeting --file x.wav`",
            ),
            (
                &["--file", "x.wav", "ask"],
                "use `taskvoice ask --file x.wav`",
            ),
            (
                &["--file", "x.wav", "meeting", "list"],
                "`meeting list` does not read an audio file",
            ),
            (
                &["--file", "a.wav", "record", "--file", "b.wav"],
                "give it once",
            ),
            // `-i` for commands without an LLM pass that reads it.
            (&["add", "x", "-i", "only bugs"], "no effect on `add`"),
            (&["-i", "x", "ask", "what is open?"], "no effect on `ask`"),
            (
                &["digest", "--summarize", "-i", "x"],
                "no effect on `digest`",
            ),
            (
                &["meeting", "list", "-i", "x"],
                "no effect on `meeting list`",
            ),
            (
                &["retry", "--list", "-i", "x"],
                "no effect on `retry --list`",
            ),
            (
                &["retry", "--drop", "-i", "x"],
                "no effect on `retry --drop`",
            ),
            (&["status", "--focus", "x"], "no effect on `status`"),
            (
                &["inbox", "abc.wav", "--allow-fallback"],
                "no effect on `inbox` without `--yes`",
            ),
            // `--global` with a project.
            (&["add", "x", "--global", "-p", "other"], "`add --global`"),
            (&["-p", "other", "note", "x", "--global"], "`note --global`"),
            (
                &["--project", "demo", "add", "--no-project", "y"],
                "contradict",
            ),
            // Recording options of `meeting` with a nested subcommand.
            (
                &["meeting", "--title", "X", "--no-tasks", "list"],
                "`--title`, `--no-tasks` only apply to recording or processing a new meeting, not to `meeting list`",
            ),
            (
                &["meet", "--title", "X", "reprocess", "latest"],
                "options of `meeting reprocess` go after it",
            ),
            // `install --apply` for print-only targets, and `--to`/`--dir` misuse.
            (&["install", "shell", "--apply"], "~/.zshrc"),
            (&["install", "hotkey", "--apply"], "only prints"),
            (
                &["install", "skill", "--to", "claude"],
                "`--to` only applies to `taskvoice install skill --apply`",
            ),
            (
                &["install", "claude", "--apply", "--to", "claude"],
                "`--to` only applies to `taskvoice install skill --apply`",
            ),
            (
                &["install", "skill", "--dir", "/tmp/skills"],
                "`--dir` only applies to `taskvoice install skill --apply`",
            ),
            (
                &["install", "claude", "--apply", "--dir", "/tmp/skills"],
                "`--dir` only applies to `taskvoice install skill --apply`",
            ),
            (
                &[
                    "install",
                    "skill",
                    "--apply",
                    "--to",
                    "claude",
                    "--dir",
                    "/tmp/skills",
                ],
                "cannot be used with",
            ),
        ];
        for (args, expected) in cases {
            let err = rejection(args);
            assert!(err.contains(expected), "{args:?}: {err}");
        }

        // Declared in clap.
        let err = rejection(&["retry", "--list", "--drop"]);
        assert!(err.contains("cannot be used with"), "{err}");
        let err = rejection(&["retry", "--list", "abc"]);
        assert!(err.contains("cannot be used with"), "{err}");
    }

    #[test]
    fn system_audio_is_off_unless_asked_for_and_only_for_a_live_recording() {
        let meeting = |args: &[&str]| match parse(args).unwrap().command {
            Some(Command::Meeting(meeting)) => meeting,
            other => panic!("{args:?}: {other:?}"),
        };
        assert!(!meeting(&["meeting"]).system_audio);
        assert!(!meeting(&["meeting", "--file", "x.wav"]).system_audio);
        assert!(meeting(&["meeting", "--system-audio", "-a", "Ana"]).system_audio);
        for args in [
            &["meeting", "--system-audio", "--file", "x.wav"][..],
            &["meeting", "--transcript", "t.txt", "--system-audio"],
        ] {
            assert!(rejection(args).contains("cannot be used with"), "{args:?}");
        }
        assert!(
            rejection(&["meeting", "--system-audio", "list"]).contains("`--system-audio`"),
            "a nested subcommand does not take it"
        );
    }

    #[test]
    fn combinations_in_use_today_keep_parsing() {
        let accepted: &[&[&str]] = &[
            // Default command and record, with flags before or after the subcommand.
            &["--file", "x.wav", "--yes", "--json"],
            &["--overlay"],
            &["--overlay", "--no-project"],
            &["--file", "x.wav", "record"],
            &["record", "--file", "x.wav", "-i", "deadlines"],
            &["-i", "deadlines", "record"],
            &["--focus", "deadlines"],
            // `-i` where an LLM pass reads it.
            &["text", "-i", "only bugs", "fix crash"],
            &["meeting", "-i", "decisions", "--file", "x.wav"],
            &["meeting", "reprocess", "latest", "--instructions", "API"],
            &["retry", "-i", "deadlines", "--yes"],
            &["inbox", "2", "-i", "deadlines"],
            &["inbox", "abc.wav", "--yes", "--allow-fallback"],
            &["toggle", "-i", "meetings"],
            &[
                "--no-notify",
                "_capture-worker",
                "--cwd",
                "/tmp",
                "--pid-file",
                "/tmp/p",
            ],
            // Global flags between `meeting` and its subcommand stay global.
            &["meeting", "--json", "list"],
            &["meeting", "list", "--json"],
            &["meeting", "--yes", "delete", "abc"],
            &[
                "meeting",
                "reprocess",
                "latest",
                "--title",
                "X",
                "--no-tasks",
                "--json",
            ],
            // Kitty binding and integration-test invocations.
            &["ask", "--overlay"],
            &["ask", "--file", "q.wav"],
            &["add", "x", "--global"],
            &[
                "add", "x", "-p", "other", "--due", "+3d", "--wait", "tomorrow",
            ],
            &["note", "x", "-t", "opt"],
            &["findings", "diverged", "-t", "opt", "-v"],
            &["status", "--oneline", "--cooldown", "60m"],
            &["retry", "--list", "--json"],
            &["retry", "abc", "--drop", "--json"],
            &["install", "kitty", "--apply"],
            &["install", "agy"],
            &["install", "shell"],
            &["install", "skill"],
            &["install", "skill", "--apply"],
            &["install", "skill", "--apply", "--to", "claude"],
            &["install", "skill", "--apply", "--dir", "/tmp/skills"],
            &["-p", "override.proj", "mcp"],
            &["done", "benchmark", "--first", "--json"],
            &["text", "--timings", "--plain", "--yes", "x"],
        ];
        for args in accepted {
            if let Err(err) = parse(args) {
                panic!("{args:?} must keep parsing: {err}");
            }
        }
    }

    #[test]
    fn invalid_scope_conflicting_question_and_out_of_range_numbers_are_usage_errors() {
        let cases: &[&[&str]] = &[
            &["-p", "+++", "context"],
            &["ask", "--file", "question.wav", "typed question"],
            &["add", "x", "--due", "+999999999d"],
            &["add", "x", "--wait", "+18446744073709551615w"],
            &["add", "x", "--due", "+-3d"],
            &["status", "--cooldown", "18446744073709551615h"],
            &["digest", "--since", "999999999"],
            &["perf", "--since", "18446744073709551615"],
            &["triage", "--stale-days", "9223372036854775808"],
        ];
        for args in cases {
            assert_eq!(parse(args).unwrap_err().exit_code(), 2, "{args:?}");
        }
    }

    #[test]
    fn parses_cooldown_durations_and_relative_dates() {
        assert_eq!(parse_cooldown_secs("60m").unwrap(), 3600);
        assert_eq!(parse_cooldown_secs("2h").unwrap(), 7200);
        assert_eq!(parse_cooldown_secs("45s").unwrap(), 45);
        assert_eq!(parse_cooldown_secs("30").unwrap(), 1800);
        assert_eq!(parse_cooldown_secs("0").unwrap(), 0);

        let d = resolve_cli_date("tomorrow", "23:59:59").unwrap();
        assert!(d.ends_with("T23:59:59"));
        let w = resolve_cli_date("+7d", "09:00:00").unwrap();
        assert!(w.ends_with("T09:00:00"));
        let wk = resolve_cli_date("+2w", "09:00:00").unwrap();
        assert!(wk.ends_with("T09:00:00"));

        for (name, days) in [("thu", 1), ("sunday", 4), ("tue", 6), ("wednesday", 7)] {
            assert_eq!(days_until_weekday(name, Weekday::Wed), Some(days), "{name}");
        }
        assert_eq!(days_until_weekday("mon", Weekday::Sun), Some(1));
        for other in ["", "m", "frid", "fridays", "today"] {
            assert_eq!(days_until_weekday(other, Weekday::Mon), None, "{other}");
        }
        let due = |raw: &str| resolve_cli_date(raw, "09:00:00").unwrap();
        for same in [" Friday ", "next friday", "Next  Fri"] {
            assert_eq!(due(same), due("fri"), "{same}");
        }
        assert_eq!(due("next week"), due("+7d"));
        for other in ["next", "next month", "next today", "nextfriday", "week"] {
            assert!(resolve_cli_date(other, "09:00:00").is_err(), "{other}");
        }
    }

    #[test]
    fn date_and_cooldown_flags_name_the_flag_and_the_accepted_forms() {
        let err = rejection(&["status", "--cooldown", "soon"]);
        assert!(err.contains("--cooldown"), "{err}");
        assert!(err.contains("60m") && err.contains("minutes"), "{err}");

        for flag in ["--due", "--wait"] {
            let err = rejection(&["add", "x", flag, "in a fortnight"]);
            assert!(err.contains(flag), "{err}");
            for form in ["tomorrow", "fri", "next week", "+3d", "+2w", "2027-01-15"] {
                assert!(err.contains(form), "{flag} error lacks {form}: {err}");
            }
        }

        let ok = parse(&["status", "--cooldown", "30s"]).unwrap();
        match ok.command {
            Some(Command::Status(args)) => assert_eq!(args.cooldown, Some(30)),
            other => panic!("{other:?}"),
        }
        let ok = parse(&["add", "x", "--due", " 2027-01-15 "]).unwrap();
        match ok.command {
            Some(Command::Add(args)) => assert_eq!(args.due.as_deref(), Some("2027-01-15")),
            other => panic!("{other:?}"),
        }
    }

    /// Every command and nested command, as the path `--help` is called with.
    fn all_command_paths(
        cmd: &clap::Command,
        prefix: &mut Vec<String>,
        out: &mut Vec<Vec<String>>,
    ) {
        for sub in cmd
            .get_subcommands()
            .filter(|s| !s.is_hide_set() && s.get_name() != "help")
        {
            prefix.push(sub.get_name().to_string());
            out.push(prefix.clone());
            all_command_paths(sub, prefix, out);
            prefix.pop();
        }
    }

    #[test]
    fn help_groups_the_commands_and_fits_80_columns() {
        let top = command().render_long_help().to_string();
        assert!(
            top.contains("without a command to record from the microphone"),
            "{top}"
        );
        assert!(top.contains("Examples:"), "{top}");
        assert!(top.contains("--json"), "{top}");
        let headings: Vec<usize> = HELP_GROUPS
            .iter()
            .map(|(heading, _)| {
                top.find(&format!("\n{heading}:\n"))
                    .unwrap_or_else(|| panic!("`{heading}` missing: {top}"))
            })
            .collect();
        assert!(headings.is_sorted(), "{top}");
        assert!(
            top.find("  try ") < top.find("  init "),
            "the tour comes first"
        );
        assert!(!top.contains("  retry "), "{top}");
        for line in grouped_commands(&command()).lines() {
            assert!(line.chars().count() <= HELP_WIDTH, "{line:?}");
        }

        // Every command lists its own examples within the width, and the commands people look
        // up first have some.
        let mut paths = Vec::new();
        all_command_paths(&command(), &mut Vec::new(), &mut paths);
        assert!(paths.len() > 20, "{paths:?}");
        let mut cmd = command();
        for path in &paths {
            let names: Vec<&str> = path.iter().map(String::as_str).collect();
            let sub = subcommand_mut(&mut cmd, &names);
            for text in [sub.get_after_help(), sub.get_after_long_help()]
                .into_iter()
                .flatten()
            {
                for line in text.to_string().lines() {
                    assert!(line.chars().count() <= HELP_WIDTH, "{path:?}: {line:?}");
                }
            }
        }
        for line in TOP_LEVEL_EXAMPLES.lines() {
            assert!(line.chars().count() <= HELP_WIDTH, "{line:?}");
        }
        for name in [
            "record", "text", "add", "note", "meeting", "toggle", "inbox", "status", "today",
            "triage", "done", "undo", "ask", "findings", "mcp",
        ] {
            let help = subcommand_mut(&mut cmd, &[name]).render_help().to_string();
            assert!(help.contains("Examples:"), "`{name}` help has no examples");
        }
        // A command's own subcommands fit one row each in an 80-column terminal.
        for path in &paths {
            let names: Vec<&str> = path.iter().map(String::as_str).collect();
            let sub = subcommand_mut(&mut cmd, &names);
            if sub.get_subcommands().next().is_none() {
                continue;
            }
            let mut sub = sub.clone().term_width(HELP_WIDTH);
            let help = sub.render_help().to_string();
            let rows = help.split("Commands:\n").nth(1).unwrap_or_default();
            for row in rows.lines().take_while(|row| !row.is_empty()) {
                assert!(!row.starts_with("   "), "{path:?} wraps: {help}");
            }
        }
        let today = subcommand_mut(&mut cmd, &["today"])
            .render_help()
            .to_string();
        assert!(
            today.contains("Keys:") && today.contains("u undo"),
            "{today}"
        );
    }

    /// `taskvoice -h` stays short enough to read at a glance: `taskvoice` itself, the six commands
    /// a new user needs, and where the rest is.
    #[test]
    fn the_short_help_is_seven_commands_on_at_most_20_lines() {
        let help = command().term_width(HELP_WIDTH).render_help().to_string();
        let lines: Vec<&str> = help.trim_end().lines().collect();
        assert!(lines.len() <= 20, "{} lines:\n{help}", lines.len());
        for line in &lines {
            assert!(line.chars().count() <= HELP_WIDTH, "{line:?}");
        }
        let commands: Vec<&str> = lines
            .iter()
            .filter_map(|line| line.strip_prefix("  taskvoice"))
            .filter_map(|rest| rest.split("  ").next())
            .map(str::trim)
            .collect();
        assert_eq!(
            commands,
            ["", "add", "today", "ask", "undo", "try", "init"],
            "{help}"
        );
        assert!(
            help.contains("`taskvoice --help` lists every command"),
            "{help}"
        );
    }

    /// The rare options of `meeting` have their own heading, after the common ones, and are not
    /// in the short help.
    #[test]
    fn rare_meeting_options_are_under_advanced() {
        let mut cmd = command();
        let meeting = subcommand_mut(&mut cmd, &["meeting"]);
        let long = meeting.render_long_help().to_string();
        let advanced = long.find("\nAdvanced:\n").expect("the heading");
        let global = long.find("\nGlobal options:\n").expect("the heading");
        let short = meeting.render_help().to_string();
        for rare in [
            "--device",
            "--chunk-secs",
            "--no-live-transcribe",
            "--keep-audio",
            "--speakers",
            "--log-summary",
        ] {
            let at = long.find(rare).expect(rare);
            assert!(advanced < at && at < global, "{rare}: {long}");
            assert!(!short.contains(rare), "{rare}: {short}");
        }
        for common in [
            "--title",
            "--attendees",
            "--file",
            "--system-audio",
            "--no-tasks",
        ] {
            assert!(long.find(common) < Some(advanced), "{common}: {long}");
            assert!(short.contains(common), "{common}: {short}");
        }
    }

    /// Every visible command has a place in the top-level help and an entry saying which
    /// global options its help lists; the tables name only commands and options that exist.
    #[test]
    fn the_help_tables_cover_every_command_and_option() {
        let cmd = command();
        let visible: Vec<&str> = cmd
            .get_subcommands()
            .filter(|sub| !sub.is_hide_set() && sub.get_name() != "help")
            .map(clap::Command::get_name)
            .collect();
        for name in &visible {
            let places = HELP_GROUPS
                .iter()
                .filter(|(_, names)| names.contains(name))
                .count();
            assert_eq!(places, 1, "`{name}` must be in exactly one help group");
            assert!(
                GLOBALS_SHOWN.iter().any(|(path, _)| path == name),
                "`{name}` needs an entry in GLOBALS_SHOWN"
            );
        }
        for name in HELP_GROUPS
            .iter()
            .flat_map(|(_, names)| names.iter())
            .chain(EVERYDAY_COMMANDS)
        {
            assert!(visible.contains(name), "no command `{name}`");
        }
        for (path, shown) in GLOBALS_SHOWN {
            let names: Vec<&str> = path.split(' ').collect();
            let mut cmd = command();
            assert_eq!(
                subcommand_mut(&mut cmd, &names).get_name(),
                names[names.len() - 1]
            );
            for id in *shown {
                assert!(
                    GLOBAL_OPTIONS.contains(id),
                    "{path}: no global option `{id}`"
                );
            }
        }
        let globals: Vec<String> = Cli::command()
            .get_arguments()
            .filter(|arg| arg.is_global_set())
            .map(|arg| arg.get_id().to_string())
            .collect();
        assert_eq!(globals, GLOBAL_OPTIONS);
    }

    /// A command's long help lists only the global options it uses, and leaving
    /// the others out of the help changes no parse: every global option on every command parses
    /// (or is refused) exactly as the derive's own command does.
    #[test]
    fn each_command_lists_its_global_options_and_still_accepts_the_others() {
        let mut paths = Vec::new();
        all_command_paths(&command(), &mut Vec::new(), &mut paths);
        let flag = |id: &str| -> Vec<String> {
            match id {
                "project" => vec!["--project".into(), "paper".into()],
                "config" => vec!["--config".into(), "/tmp/taskvoice-test.toml".into()],
                "instructions" => vec!["--instructions".into(), "be brief".into()],
                other => vec![format!("--{}", other.replace('_', "-"))],
            }
        };
        for path in &paths {
            let shown = globals_shown(path);
            let mut args = vec!["taskvoice".to_string()];
            args.extend(path.iter().cloned());
            args.push("--help".to_string());
            let help = command()
                .try_get_matches_from(&args)
                .unwrap_err()
                .to_string();
            for id in GLOBAL_OPTIONS {
                let long = flag(id)[0].clone();
                assert_eq!(
                    help.contains(&format!("{long}\n")) || help.contains(&format!("{long} ")),
                    shown.contains(id),
                    "{path:?} {long}: {help}"
                );
                let mut with_flag = vec!["taskvoice".to_string()];
                with_flag.extend(path.iter().cloned());
                with_flag.extend(flag(id));
                let ours = command().try_get_matches_from(&with_flag).map(|_| ());
                let derived = Cli::command().try_get_matches_from(&with_flag).map(|_| ());
                assert_eq!(
                    ours.map_err(|err| err.kind()),
                    derived.map_err(|err| err.kind()),
                    "{with_flag:?}"
                );
            }
        }
    }

    /// A conflict names the usage of the command typed, not just the first option given.
    #[test]
    fn a_conflict_shows_the_usage_of_the_command_given() {
        for (args, usage) in [
            (
                &["taskvoice", "meeting", "--system-audio", "--file", "x.wav"][..],
                "Usage: taskvoice meeting [OPTIONS] [COMMAND]",
            ),
            (
                &["taskvoice", "-p", "a", "--no-project", "today"],
                "Usage: taskvoice today [OPTIONS]",
            ),
        ] {
            let err = Cli::try_parse_validated_from(args).unwrap_err();
            assert_eq!(err.kind(), ErrorKind::ArgumentConflict);
            assert!(err.to_string().contains(usage), "{err}");
        }
    }

    /// The help says "save", "speech server" and "language model" like the screens do (see
    /// "Vocabulary" in CONTRIBUTING.md); flags and settings keep their names.
    #[test]
    fn the_help_uses_the_words_the_screens_use() {
        let mut paths = vec![Vec::new()];
        all_command_paths(&command(), &mut Vec::new(), &mut paths);
        let mut cmd = command();
        for path in &paths {
            let names: Vec<&str> = path.iter().map(String::as_str).collect();
            let help = subcommand_mut(&mut cmd, &names)
                .render_long_help()
                .to_string();
            for word in help.split(|c: char| !(c.is_alphanumeric() || "_-.".contains(c))) {
                let word = word.trim_matches('.');
                assert!(
                    ![
                        "LLM",
                        "ASR",
                        "endpoint",
                        "speech-to-text",
                        "structured",
                        "structures",
                        "committed",
                        "uncommitted",
                        "snoozed",
                        "deferred",
                        "cancelled",
                        "cancels",
                        "stale",
                        "chunks",
                    ]
                    .contains(&word),
                    "`{word}` in the help of {path:?}: {help}"
                );
            }
        }
    }

    #[test]
    fn help_never_shows_the_value_of_an_environment_variable() {
        fn check(cmd: &clap::Command) {
            for arg in cmd.get_arguments().filter(|arg| arg.get_env().is_some()) {
                assert!(
                    arg.is_hide_env_values_set(),
                    "`{}` would print the value of {:?} in --help; add `hide_env_values = true`",
                    arg.get_id(),
                    arg.get_env().unwrap()
                );
            }
            cmd.get_subcommands().for_each(check);
        }
        check(&Cli::command());
    }

    #[test]
    fn a_typo_never_suggests_the_hidden_focus_flag_which_still_parses() {
        let err = rejection(&["today", "--bogus"]);
        assert!(!err.contains("--focus"), "{err}");
        assert!(!err.contains("--instructions"), "{err}");
        assert!(err.contains("Usage: taskvoice today"), "{err}");
        assert_eq!(parse(&["today", "--bogus"]).unwrap_err().exit_code(), 2);
        // Scripts written for 0.1.1 keep working.
        let cli = parse(&["text", "--focus", "only bugs", "fix crash"]).unwrap();
        assert_eq!(cli.instructions.as_deref(), Some("only bugs"));
        // Other suggestions stay.
        let err = rejection(&["findings", "--verbos"]);
        assert!(err.contains("--verbose"), "{err}");
    }

    #[test]
    fn negative_counts_name_the_rule_instead_of_an_unexpected_argument() {
        for args in [
            &["triage", "--stale-days", "-1"][..],
            &["findings", "-n", "-3"],
            &["meeting", "list", "--limit", "-1"],
            &["perf", "--last", "-1"],
            &["perf", "--since", "-2"],
            &["digest", "--since", "-7"],
            &["context", "--findings-limit", "-1"],
            &["standup", "--since", "-3"],
            &["status", "--cooldown", "-5"],
            &["meeting", "--chunk-secs", "-30"],
        ] {
            let err = parse(args).unwrap_err();
            assert_eq!(err.exit_code(), 2, "{args:?}");
            let err = err.to_string();
            assert!(err.contains("must be 0 or more"), "{args:?}: {err}");
            assert!(!err.contains("unexpected argument"), "{args:?}: {err}");
        }
        let err = rejection(&["triage", "--stale-days", "soon"]);
        assert!(err.contains("whole number"), "{err}");
        match parse(&["triage", "--stale-days", "0"]).unwrap().command {
            Some(Command::Triage(args)) => assert_eq!(args.stale_days, 0),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_project_or_tag_saved_in_another_form_is_reported() {
        let cli = parse(&[
            "add",
            "-p",
            "My Paper",
            "x",
            "-t",
            "Deep Learning",
            "-t",
            "+gpu",
        ])
        .unwrap();
        assert_eq!(cli.project.as_deref(), Some("My-Paper"));
        assert_eq!(
            cli.notes,
            [
                "project `My Paper` is saved as `My-Paper`",
                "tag `Deep Learning` is saved as `deep_learning`",
            ]
        );
        // Given after the command, a global flag is reported once.
        let cli = parse(&["status", "--project", "a b"]).unwrap();
        assert_eq!(cli.notes, ["project `a b` is saved as `a-b`"]);
        let cli = parse(&["mcp", "--lock-project", "Team X"]).unwrap();
        assert_eq!(cli.notes, ["project `Team X` is saved as `Team-X`"]);
        for args in [
            &["add", "x", "-p", "paper.ablation", "-t", "gpu"][..],
            &["findings", "-t", "#opt"],
            &["today"],
        ] {
            assert!(parse(args).unwrap().notes.is_empty(), "{args:?}");
        }
    }

    fn args(list: &[&str]) -> Vec<OsString> {
        std::iter::once("taskvoice")
            .chain(list.iter().copied())
            .map(OsString::from)
            .collect()
    }

    fn free_text_of(list: &[&str]) -> Option<FreeText> {
        let args = args(list);
        let err = Cli::try_parse_validated_from(&args).unwrap_err();
        free_text(&err, &args)
    }

    #[test]
    fn a_sentence_where_a_command_belongs_is_free_text_and_a_typo_is_not() {
        let found = free_text_of(&["send the draft tomorrow"]).unwrap();
        assert_eq!(found.text, "send the draft tomorrow");
        let cli = Cli::try_parse_validated_from(&found.as_text_command).unwrap();
        match cli.command {
            Some(Command::Text(args)) => assert_eq!(args.input, ["send the draft tomorrow"]),
            other => panic!("{other:?}"),
        }

        // Words that resemble a command are a sentence all the same: `don't` is close to `done`,
        // `send` to `standup`. Unquoted, the closest command is named in case it was meant.
        let found = free_text_of(&["don't forget the PDF"]).unwrap();
        assert_eq!(found.closest, None);
        let found = free_text_of(&["send", "the", "draft", "tomorrow"]).unwrap();
        assert_eq!(found.text, "send the draft tomorrow");
        assert_eq!(found.closest.as_deref(), Some("standup"));
        assert!(!found.may_be_a_typo);
        let found = free_text_of(&["buy", "milk"]).unwrap();
        assert_eq!((found.closest, found.may_be_a_typo), (None, false));
        let found = free_text_of(&["fidnings", "diverged"]).unwrap();
        assert_eq!(found.closest.as_deref(), Some("findings"));
        assert!(found.may_be_a_typo);

        // Global flags before it stay; plain words count as a sentence too.
        let found = free_text_of(&["-p", "paper", "email", "the", "reviewers"]).unwrap();
        assert_eq!(found.text, "email the reviewers");
        let cli = Cli::try_parse_validated_from(&found.as_text_command).unwrap();
        assert_eq!(cli.project.as_deref(), Some("paper"));
        assert!(matches!(cli.command, Some(Command::Text(_))));

        // A mistyped command keeps clap's suggestion and is never sent anywhere.
        for typo in [&["tody"][..], &["tody", "--all"], &["standpu"], &["xyz"]] {
            assert_eq!(free_text_of(typo), None, "{typo:?}");
        }
        // Only the closest command is suggested, not every similar one.
        for (typo, meant) in [("tody", "today"), ("undoo", "undo"), ("meetign", "meeting")] {
            let err = Cli::try_parse_validated_from(args(&[typo]))
                .unwrap_err()
                .to_string();
            assert!(
                err.contains(&format!("a similar subcommand exists: '{meant}'")),
                "{err}"
            );
        }
    }

    #[test]
    fn no_command_or_alias_is_hidden_except_the_internal_ones_and_retry() {
        fn check(cmd: &clap::Command) {
            for sub in cmd.get_subcommands() {
                // `retry` is the older command for the failed captures `inbox` lists, kept for
                // scripts.
                if ["_capture-worker", "_try-tour", "_harvest", "retry"].contains(&sub.get_name()) {
                    assert!(sub.is_hide_set());
                    continue;
                }
                assert!(!sub.is_hide_set(), "`{}` is hidden", sub.get_name());
                let hidden: Vec<_> = sub.get_aliases().collect();
                assert!(
                    hidden.is_empty(),
                    "`{}` has hidden aliases {hidden:?}",
                    sub.get_name()
                );
                check(sub);
            }
        }
        check(&command());
    }

    #[test]
    fn named_command_skips_option_values_and_keeps_hidden_retry_usage() {
        // `-p install` consumes `install` as the project value; the command is `completions`.
        let err = Cli::try_parse_validated_from(args(&["-p", "install", "completions"]))
            .unwrap_err()
            .to_string();
        assert!(!err.contains("Start a capture with a key"), "{err}");

        // `--title list` consumes `list` as the title value, not `meeting list`.
        let err = Cli::try_parse_validated_from(args(&[
            "meeting",
            "--title",
            "list",
            "--system-audio",
            "--file",
            "a.wav",
        ]))
        .unwrap_err()
        .to_string();
        assert!(err.contains("cannot be used with"), "{err}");

        // Hidden `retry` keeps its own usage on bad flags.
        let err = Cli::try_parse_validated_from(args(&["retry", "--list", "--drop"]))
            .unwrap_err()
            .to_string();
        assert!(err.contains("retry"), "{err}");
    }
}
