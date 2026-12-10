use std::path::PathBuf;

use clap::{Args, Parser, Subcommand, ValueEnum};

#[derive(Debug, Parser)]
#[command(
    name = "taskvoice",
    version,
    about = "Blazing-fast voice- and LLM-powered companion CLI & MCP server for Taskwarrior",
    long_about = None,
    propagate_version = true
)]
pub struct Cli {
    /// Commit proposed items immediately without interactive review.
    #[arg(short = 'y', long, global = true)]
    pub yes: bool,

    /// Disable animations and ANSI styling (clean line-oriented output).
    #[arg(long, global = true)]
    pub plain: bool,

    /// Emit machine-readable JSON output where supported.
    #[arg(long, global = true)]
    pub json: bool,

    /// Optimize exit behavior for Kitty terminal overlays (respects ui.overlay_exit).
    #[arg(long, global = true)]
    pub overlay: bool,

    /// Override the detected Taskwarrior project name.
    #[arg(
        short = 'p',
        long,
        global = true,
        value_name = "PROJECT",
        conflicts_with = "no_project"
    )]
    pub project: Option<String>,

    /// Disable automatic Git repository project binding (record/operate globally).
    #[arg(long, global = true)]
    pub no_project: bool,

    /// Suppress desktop and Kitty OSC 99 notifications.
    #[arg(long, global = true)]
    pub no_notify: bool,

    /// Print per-stage latency breakdown after capture or Q&A.
    #[arg(long, global = true)]
    pub timings: bool,

    /// Path to an alternate taskvoice config.toml file.
    #[arg(long, global = true, value_name = "PATH", env = "TASKVOICE_CONFIG")]
    pub config: Option<PathBuf>,

    /// Custom instructions / focus guidance passed to the LLM structuring or meeting summarization pass.
    #[arg(
        short = 'i',
        long = "instructions",
        alias = "focus",
        global = true,
        value_name = "TEXT"
    )]
    pub instructions: Option<String>,

    /// Transcribe an existing audio file instead of opening the microphone (default command).
    #[arg(long, value_name = "WAV_PATH")]
    pub file: Option<PathBuf>,

    #[command(subcommand)]
    pub command: Option<Command>,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Record audio from the microphone, transcribe, structure, and commit to Taskwarrior.
    Record(RecordArgs),

    /// Record a full meeting (or process an audio/transcript file) to generate summaries, decisions, and tasks.
    #[command(alias = "meet")]
    Meeting(MeetingArgs),

    /// Structure typed text through the LLM and commit to Taskwarrior without using a mic.
    Text(TextArgs),

    /// Zero-LLM direct task creation (instant, offline, auto-scoped to active repo).
    Add(QuickAddArgs),

    /// Zero-LLM direct finding/note logging (auto-attaches git branch@sha when enabled).
    Note(QuickNoteArgs),

    /// Interactive daily focus view (active, overdue, and top ready tasks with 1-key actions).
    #[command(alias = "focus")]
    Today(TodayArgs),

    /// Sweep stale open tasks one card at a time (done, wait +7d/+30d, promote, keep, or drop).
    Triage(TriageArgs),

    /// Complete a task by numeric ID, UUID, or local fuzzy description match (zero LLM).
    Done(DoneArgs),

    /// Headless start/stop voice capture for global OS hotkeys.
    Toggle(ToggleArgs),

    /// Internal background audio capture worker spawned by `taskvoice toggle`.
    #[command(name = "_capture-worker", hide = true)]
    CaptureWorker(CaptureWorkerArgs),

    /// Ask a spoken or typed question over your Taskwarrior tasks and findings.
    Ask(AskArgs),

    /// Search and list logged findings / notes for the current repository (or --all).
    #[command(alias = "notes")]
    Findings(FindingsArgs),

    /// Show compact repo task status (designed for shell chpwd hooks with --oneline --cooldown).
    Status(StatusArgs),

    /// Generate a weekly Markdown digest of completed work and findings (optional --summarize).
    Digest(DigestArgs),

    /// Show end-to-end latency telemetry (p50/p90/max, ASR RTF, LLM tok/s, bottleneck hints).
    Perf(PerfArgs),

    /// Revert the most recently committed capture batch.
    Undo(UndoArgs),

    /// Retry or list saved failed/offline captures (audio WAV or transcript).
    Retry(RetryArgs),

    /// Print an ANSI-free brief of open TODOs and recent findings for humans or coding agents.
    Context(ContextArgs),

    /// Run the built-in stdio JSON-RPC 2.0 MCP server for coding agents.
    Mcp,

    /// Launch the interactive onboarding wizard to configure ASR, LLM, audio, and integrations.
    Init,

    /// Run a live diagnostic checklist for Taskwarrior, microphone, ASR, LLM, and Kitty.
    Doctor(DoctorArgs),

    /// Print or install ready-to-use integrations for Kitty, shell, global hotkeys, or Antigravity CLI.
    Install(InstallArgs),
}

