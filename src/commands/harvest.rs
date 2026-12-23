//! `taskvoice harvest`: findings and follow-up tasks from a coding agent's session, proposed in
//! the inbox for Review. Nothing reaches Taskwarrior until a person opens the entry
//! with `taskvoice inbox` and confirms it.
//!
//! The agent's session-end hook runs `taskvoice harvest --agent AGENT` with the hook's JSON on
//! stdin (Claude Code <https://code.claude.com/docs/en/hooks#sessionend>, Codex
//! <https://learn.chatgpt.com/docs/hooks>; both name the session's `transcript_path` and `cwd`).
//! Both agents give such a hook a second or so, Codex waiting for it, so `harvest` only reads
//! that input, starts the hidden `_harvest` worker detached from the agent and exits 0. Every
//! problem goes to `worker.log` instead of the agent's screen.
//!
//! The worker reads at most [`MAX_TRANSCRIPT_READ`] bytes from the transcript's end, keeps the
//! newest messages of the user and the agent within `agents.harvest_max_chars` (see
//! [`transcript`]), sends them with the project's open tasks to the LLM as a capture would, and
//! queues what it proposes to create, never a change to an existing task. Nothing happens
//! unless `agents.harvest_sessions` is on in the user's own config.

pub(crate) mod transcript;

use std::env;
use std::fs;
use std::io::{self, IsTerminal, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;

use chrono::{DateTime, Local, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::application::inbox::{QueueRequest, queue};
use crate::application::workspace::spawn_workspace_prefetch_at;
use crate::application::{CaptureRequest, capture_origin};
use crate::cli::{Cli, HarvestAgent, HarvestWorkerArgs};
use crate::config::{Config, state_dir};
use crate::context::resolve_context;
use crate::llm::StructureOutcome;
use crate::notify::{Event, EventKind, emit_event};
use crate::providers::Providers;
use crate::recovery::inbox::InboxSource;
use crate::state::format::{self, NewerFormat, ReadError};
use crate::state::{Links, acquire_blocking_lock, open_regular, write_private_file_atomic};
use crate::taskwarrior::TaskwarriorClient;
use crate::worker_log::WorkerLog;

const HARVESTED_FILE: &str = "harvested.json";
const HARVESTED_LOCK: &str = "harvested.lock";
const HARVESTED_FORMAT: u32 = 1;
const MAX_HARVESTED_ENTRIES: usize = 200;

/// How long `harvest` waits for the hook's JSON before it gives up, well inside the second or
/// so an agent allows.
const HOOK_INPUT_WAIT: Duration = Duration::from_millis(500);

/// The most hook input read; the JSON is a few hundred bytes.
const MAX_HOOK_INPUT: u64 = 64 * 1024;

/// The most transcript read, from its end: enough for the newest messages around even large
/// tool output, which is skipped.
pub(crate) const MAX_TRANSCRIPT_READ: u64 = 4 * 1024 * 1024;

/// What the model is told about the text, before the repository's own instructions.
const HARVEST_INSTRUCTIONS: &str = "This is not dictation. The text is the end of a conversation between the user (\"User:\") and a coding agent (\"Agent:\"). Propose only what is worth keeping after the session: findings (results, decisions, dead ends and why they failed) and follow-up tasks that were left open. Do not propose work the session finished, and do not complete, change or delete existing tasks. Write each item so that it is clear without the conversation. Propose nothing when nothing is worth keeping.";

/// `harvest` was started by hand: it reads a hook's input, so it needs a pipe.
#[derive(Debug, thiserror::Error)]
#[error(
    "`taskvoice harvest` reads a coding agent's hook input on stdin; `taskvoice install claude-harvest` or `codex-harvest` sets up the hook that runs it"
)]
pub struct HarvestNeedsHook;

/// The fields of the hook's JSON `harvest` uses.
#[derive(Debug, Deserialize)]
struct HookInput {
    transcript_path: Option<PathBuf>,
    cwd: Option<PathBuf>,
}

/// What `harvest` passes on to its worker, besides the agent.
struct HarvestLaunch<'a> {
    exe: &'a Path,
    config_path: Option<&'a Path>,
    project: Option<&'a str>,
    no_project: bool,
}

