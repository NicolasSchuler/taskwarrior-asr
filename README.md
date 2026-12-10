# taskvoice

A blazing-fast, single-binary, voice- and LLM-powered companion CLI and MCP server for [Taskwarrior](https://taskwarrior.org/), written in Rust.

`taskvoice` captures microphone audio immediately on launch with a live, flicker-free in-place terminal waveform (`DEC 2026` synchronized updates), transcribes through any OpenAI-compatible ASR endpoint, structures rambling speech into clean Taskwarrior **todos**, timestamped **findings/notes**, and **task actions** (`done`, `update`, `annotate`, `start`, `stop`, `wait:`), scopes automatically to the active Git repository (worktree-safe), tracks end-to-end latency telemetry, and exposes your project's tasks and findings to coding agents via a built-in stdio MCP server.

---

## Features

- **Instant capture & animated inline UI** — Opens the microphone first, prefetches Taskwarrior context in parallel while you speak, renders directly at your cursor (never full-screen takeover), shows capture-time duplicate/related hints, and prints a compact permanent scrollback receipt with optional latency badge.
- **Anti-graveyard researcher workflows** — Daily focus TUI (`taskvoice today` / `focus`), stale-task sweeper (`taskvoice triage`), instant zero-LLM capture & completion (`add`, `note`, `done`), full-text finding search (`findings <query> --tag -v`), weekly Markdown digests (`digest [--summarize]`), and cooldown-throttled shell status nudges (`status --oneline --cooldown 60m`).
- **Built-in performance telemetry** — Records private (`chmod 600`) per-stage timings (`mic_open`, `first_audio`, `encode`, `asr`, `snapshot`, `llm`, `commit`, `sync_md`), ASR real-time factor, and LLM tokens/sec to `~/.local/state/taskvoice/perf.jsonl`; inspect anytime with `taskvoice perf` or `--timings`.
- **Worktree-safe Git repo auto-scoping & provenance** — Uses `--git-common-dir` so worktrees share one Taskwarrior project, supports per-repo `.taskvoice.toml` overrides (`project`, `tags`, `vocabulary`, `finding_tag`, optional repo-local `sync_markdown`), automatically attaches `git: <branch>@<sha>` provenance to logged findings, and remembers `last_repo` for global OS hotkeys.
- **Bring-your-own ASR & LLM** — Independently configurable OpenAI-compatible `/audio/transcriptions` and `/chat/completions` endpoints (local `llama.cpp` + Whisper/Parakeet/Cohere-ASR or cloud APIs), sharing a keep-alive HTTP client with KV-cache-friendly static prompts.
- **Safe Taskwarrior 3.x / 2.x integration** — Isolates sibling projects accurately (`paper` matches `paper.*` without leaking `paper-private`), attaches verbatim `transcript:` annotations when speech is compressed, always isolates text behind `--`, normalizes ISO/DST dates, and supports `flock`-locked batch rollback (`taskvoice undo`).
- **Conversational recall (`taskvoice ask`)** — Ask spoken or typed questions over your Taskwarrior JSON export with keyword-ranked retrieval across all findings + recent completed tasks.
- **First-class Kitty & hotkey support** — Native Kitty OSC 99 notifications (auto-falling back inside `tmux`), interruptible overlay exit modes (`notify` / `pause` / `instant`, with `ask --overlay` holding open to read), and `flock`-guarded `taskvoice toggle` start/stop capture with max-duration cap and offline audio recovery (`taskvoice retry`).
- **Full meeting mode (`taskvoice meeting` / `meet`)** — Bounded-memory, crash-safe chunked audio capture with live background ASR transcription, interactive timestamped bookmarks (`m` / `b`), attendee hints (`--attendees`), automatic map-reduce summarization for multi-hour meetings, Markdown notes (summary, decisions, topics, open questions, action items, full transcript), interactive Taskwarrior task review with `meeting:` provenance annotations, and `list` / `show` / `reprocess` / `delete` management.
- **Coding-agent ready (MCP + Context)** — Built-in stdio JSON-RPC 2.0 MCP server (`taskvoice mcp`, batch-capable, 13 tools including meetings + context resource), ANSI-free `taskvoice context` brief, optional atomic `sync_markdown`, and `taskvoice install agy`.

---

## Quickstart

### Prerequisites
- Rust toolchain (2024 edition, `rustc >= 1.89`)
- Taskwarrior (`task` 3.x or 2.x — run `task` once if you have not initialized `~/.taskrc` yet)
- An OpenAI-compatible ASR endpoint (local Whisper/Parakeet/Cohere-ASR server or cloud API) and LLM endpoint (local `llama.cpp` or cloud API)

### Install & Onboard

```bash
cargo install --path .
taskvoice init
taskvoice doctor
taskvoice
```

---

## Usage

| Command | Description |
| --- | --- |
| `taskvoice` (or `taskvoice record`) | Record from mic with live waveform, transcribe, structure, review, and commit |
| `taskvoice meeting` (alias `meet`) `[--title T] [--attendees "A, B"] [--device D] [--file F \| --transcript T]` | Record a full meeting (or ingest audio/transcript), generate Markdown summary/decisions/topics, and review extracted Taskwarrior tasks |
| `taskvoice meeting <list\|show\|reprocess\|delete>` | Browse past meetings, display summaries/transcripts (`latest` or ID prefix, `--all`), re-run ASR/LLM summarization (`--recommit`), or delete sessions (`-y`/`--yes` non-interactively) |
| `taskvoice --file clip.wav` | Transcribe & structure an existing audio file |
| `taskvoice text "finish ablation by Friday"` | Structure typed (or piped) text without using a microphone |
| `taskvoice add "text" [--due +3d] [--wait +1d] [--priority H] [-t tag] [--global]` | Instant zero-LLM task creation scoped to the active repo |
| `taskvoice note "text" [-t tag] [--global]` | Instant zero-LLM finding/note logging (auto-attaches `git: branch@sha`) |
| `taskvoice today` (alias `focus`) `[--all]` | Interactive daily focus view (`s` start/stop, `d` done, `w` wait +7d, `a` note, `x` del) |
| `taskvoice triage [--stale-days 14] [--all]` | One-card-at-a-time stale task sweeper (`d` done, `w`/`W` defer, `p` promote, `k` keep, `x` drop) |
| `taskvoice done <ID\|UUID\|query> [--all]` | Complete a task by ID, UUID, or local fuzzy match (zero LLM, undoable) |
| `taskvoice ask [QUESTION] [--all]` | Spoken (if omitted) or typed Q&A over tasks, completed work, and findings |
| `taskvoice findings` (alias `notes`) `[QUERY] [--tag TAG] [-v] [--all]` | Search & list logged findings/notes (`-v` displays `git:` and `transcript:` annotations) |
| `taskvoice status [--oneline] [--cooldown 60m]` | Compact repo status summary (ideal for shell `chpwd` hooks) |
| `taskvoice digest [--since 7] [--all] [--summarize]` | Weekly Markdown digest of completed tasks & findings (optional LLM executive summary) |
| `taskvoice perf [--last 50] [--since DAYS]` | Latency telemetry report (p50/p90/max, sparkline, ASR RTF, LLM tok/s, bottleneck hints) |
| `taskvoice undo [--dry-run]` | Revert (or preview with `--dry-run`) the most recently committed batch |
| `taskvoice retry [ID] [--list] [--drop]` | List, retry (latest or by ID/prefix), or drop saved failed/offline captures from `~/.local/state/taskvoice/failed/` |
| `taskvoice context [--all] [--format md\|json]` | Print an ANSI-free brief of open ready TODOs and recent findings |
| `taskvoice toggle` | Headless start/stop voice capture for global OS hotkeys (preserves audio if offline) |
| `taskvoice mcp` | Start the built-in stdio JSON-RPC 2.0 MCP server |
| `taskvoice init` | Two-minute interactive onboarding wizard |
| `taskvoice doctor [--skip-mic]` | Animated diagnostic checklist (Taskwarrior, mic, ASR, LLM JSON, Kitty/agy) |
| `taskvoice install <kitty\|shell\|hotkey\|agy> [--apply]` | Print or install ready-to-use integration configs |

**Useful global flags:** `-y` / `--yes` (commit without review), `--timings` (print stage waterfall), `--plain` (no ANSI/animations), `--json` (machine-readable JSON), `--overlay` (Kitty overlay exit handling), `-p <PROJECT>` (project override), `--no-project` (disable Git repo project scoping).

### Interactive Key Controls
- **Recording:** `Enter` send · `Space` pause/resume · `Esc` / `Ctrl+C` cancel
- **Meeting Recording:** `Enter` finish & summarize · `Space` pause/resume · `m` instant bookmark · `b`/`M` labeled bookmark note · `Esc` cancel (double-`Esc` guard after 10s)
- **Transcribing / Structuring / Ask:** `Esc` / `Ctrl+C` cancel mid-request cleanly
- **Review:** `Enter` commit · `↑`/`↓` (`j`/`k`) select · `x`/`Space` skip · `t` flip `+ TODO` ↔ `◆ FINDING` · `g` toggle global (no project) · `p` cycle priority (`H`/`M`/`L`/none) · `d` toggle raw `task` preview · `e` edit TOML/JSON in `$EDITOR` · `r` re-record · `Esc` cancel
- **Today:** `↑`/`↓` (`j`/`k`) select · `s` start/stop · `d` done · `w` wait +7d · `a` annotate · `x` delete · `q` quit
- **Triage:** `d` done · `w` wait +7d · `W` wait +30d · `p` promote to `P:H` · `k`/`Enter` keep · `x` drop · `q` quit

---

## Configuration

Global config lives at `~/.config/taskvoice/config.toml` (honors `XDG_CONFIG_HOME` and `TASKVOICE_CONFIG`). Private state files (`last_repo`, `history.jsonl`, `perf.jsonl`, `capture.pid`, `failed/`) live in `~/.local/state/taskvoice/` (honors `XDG_STATE_HOME` and `TASKVOICE_STATE_DIR`).

### Example 1: Local Self-Hosted (`llama.cpp` + Whisper / Parakeet / Cohere-ASR)

```toml
# Global domain terms injected into ASR `prompt` and LLM prompt
vocabulary = ["Taskwarrior", "FlashAttention", "RoPE", "LoRA", "Parakeet"]

[asr]
base_url = "http://127.0.0.1:8081/v1"
model = "whisper-large-v3"
timeout_secs = 60
# language = "en"

[llm]
base_url = "http://127.0.0.1:8080/v1"
model = "qwen3"
timeout_secs = 45
# disable_thinking = false
# instructions = "Keep task descriptions concise and tag GPU experiments with +gpu"

[audio]
# device = "MacBook Pro Microphone"
sample_rate = 16000
max_duration_secs = 600   # safety cap for headless `toggle` captures

[ui]
animations = true
overlay_exit = "notify"   # "notify" (OSC 99 + interruptible 450ms flash) | "pause" | "instant"
show_raw_commands = false

[behavior]
default_due_time = "23:59:59"
auto_detect_repo = true
notify = true
finding_tag = "finding"       # customize to "note" or "notes" if preferred
annotate_transcript = true    # attach verbatim raw transcript as a Taskwarrior annotation
attach_git_context = true     # attach `git: <branch>@<sha>` provenance to logged findings
record_metrics = true         # log stage timings to perf.jsonl (mode 0600, no task text)
# inbox_tag = "inbox"         # optional: auto-tag unreviewed captures

[meeting]
# dir = "~/Documents/meetings"  # default: ~/.local/state/taskvoice/meetings
chunk_secs = 120                # silence-aware chunk size for live & long-WAV ASR
max_duration_secs = 14400       # safety cap for live meeting recordings (4 hours)
live_transcribe = true          # transcribe chunks in the background while recording
keep_audio = false              # keep chunk WAVs after success (failed chunks always kept)
llm_timeout_secs = 180          # longer LLM timeout for full-meeting summarization
```

### Example 2: Cloud OpenAI-Compatible APIs

Prefer `api_key_env` pointing at an exported environment variable (if you paste a literal key during `taskvoice init`, it is saved as `api_key` with `chmod 600` file permissions):

```toml
[asr]
base_url = "https://api.openai.com/v1"
api_key_env = "OPENAI_API_KEY"
model = "gpt-4o-mini-transcribe"
timeout_secs = 60

[llm]
base_url = "https://api.openai.com/v1"
api_key_env = "OPENAI_API_KEY"
model = "gpt-4o-mini"
timeout_secs = 45
```

Every setting can also be overridden via `TASKVOICE_*` environment variables (e.g. `TASKVOICE_ASR_BASE_URL`, `TASKVOICE_ASR_API_KEY`, `TASKVOICE_LLM_BASE_URL`, `TASKVOICE_LLM_MODEL`, `TASKVOICE_LLM_API_KEY`, `TASKVOICE_LLM_INSTRUCTIONS`, `TASKVOICE_FINDING_TAG`, `TASKVOICE_RECORD_METRICS`, `TASKVOICE_ATTACH_GIT_CONTEXT`, `TASKVOICE_VOCABULARY`). You can also pass per-run focus guidance to any LLM structuring or meeting pass with `-i` / `--instructions` / `--focus "<text>"` (including `meeting reprocess`).

### Per-Repository `.taskvoice.toml`

Place an optional `.taskvoice.toml` at the root of any Git repository:

```toml
project = "paper.icml26"
tags = ["research"]
vocabulary = ["FlashAttention-3", "SwiGLU", "Muon"]
finding_tag = "note"                  # optional per-repo override (default: config behavior.finding_tag)
sync_markdown = ".taskvoice/TASKS.md" # optional repo-local atomic Markdown mirror (no symlinks / `..`)
meetings_dir = ".taskvoice/meetings"  # optional repo-local directory for Markdown meeting summaries
# instructions = "Focus on benchmark numbers, regressions, and ablation action items"
```

---

## Kitty, Shell & Global Hotkey Setup

### Kitty Terminal Overlays

Run `taskvoice install kitty --apply` (or add manually to `~/.config/kitty/kitty.conf`):

```conf
map ctrl+shift+v launch --type=overlay --cwd=current taskvoice --overlay
map ctrl+shift+alt+v launch --type=overlay --cwd=current taskvoice --overlay --no-project
map ctrl+shift+a launch --type=overlay --cwd=current taskvoice ask --overlay
```

Because Kitty launches overlays with `--cwd=current`, `taskvoice` immediately scopes tasks to your active Git repo, renders tear-free via DEC 2026 synchronized output, sends a native Kitty OSC 99 notification on commit, keeps `ask --overlay` open until keypress, and holds the overlay open on errors so nothing vanishes unread.

### Shell Helpers & `last_repo` Tracking

```bash
taskvoice install shell
```

### Global OS Hotkeys (`taskvoice toggle`)

```bash
taskvoice install hotkey
```

Press your hotkey once to start recording in the background (scoped to `last_repo`), and press again to stop, transcribe, structure, commit, and receive a desktop notification summarizing every saved item and end-to-end duration.

---

## Coding-Agent Integration (MCP + Antigravity CLI)

### Antigravity CLI (`agy`)

```bash
# Preview commands, allowlist, and AGENTS.md snippet:
taskvoice install agy

# Or register the MCP server directly:
taskvoice install agy --apply
```

### Built-in MCP Server (`taskvoice mcp`)

Exposes a lightweight JSON-RPC 2.0 server (supporting single and batch requests) over `stdin`/`stdout` with:

- **Tools (13):**
  - `get_project_context(cwd?, project?, include_findings?)`
  - `list_todos(cwd?, project?, status?, tag?, limit?)`
  - `search_findings(query?, cwd?, project?, all_projects?, limit?)`
  - `add_todo(description, cwd?, project?, due?, wait?, priority?, tags?)`
  - `log_finding(description, cwd?, project?, tags?)`
  - `update_todo(id_or_uuid, description?, project?, due?, wait?, priority?, add_tags?, remove_tags?, annotate?, cwd?)`
  - `complete_todo(id_or_uuid, cwd?)`
  - `start_todo(id_or_uuid, cwd?)`
  - `stop_todo(id_or_uuid, cwd?)`
  - `snooze_todo(id_or_uuid, wait, cwd?)`
  - `list_projects_summary()`
  - `list_meetings(query?, cwd?, project?, all_projects?, limit?)`
  - `get_meeting(id?, cwd?, project?, all_projects?, include_transcript?)`
- **Resource:**
  - `taskvoice://context/current` (`text/markdown` brief of ready open TODOs and recent findings)

---

## Development & Verification

```bash
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
```

## License

MIT — see [LICENSE](LICENSE).
