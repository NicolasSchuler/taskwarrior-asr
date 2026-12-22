#!/usr/bin/env bash
# Record the pictures in docs/assets/ again: live terminal recordings of taskvoice in throwaway
# sandboxes, with a loopback stand-in for the speech-to-text and language-model servers, plus two
# simulated screens drawn by taskvoice's own view functions.
#
#   demo/record-docs.sh [OUTPUT_DIR] [SCENE...]
#
# Scenes: recording meeting hero review today triage ask undo inbox (default: all).
# OUTPUT_DIR defaults to target/doc-pictures. Nothing is copied into docs/assets/: look at
# every picture first (see CONTRIBUTING.md, "Re-recording the documentation pictures").
#
# What it touches:
#   * Everything is written under OUTPUT_DIR: one sandbox per scene (demo/sandbox.sh with TMPDIR
#     pointed there), a HOME and XDG directories inside it, a config that points both servers
#     at the stand-in, the .cast recordings, GIFs and PNGs. Your tasks, config, keys and
#     meeting notes are not used.
#   * It starts one stand-in server (demo/mock-server.py) on 127.0.0.1:$MOCK_PORT and one tmux
#     server on a private socket under OUTPUT_DIR, and stops exactly those on exit.
#   * It never opens a microphone. Captures read a synthetic WAV file (`record --file`,
#     `import`). The recording and meeting screens cannot be recorded without a microphone, so
#     the `recording` and `meeting` scenes draw them with synthetic levels and words:
#     `cargo test --lib doc_frames -- --ignored` writes their .cast files.
#
# Requirements: bash, python3, tmux, asciinema 3, agg, ffmpeg, Taskwarrior (`task`), cargo (for
# the two simulated scenes), and a taskvoice build (default target/release/taskvoice; set
# TASKVOICE_BIN to use another). On Linux, set AGG_FONT to a monospace font you have, such as
# "DejaVu Sans Mono".

set -euo pipefail