/// `taskvoice harvest --agent AGENT`, before the config loads: read the hook's input and start
/// the worker, or note in `worker.log` why not (a config that does not load included). Fails
/// only without a hook (a terminal on stdin).
pub(crate) fn run_harvest(cli: &Cli, agent: HarvestAgent) -> anyhow::Result<()> {
    if io::stdin().is_terminal() {
        return Err(HarvestNeedsHook.into());
    }
    // Without a state directory there is nowhere to say anything; the agent is not told.
    let Ok(state_dir) = state_dir() else {
        return Ok(());
    };
    let log = WorkerLog::new(&state_dir);
    let session = agent.label();
    let cfg = match Config::load(cli.config.as_deref()) {
        Ok(loaded) => loaded.config,
        Err(err) => {
            log.error(&format!(
                "harvest: a {session} session ended, but the config did not load ({err}); nothing was read or sent"
            ));
            return Ok(());
        }
    };
    if !cfg.agents.harvest_sessions {
        log.info(&format!(
            "harvest: a {session} session ended; agents.harvest_sessions is off, so nothing was read or sent"
        ));
        return Ok(());
    }
    let started = env::current_exe()
        .map_err(|err| format!("this program's path is unknown ({err})"))
        .and_then(|exe| {
            let launch = HarvestLaunch {
                exe: &exe,
                config_path: cli.config.as_deref(),
                project: cli.project.as_deref(),
                no_project: cli.no_project,
            };
            let input = read_hook_input(io::stdin(), HOOK_INPUT_WAIT)?;
            let (transcript, cwd) = session_files(input, &exe)?;
            harvest_worker_command(&launch, agent, &transcript, &cwd)
                .spawn()
                .map_err(|err| format!("could not start the worker ({err})"))
        });
    match started {
        Ok(child) => log.info(&format!(
            "harvest: a {session} session ended; worker pid {} started",
            child.id()
        )),
        Err(problem) => log.error(&format!(
            "harvest: a {session} session ended, but {problem}"
        )),
    }
    Ok(())
}

/// The hook's JSON from `input`, read on a thread so that an input that never ends cannot hold
/// the agent longer than `wait`.
fn read_hook_input(input: impl Read + Send + 'static, wait: Duration) -> Result<HookInput, String> {
    let (sender, receiver) = mpsc::channel();
    std::thread::spawn(move || {
        let mut raw = Vec::new();
        let read = input.take(MAX_HOOK_INPUT).read_to_end(&mut raw);
        let _ = sender.send(read.map(|_| raw));
    });
    let raw = match receiver.recv_timeout(wait) {
        Ok(Ok(raw)) => raw,
        Ok(Err(err)) => return Err(format!("its input could not be read ({err})")),
        Err(_) => return Err("its input did not arrive in time".into()),
    };
    serde_json::from_slice(&raw).map_err(|_| "its input is not the hook's JSON".into())
}

/// The transcript and the folder the session ran in, checked: an absolute path to an existing
/// `.jsonl` file, and an existing folder (`exe`'s for a session without one).
fn session_files(input: HookInput, exe: &Path) -> Result<(PathBuf, PathBuf), String> {
    let transcript = input
        .transcript_path
        .filter(|path| path.is_absolute())
        .ok_or("its input names no transcript")?;
    if transcript.extension().and_then(|ext| ext.to_str()) != Some("jsonl") || !transcript.is_file()
    {
        return Err("the transcript it names is not a .jsonl file".into());
    }
    let cwd = input
        .cwd
        .filter(|dir| dir.is_absolute() && dir.is_dir())
        .or_else(|| exe.parent().map(Path::to_path_buf))
        .ok_or("the session's folder is gone")?;
    Ok((transcript, cwd))
}

/// The detached worker: this executable with the global options that pick the config and the
/// project, in the session's folder, with no terminal and in a session of its own, so the agent
/// exiting does not end it.
fn harvest_worker_command(
    launch: &HarvestLaunch<'_>,
    agent: HarvestAgent,
    transcript: &Path,
    cwd: &Path,
) -> Command {
    let mut cmd = Command::new(launch.exe);
    if let Some(config) = launch.config_path {
        cmd.arg("--config").arg(config);
    }
    if let Some(project) = launch.project {
        cmd.arg("--project").arg(project);
    } else if launch.no_project {
        cmd.arg("--no-project");
    }
    cmd.arg("_harvest")
        .arg("--agent")
        .arg(agent.name())
        .arg("--transcript")
        .arg(transcript)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    crate::process::detach_from_terminal(&mut cmd);
    cmd
}