#[derive(Debug, Args, Default)]
pub struct RecordArgs {
    /// Transcribe an existing WAV/audio file instead of capturing from the microphone.
    #[arg(long, value_name = "PATH")]
    pub file: Option<PathBuf>,
}

#[derive(Debug, Args, Default)]
pub struct MeetingArgs {
    /// Optional meeting title (the LLM derives one automatically if omitted).
    #[arg(long, value_name = "TITLE")]
    pub title: Option<String>,

    /// Comma-separated or repeatable attendee / speaker names (biases ASR and task attribution).
    #[arg(short = 'a', long = "attendees", value_name = "NAMES")]
    pub attendees: Vec<String>,

    /// Override audio input device for this meeting (e.g. external mic or virtual loopback device).
    #[arg(long, value_name = "DEVICE")]
    pub device: Option<String>,

    /// Transcribe and summarize an existing meeting audio file (long WAVs are auto-chunked).
    #[arg(long, value_name = "AUDIO_PATH")]
    pub file: Option<PathBuf>,

    /// Summarize an existing meeting transcript file (`-` to read stdin) without running ASR.
    #[arg(long, value_name = "TEXT_PATH", conflicts_with = "file")]
    pub transcript: Option<PathBuf>,

    /// Write the rendered Markdown meeting summary to this exact file path.
    #[arg(short = 'o', long, value_name = "MD_PATH")]
    pub output: Option<PathBuf>,

    /// Target audio chunk duration in seconds for chunked transcription (overrides config).
    #[arg(long, value_name = "SECS")]
    pub chunk_secs: Option<u64>,

    /// Disable live background transcription during recording (transcribe chunks after stopping).
    #[arg(long)]
    pub no_live_transcribe: bool,

    /// Keep chunk WAV audio files on disk after successful transcription.
    #[arg(long)]
    pub keep_audio: bool,

    /// Save the meeting summary Markdown only; skip interactive Taskwarrior task review/commit.
    #[arg(long)]
    pub no_tasks: bool,

    /// Also include a one-line meeting summary card (`+finding`) in the Taskwarrior review batch.
    #[arg(long)]
    pub log_summary: bool,

    #[command(subcommand)]
    pub action: Option<MeetingCommand>,
}

#[derive(Debug, Subcommand)]
pub enum MeetingCommand {
    /// List recorded meetings with ID, date, duration, project, title, and status.
    #[command(alias = "ls")]
    List(MeetingListArgs),

    /// Display a saved meeting summary (pass `latest` or an ID prefix).
    Show(MeetingShowArgs),

    /// Re-run ASR on any failed/untranscribed chunks and re-summarize a saved meeting session.
    Reprocess(MeetingReprocessArgs),

    /// Delete a saved meeting session (and its stored audio chunks, if any).
    #[command(alias = "rm")]
    Delete(MeetingDeleteArgs),
}