ROOT=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
OUT=${1:-$ROOT/target/doc-pictures}
shift || true
SCENES=("$@")
[ ${#SCENES[@]} -eq 0 ] && SCENES=(recording meeting hero review today triage ask undo inbox)

TV_BIN=${TASKVOICE_BIN:-$ROOT/target/release/taskvoice}
[ -x "$TV_BIN" ] || { echo "no taskvoice at $TV_BIN: run cargo build --release or set TASKVOICE_BIN" >&2; exit 2; }
for tool in python3 tmux asciinema agg ffmpeg task; do
  command -v "$tool" >/dev/null || { echo "missing: $tool" >&2; exit 2; }
done
AGG_FONT=${AGG_FONT:-Menlo}
PORT=${MOCK_PORT:-18765}
COLS=78

mkdir -p "$OUT"
OUT=$(cd "$OUT" && pwd)
WORK="$OUT/.work"
mkdir -p "$WORK"
SOCK="$WORK/tmux.sock"
MOCK_PID=""
REC_PID="" # asciinema of the current scene (the tmux pane's process)

# Stop the current scene's recorder. Its interactive shell ignores TERM, so hang it up first;
# asciinema can outlive a killed tmux server otherwise.
stop_recorder() {
  [ -n "$REC_PID" ] || return 0
  pkill -HUP -P "$REC_PID" 2>/dev/null || true
  sleep 0.5
  kill "$REC_PID" 2>/dev/null || true
  sleep 0.5
  kill -KILL "$REC_PID" 2>/dev/null || true
  REC_PID=""
}

cleanup() {
  stop_recorder
  tmux -S "$SOCK" kill-server 2>/dev/null || true
  if [ -n "$MOCK_PID" ]; then kill "$MOCK_PID" 2>/dev/null || true; fi
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

# ---------------------------------------------------------------------------------------------
# Rendering.

agg_render() { # CAST GIF [LAST_FRAME_SECONDS]
  agg --font-family "$AGG_FONT" --font-size 25 --line-height 1.28 --theme github-dark \
    --idle-time-limit 2 --fps-cap 15 --last-frame-duration "${3:-3.2}" "$1" "$2" >/dev/null 2>&1
}

# still NAME [ROWS]: the GIF's last frame as NAME.png, cut to its first ROWS terminal rows.
# agg draws each row 32 pixels high (font size 25, line height 1.28) inside a margin.
still() {
  local crop=""
  if [ -n "${2:-}" ]; then crop=",crop=iw:$(($2 * 32 + 32)):0:0"; fi
  ffmpeg -v error -y -i "$WORK/$1.gif" -update 1 -vf "format=rgb24$crop" "$OUT/$1.png"
  echo "wrote $OUT/$1.png ($(wc -c <"$OUT/$1.png" | tr -d ' ') bytes)"
}

animation() { # NAME: keep the rendered GIF
  cp "$WORK/$1.gif" "$OUT/$1.gif"
  echo "wrote $OUT/$1.gif ($(wc -c <"$OUT/$1.gif" | tr -d ' ') bytes)"
}

# ---------------------------------------------------------------------------------------------
# The simulated scenes: taskvoice's view functions with synthetic input.

SIMULATED_WRITTEN=""
simulated() { # NAME: write the .cast files with the doc_frames tests (once), then render NAME
  if [ -z "$SIMULATED_WRITTEN" ]; then
    (cd "$ROOT" && DOC_FRAMES_DIR="$WORK" cargo test --locked --quiet --lib doc_frames -- --ignored >/dev/null)
    SIMULATED_WRITTEN=1
  fi
  agg_render "$WORK/$1.cast" "$WORK/$1.gif" 4
  animation "$1"
}

recording() { simulated recording; }
meeting() { simulated meeting; }

# ---------------------------------------------------------------------------------------------
# The live scenes: the stand-in server, a synthetic recording and a tmux pane per scene.

start_mock() {
  [ -n "$MOCK_PID" ] && return 0
  python3 -I "$ROOT/demo/mock-server.py" "$PORT" "${MOCK_DELAY:-0.6}" &
  MOCK_PID=$!
  sleep 0.5
  kill -0 "$MOCK_PID" 2>/dev/null || { echo "the stand-in server did not start on port $PORT" >&2; exit 1; }
  # Synthetic recordings; the stand-in picks a transcript by size and ignores the sound.
  python3 -I - "$WORK" <<'PY'
import math, random, struct, sys, wave
random.seed(7)
for name, secs in (("memo.wav", 2.0), ("memo-1.wav", 1.0), ("memo-2.wav", 1.5)):
    w = wave.open(f"{sys.argv[1]}/{name}", "wb")
    w.setnchannels(1); w.setsampwidth(2); w.setframerate(16000)
    frames = int(16000 * secs)
    w.writeframes(b"".join(struct.pack("<h", int(2500 * math.sin(i / 9.0) * random.random())) for i in range(frames)))
    w.close()
PY
}

tx() { tmux -S "$SOCK" "$@"; }
screen() { tx capture-pane -t rec -p 2>/dev/null || true; }

wait_for() { # TEXT [TIMEOUT_SECONDS]
  local deadline=$((SECONDS + ${2:-15}))
  until grep -qF -- "$1" <<<"$(screen)"; do
    [ $SECONDS -ge $deadline ] && { echo "timed out waiting for: $1" >&2; screen >&2; return 1; }
    sleep 0.1
  done
}

type_text() { # TEXT: typed one character at a time like a person
  local s=$1 i
  for ((i = 0; i < ${#s}; i++)); do
    tx send-keys -t rec -l -- "${s:i:1}"
    sleep 0.04
  done
}

run() { # COMMAND: type it and press Enter
  sleep 0.6
  type_text "$1"
  sleep 0.35
  tx send-keys -t rec Enter
}

key() { tx send-keys -t rec "$@"; }

# scene NAME ROWS COMMAND_COUNT SEED: start a recording shell in a fresh sandbox, a terminal
# ROWS high. The shell exits right after COMMAND_COUNT commands, which ends the recording.
scene() {
  local name=$1 rows=$2 commands=$3 seed=$4 dir="$WORK/$1"
  start_mock
  mkdir -p "$dir"
  cat >"$dir/scene.sh" <<EOF
set -e
export TMPDIR="$dir"
for v in \$(env | sed -n 's/^\(TASKVOICE_[A-Za-z0-9_]*\)=.*/\1/p'); do unset "\$v"; done
unset OPENAI_API_KEY ANTHROPIC_API_KEY GROQ_API_KEY
unset HTTP_PROXY HTTPS_PROXY ALL_PROXY http_proxy https_proxy all_proxy NO_PROXY no_proxy
unset CODEX_HOME COPILOT_HOME CLAUDE_PROJECT_DIR
export HOME="$dir/home" XDG_CONFIG_HOME="$dir/home/.config"
export XDG_STATE_HOME="$dir/home/.local/state" XDG_DATA_HOME="$dir/home/.local/share"
export XDG_CACHE_HOME="$dir/home/.cache"
mkdir -p "\$XDG_CONFIG_HOME" "\$XDG_STATE_HOME" "\$XDG_DATA_HOME" "\$XDG_CACHE_HOME"
export PATH="$(dirname "$TV_BIN"):\$PATH"
source "$ROOT/demo/sandbox.sh" >/dev/null
# Quiet Taskwarrior's own notices (overrides, the release-news reminder) in \`task list\`.
printf 'verbose=blank,label,footnote,affected,new-id\nnews.version=%s\n' "\$(task --version)" >>"\$TASKRC"
export TASKVOICE_CONFIG="\$TASKVOICE_SANDBOX/config.toml" TASKVOICE_DOCTOR_SKIP_MIC=1
cat >"\$TASKVOICE_CONFIG" <<CFG
[asr]
base_url = "http://127.0.0.1:$PORT/v1"
model = "whisper-large-v3"
[llm]
base_url = "http://127.0.0.1:$PORT/v1"
model = "qwen3-8b"
CFG
cp "$WORK/memo.wav" .
$seed
export TERM=xterm-256color COLORTERM=truecolor
cat >"$dir/rc" <<'RC'
PS1='\$ '
PROMPT_COMMAND='n=\$((n+1)); [ "\$n" -gt $commands ] && exit'
RC
clear
exec asciinema rec -q -f asciicast-v2 --overwrite --window-size ${COLS}x${rows} \
  --command "bash --rcfile '$dir/rc' --noprofile -i" "$WORK/$name.cast"
EOF
  tx -f /dev/null new-session -d -s rec -x $COLS -y "$rows" "bash '$dir/scene.sh'"
  REC_PID=$(tx display-message -p -t rec '#{pane_pid}')
  wait_for '$' 20
}

# finish NAME [fullscreen]: wait for the recording to end, then render it. With `fullscreen`,
# the recording ends on the last frame of a view that takes the whole window (Today, Triage),
# before it leaves the alternate screen.
finish() {
  local deadline=$((SECONDS + 30))
  while tx has-session -t rec 2>/dev/null; do
    [ $SECONDS -ge $deadline ] && { echo "scene $1 did not end" >&2; stop_recorder; tx kill-session -t rec 2>/dev/null; break; }
    sleep 0.2
  done
  REC_PID=""
  # Start at the first keystroke instead of on an empty prompt.
  python3 -I - "$WORK/$1.cast" "${2:-}" <<'PY'
import json, re, sys
path, mode = sys.argv[1], sys.argv[2]
plain = lambda d: re.sub(r"\x1b\[[0-9;?]*[A-Za-z]|\x1b\][^\x07]*\x07|[\r\n]", "", d).strip()
lines = open(path, encoding="utf-8").read().splitlines()
header, events = lines[0], [json.loads(l) for l in lines[1:] if l.strip()]
events = [e for e in events if e[1] == "o"]
start = next((e[0] for e in events if plain(e[2]) not in ("", "$")), 0.0)
start = max(0.0, start - 0.4)
if mode == "fullscreen":
    # The view clears its window when it closes (its last full clear); end on the frame before.
    clear = "\x1b[2J"
    last = max((i for i, e in enumerate(events) if clear in e[2]), default=None)
    if last is not None:
        before = events[last][2].rpartition(clear)[0]
        events = events[:last] + [[events[last][0], "o", before]]
with open(path, "w", encoding="utf-8") as f:
    f.write(header + "\n")
    for t, kind, data in events:
        f.write(json.dumps([round(max(0.0, t - start), 6), kind, data]) + "\n")
PY
  agg_render "$WORK/$1.cast" "$WORK/$1.gif" "${3:-3.2}"
}

# when DAYS FORMAT: the time DAYS days from now (negative: ago) in strftime FORMAT.
when() {
  python3 -I -c 'import datetime, sys
print((datetime.datetime.now() + datetime.timedelta(days=float(sys.argv[1]))).strftime(sys.argv[2]))' "$@"
}

hero() { # A voice memo -> Review -> change the due date -> commit -> task list
  scene hero 19 2 'taskvoice add "Prepare figures" >/dev/null
task rc.verbose=nothing add project:paper "Book the conference travel" >/dev/null'
  run "taskvoice record --file memo.wav"
  wait_for "[Enter] commit"; sleep 2.4
  key Tab; sleep 0.8
  key Tab; sleep 0.8
  key C-u; sleep 0.3
  type_text "+3d"; sleep 0.7
  key Enter; sleep 1.7
  key Enter; wait_for "undo:"; sleep 0.8
  run "task list"
  finish hero
  animation hero
}

review() { # A typed capture: change a title, undo it, skip an item, commit
  scene review 14 1 ':'
  run 'taskvoice text "Send the draft tomorrow, buy a birthday present"'
  wait_for "[Enter] commit"; sleep 2.2
  key Tab; sleep 0.9
  type_text " to the editor"; sleep 0.7
  key Enter; sleep 1.8
  key u; sleep 1.8
  key j; sleep 0.7
  key Space; sleep 1.5
  key Enter
  finish review
  animation review
}

today() { # Today: details, start, done, undo
  scene today 14 1 "taskvoice add 'Send draft' --due tomorrow --priority H >/dev/null
taskvoice add 'Submit the camera-ready abstract' --due $(when -1 %F) --priority M >/dev/null
task rc.verbose=nothing 1 annotate 'The failing case is the empty string' >/dev/null
task rc.verbose=nothing 2 start >/dev/null"
  run "taskvoice today"
  wait_for "quit"; sleep 1.6
  key j; sleep 0.5; key j; sleep 0.5; key j; sleep 0.7
  key Enter; sleep 2.2
  key Enter; sleep 0.6
  key k; sleep 0.7
  key s; wait_for "started"; sleep 1.6
  key j; sleep 0.7
  key d; wait_for "completed"; sleep 1.8
  key u; wait_for "undone"; sleep 1.8
  key q
  finish today fullscreen
  animation today
}

triage() { # Triage: raise one stale task's priority, the next card is shown
  scene triage 10 1 "printf '%s\n' \
'[{\"description\":\"Check related work for 2026 tokenizer papers\",\"project\":\"paper\",\"status\":\"pending\",\"entry\":\"$(when -60 %Y%m%dT090000Z)\",\"modified\":\"$(when -48 %Y%m%dT090000Z)\",\"uuid\":\"6f1d1b9e-4c1a-4d55-9a51-0b1a2c3d4e5f\",\"annotations\":[{\"entry\":\"$(when -48 %Y%m%dT090000Z)\",\"description\":\"Ana suggested the ACL Anthology search\"}]},
{\"description\":\"Ask the venue about supplementary video\",\"project\":\"paper\",\"status\":\"pending\",\"entry\":\"$(when -40 %Y%m%dT090000Z)\",\"modified\":\"$(when -31 %Y%m%dT090000Z)\",\"uuid\":\"0c9e7a52-8b3d-4f60-9e21-5d4c3b2a1f09\",\"due\":\"$(when 5 %Y%m%dT170000Z)\"},
{\"description\":\"Clean up the plotting scripts\",\"project\":\"paper\",\"status\":\"pending\",\"entry\":\"$(when -35 %Y%m%dT090000Z)\",\"modified\":\"$(when -22 %Y%m%dT090000Z)\",\"uuid\":\"9a8b7c6d-5e4f-4a3b-8c2d-1e0f9a8b7c6d\"}]' \
| task rc.verbose=nothing import - >/dev/null"
  run "taskvoice triage"
  wait_for "quit"; sleep 1.6
  key p; wait_for "raised"; sleep 2.0
  key q
  finish triage fullscreen
  still triage 8
}

ask() { # A typed question, answered from tasks and findings, with its sources
  scene ask 15 1 'taskvoice note "Editor needs a PDF" >/dev/null
taskvoice add "Send draft" --due tomorrow >/dev/null'
  run 'taskvoice ask "What did the editor ask for?"'
  finish ask
  # Up to the sources: the next rows say how much was searched, a line that wraps mid-word at
  # 78 columns.
  still ask 10
}

undo() { # Preview, then revert a capture saved without Review
  scene undo 11 2 'taskvoice add "Prepare figures" >/dev/null
taskvoice text --yes "Send the draft tomorrow. The editor needs a PDF. I finished the figures." >/dev/null 2>&1'
  run "taskvoice undo --dry-run"
  wait_for "Preview"; sleep 2.0
  run "taskvoice undo"
  finish undo
  still undo
}

inbox() { # Phone memos imported into the inbox, waiting for Review
  scene inbox 17 2 "mkdir voice-memos
cp '$WORK/memo-1.wav' voice-memos/voice-memo-1.wav
cp '$WORK/memo-2.wav' voice-memos/voice-memo-2.wav
touch -t $(when -0.09 %Y%m%d%H%M) voice-memos/voice-memo-1.wav
touch -t $(when -0.08 %Y%m%d%H%M) voice-memos/voice-memo-2.wav"
  run "taskvoice import -p paper voice-memos"
  wait_for "Imported"; sleep 1.0
  run "taskvoice inbox --list"
  finish inbox
  still inbox
}

for s in "${SCENES[@]}"; do
  case $s in
    recording | meeting | hero | review | today | triage | ask | undo | inbox) "$s" ;;
    *) echo "unknown scene: $s" >&2; exit 2 ;;
  esac
done