/// The hidden `_harvest` worker: propose in the inbox what the session's end is worth keeping.
/// Always ends quietly: what happened goes to `worker.log` (stages, counts and paths, never the
/// conversation or the proposals).
pub(crate) async fn run_harvest_worker(
    request: CaptureRequest<'_>,
    args: &HarvestWorkerArgs,
) -> anyhow::Result<()> {
    let mut log = WorkerLog::new(request.state_dir);
    if let Err(err) = harvest(request, args, &mut log).await {
        log.error(&format!("harvest: {err}"));
    }
    Ok(())
}

async fn harvest(
    request: CaptureRequest<'_>,
    args: &HarvestWorkerArgs,
    log: &mut WorkerLog,
) -> anyhow::Result<()> {
    let CaptureRequest {
        cfg,
        state_dir,
        cwd,
        explicit_project,
        ..
    } = request;
    let agent = args.agent.label();
    if !cfg.agents.harvest_sessions {
        log.info("harvest: agents.harvest_sessions is off; nothing was read or sent");
        return Ok(());
    }
    let tail = read_tail(&args.transcript, MAX_TRANSCRIPT_READ)?;
    let text = transcript::conversation_tail_from_jsonl(&tail, cfg.agents.harvest_budget());
    if text.is_empty() {
        log.info(&format!(
            "harvest: the {agent} session has no messages to read"
        ));
        return Ok(());
    }
    log.redact(&text);

    let ctx = resolve_context(cfg, cwd, state_dir, explicit_project, false, false);
    let transcript_key =
        fs::canonicalize(&args.transcript).unwrap_or_else(|_| args.transcript.clone());
    let tail_digest = harvest_digest(&text, ctx.project.as_deref(), ctx.instructions.as_deref());
    if already_harvested(state_dir, &transcript_key, &tail_digest) {
        log.info(&format!(
            "harvest: this {agent} session was already harvested with no new messages; nothing was sent"
        ));
        return Ok(());
    }

    let mut workspace = spawn_workspace_prefetch_at(
        TaskwarriorClient::default(),
        ctx.clone(),
        cfg.behavior.default_due_time.clone(),
        Local::now(),
        false,
    )
    .await?;
    if let Some(warning) = &workspace.log_warning {
        log.error(&format!("harvest: {warning}"));
    }
    let snapshot = &mut workspace.snapshot;
    snapshot.custom_instructions = Some(match snapshot.custom_instructions.take() {
        Some(repository) => format!("{HARVEST_INSTRUCTIONS}\n\n{repository}"),
        None => HARVEST_INSTRUCTIONS.to_string(),
    });

    let llm = Providers::new(cfg)?.llm;
    let items = match llm.structure_optional_with_fallback(&text, snapshot).await {
        StructureOutcome::Structured { items, .. } => items,
        // `LlmError` never quotes the provider's reply or the text sent.
        StructureOutcome::Fallback { error, .. } => {
            anyhow::bail!(
                "the language model could not propose anything ({error}); nothing was queued"
            )
        }
    };
    let proposed = items.len();
    let items: Vec<_> = items
        .into_iter()
        .filter(|item| item.kind.creates_task())
        .collect();
    for item in &items {
        log.redact(&item.description);
    }
    if items.is_empty() {
        let _ = record_harvested(state_dir, &transcript_key, &tail_digest);
        if proposed == 0 {
            log.info(&format!(
                "harvest: nothing worth keeping in the {agent} session"
            ));
        } else {
            log.info(&format!(
                "harvest: nothing worth keeping in the {agent} session ({proposed} change(s) to existing tasks left out)"
            ));
        }
        return Ok(());
    }
    let queued = items.len();
    let origin = capture_origin(&ctx, cwd, None, Local::now().fixed_offset());
    let label = format!("{agent} session");
    let path = queue(QueueRequest {
        state_dir,
        origin: &origin,
        source: InboxSource::Agent,
        transcript: &label,
        items: Some(items),
        left_out: Vec::new(),
        open_tasks: &workspace.snapshot.open_tasks,
        source_file: None,
    })?;
    let _ = record_harvested(state_dir, &transcript_key, &tail_digest);
    emit_event(
        &cfg.behavior.on_event,
        &Event::new(EventKind::Queued, "agent", ctx.project.as_deref()).with_count(queued),
    );
    log.info(&format!(
        "harvest: queued {queued} item(s) from the {agent} session in the inbox at {} ({} change(s) to existing tasks left out)",
        path.display(),
        proposed - queued
    ));
    Ok(())
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct HarvestedFile {
    #[serde(default)]
    entries: Vec<HarvestedEntry>,
}

#[derive(Debug, Serialize, Deserialize)]
struct HarvestedEntry {
    path: PathBuf,
    sha256: String,
    harvested_at: DateTime<Utc>,
}

fn harvest_digest(text: &str, project: Option<&str>, instructions: Option<&str>) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"taskvoice harvest tail v1\0");
    hasher.update(project.unwrap_or("").as_bytes());
    hasher.update(b"\0");
    hasher.update(instructions.unwrap_or("").as_bytes());
    hasher.update(b"\0");
    hasher.update(text.as_bytes());
    hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn load_harvested(state_dir: &Path) -> Result<HarvestedFile, anyhow::Error> {
    let path = state_dir.join(HARVESTED_FILE);
    let raw = match fs::read(&path) {
        Ok(raw) => raw,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(HarvestedFile::default()),
        Err(err) => return Err(err.into()),
    };
    format::from_json(&raw, HARVESTED_FORMAT).map_err(|err| match err {
        ReadError::Newer(found) => {
            NewerFormat::version(path, "harvested sessions", found, HARVESTED_FORMAT).into()
        }
        ReadError::Invalid => anyhow::anyhow!("{} is damaged", path.display()),
    })
}