#[derive(Debug, Args, Default)]
pub struct MeetingListArgs {
    /// Show meetings across all projects instead of scoping to the active repository.
    #[arg(long)]
    pub all: bool,

    /// Maximum number of recent meetings to display.
    #[arg(short = 'n', long, default_value_t = 20)]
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

    /// Update the meeting summary Markdown only without reviewing/committing Taskwarrior tasks.
    #[arg(long)]
    pub no_tasks: bool,

    /// Force re-committing extracted tasks even if this meeting already committed tasks earlier.
    #[arg(long)]
    pub recommit: bool,

    /// Also include a one-line meeting summary card (`+finding`) in the Taskwarrior review batch.
    #[arg(long)]
    pub log_summary: bool,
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
    /// Natural-language input to structure (reads stdin if omitted and stdin is piped).
    #[arg(value_name = "INPUT")]
    pub input: Vec<String>,
}

#[derive(Debug, Args)]
pub struct QuickAddArgs {
    /// Task description (reads stdin if omitted and stdin is piped).
    #[arg(value_name = "TEXT")]
    pub text: Vec<String>,

    /// Due date or datetime (`YYYY-MM-DD`, `YYYY-MM-DDTHH:MM:SS`, or `tomorrow`).
    #[arg(long, value_name = "DATE")]
    pub due: Option<String>,

    /// Defer task until this date/datetime (`YYYY-MM-DD` or `+7d`).
    #[arg(long, value_name = "DATE")]
    pub wait: Option<String>,

    /// Priority (`H`, `M`, or `L`).
    #[arg(long, value_name = "H|M|L")]
    pub priority: Option<String>,

    /// Additional tag(s) to attach (repeatable).
    #[arg(short = 't', long = "tag", value_name = "TAG")]
    pub tags: Vec<String>,

    /// Create as a global task (no project) even when inside a Git repository.
    #[arg(long)]
    pub global: bool,
}

#[derive(Debug, Args)]
pub struct QuickNoteArgs {
    /// Finding / note description (reads stdin if omitted and stdin is piped).
    #[arg(value_name = "TEXT")]
    pub text: Vec<String>,

    /// Additional tag(s) to attach (repeatable).
    #[arg(short = 't', long = "tag", value_name = "TAG")]
    pub tags: Vec<String>,

    /// Log as a global finding/note (no project) even when inside a Git repository.
    #[arg(long)]
    pub global: bool,
}

#[derive(Debug, Args, Default)]
pub struct TodayArgs {
    /// Show tasks across all projects instead of scoping to the active repo.
    #[arg(long)]
    pub all: bool,
}

#[derive(Debug, Args, Default)]
pub struct TriageArgs {
    /// Triage stale tasks across all projects instead of only the active repo.
    #[arg(long)]
    pub all: bool,

    /// Minimum untouched age in days before a task enters triage.
    #[arg(long, default_value_t = 14)]
    pub stale_days: u64,
}

#[derive(Debug, Args)]
pub struct DoneArgs {
    /// Task numeric ID, UUID, or fuzzy description keywords.
    #[arg(value_name = "ID_OR_QUERY")]
    pub query: Vec<String>,

    /// Search across all projects instead of only the active repository.
    #[arg(long)]
    pub all: bool,
}

#[derive(Debug, Args, Default)]
pub struct ToggleArgs {
    /// Override working directory recorded in PID metadata.
    #[arg(long, hide = true)]
    pub cwd: Option<PathBuf>,
}

#[derive(Debug, Args)]
pub struct CaptureWorkerArgs {
    /// Working directory captured when recording started.
    #[arg(long)]
    pub cwd: Option<PathBuf>,

    /// Explicit PID file path for worker lifecycle management.
    #[arg(long)]
    pub pid_file: Option<PathBuf>,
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
    #[arg(long, value_name = "PATH")]
    pub file: Option<PathBuf>,
}