fn already_harvested(state_dir: &Path, transcript: &Path, digest: &str) -> bool {
    load_harvested(state_dir).ok().is_some_and(|file| {
        file.entries
            .iter()
            .any(|entry| entry.path == transcript && entry.sha256 == digest)
    })
}

fn record_harvested(state_dir: &Path, transcript: &Path, digest: &str) -> anyhow::Result<()> {
    let _lock = acquire_blocking_lock(&state_dir.join(HARVESTED_LOCK))?;
    let mut file = load_harvested(state_dir)?;
    file.entries.retain(|entry| entry.path != transcript);
    file.entries.push(HarvestedEntry {
        path: transcript.to_path_buf(),
        sha256: digest.to_string(),
        harvested_at: Utc::now(),
    });
    if file.entries.len() > MAX_HARVESTED_ENTRIES {
        let drop = file.entries.len() - MAX_HARVESTED_ENTRIES;
        file.entries.drain(..drop);
    }
    let body = format::to_json_pretty(&file, HARVESTED_FORMAT)?;
    write_private_file_atomic(&state_dir.join(HARVESTED_FILE), &body, true)?;
    Ok(())
}

/// The end of the regular file at `path`: at most `limit` bytes, starting at a line. Uses
/// [`open_regular`] so a FIFO or device can never block the worker.
fn read_tail(path: &Path, limit: u64) -> io::Result<String> {
    let (mut file, meta) = open_regular(path, Links::Follow).map_err(|err| match err {
        crate::state::RegularFileError::Io(io_err) => io_err,
        other => io::Error::new(io::ErrorKind::InvalidInput, other.to_string()),
    })?;
    let length = meta.len();
    let start = length.saturating_sub(limit);
    file.seek(SeekFrom::Start(start))?;
    let mut raw = Vec::new();
    file.take(limit).read_to_end(&mut raw)?;
    let text = String::from_utf8_lossy(&raw);
    Ok(match (start > 0, text.find('\n')) {
        // The first line was cut: it starts before the window.
        (true, Some(newline)) => text[newline + 1..].to_string(),
        (true, None) => String::new(),
        (false, _) => text.into_owned(),
    })
}