#[derive(Debug, Args)]
pub struct FindingsArgs {
    /// Optional keyword search across descriptions, tags, and annotations.
    #[arg(value_name = "QUERY")]
    pub query: Vec<String>,

    /// Filter by an additional tag (e.g. `--tag lora`).
    #[arg(long, value_name = "TAG")]
    pub tag: Option<String>,

    /// Display attached annotations (`git:`, `transcript:`, etc.) beneath each finding.
    #[arg(short = 'v', long)]
    pub verbose: bool,

    /// Show findings across all projects instead of only the active repository.
    #[arg(long)]
    pub all: bool,

    /// Maximum number of recent findings to display.
    #[arg(short = 'n', long, default_value_t = 25)]
    pub limit: usize,
}

#[derive(Debug, Args, Default)]
pub struct StatusArgs {
    /// Emit a compact single-line status (ideal for shell `chpwd` hooks).
    #[arg(long)]
    pub oneline: bool,

    /// Suppress repeated output for the same repo within this window (e.g. `60m`, `2h`, `30`).
    #[arg(long, value_name = "DURATION")]
    pub cooldown: Option<String>,
}

#[derive(Debug, Args)]
pub struct DigestArgs {
    /// Lookback window in days.
    #[arg(long, default_value_t = 7)]
    pub since: u64,

    /// Include all projects instead of only the active repository.
    #[arg(long)]
    pub all: bool,

    /// Ask the configured LLM to synthesize a 3–5 bullet executive summary.
    #[arg(long)]
    pub summarize: bool,
}

#[derive(Debug, Args)]
pub struct PerfArgs {
    /// Maximum number of recent records to analyze.
    #[arg(long, default_value_t = 50)]
    pub last: usize,

    /// Only include records from the last N days.
    #[arg(long, value_name = "DAYS")]
    pub since: Option<u64>,
}

#[derive(Debug, Args, Default)]
pub struct RetryArgs {
    /// Optional filename or prefix of a specific saved capture to retry (defaults to latest).
    #[arg(value_name = "ID")]
    pub id: Option<String>,

    /// List all saved failed captures and their metadata without retrying.
    #[arg(long)]
    pub list: bool,

    /// Delete/discard the targeted failed capture instead of retrying it.
    #[arg(long)]
    pub drop: bool,
}

#[derive(Debug, Args, Default)]
pub struct UndoArgs {
    /// Preview which batch and items would be reverted without modifying Taskwarrior.
    #[arg(long)]
    pub dry_run: bool,
}

#[derive(Debug, Args, Default)]
pub struct DoctorArgs {
    /// Skip the live microphone capture probe (useful in headless CI environments).
    #[arg(long, env = "TASKVOICE_DOCTOR_SKIP_MIC")]
    pub skip_mic: bool,
}

#[derive(Debug, Args)]
pub struct ContextArgs {
    /// Include tasks and findings across all projects instead of only the active repo.
    #[arg(long)]
    pub all: bool,

    /// Output format for the context brief.
    #[arg(long, value_enum, default_value_t = ContextFormat::Md)]
    pub format: ContextFormat,

    /// Exclude logged findings/notes from the context brief.
    #[arg(long)]
    pub no_findings: bool,

    /// Maximum number of recent findings to include.
    #[arg(long, default_value_t = 15)]
    pub findings_limit: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum ContextFormat {
    Md,
    Json,
}

#[derive(Debug, Args)]
pub struct InstallArgs {
    /// Integration target to generate or install.
    #[arg(value_enum)]
    pub target: InstallTarget,

    /// Apply changes directly (e.g., append to kitty.conf or run `agy mcp add`).
    #[arg(long)]
    pub apply: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum InstallTarget {
    Kitty,
    Shell,
    Hotkey,
    Agy,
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

        let c3 = Cli::try_parse_from(["taskvoice", "text", "-i", "only bugs", "fix crash"]).unwrap();
        assert_eq!(c3.instructions.as_deref(), Some("only bugs"));
    }
}
