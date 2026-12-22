# Throwaway taskvoice environment for recording the documentation pictures or trying commands safely.
#
#   source demo/sandbox.sh
#
# It creates a temporary Taskwarrior database, taskvoice state directory, meetings directory and
# Git repository (`paper`) with a few seed tasks, and moves this shell into that repository. Your
# real tasks, meeting notes and taskvoice state are never touched (except `install … --apply`,
# which still writes to your terminal or agent configuration). Your normal config file (servers
# and keys) is still used. Notifications and latency metrics are off, findings use the default
# `finding` tag, and the prompt is a plain `$ `. To record one command by hand,
# `$TASKVOICE_SANDBOX/demo.bashrc` starts a bash with that prompt that exits right after its first
# command, so the recording ends on taskvoice's receipt; demo/record-docs.sh makes the pictures in
# docs/assets/ (see CONTRIBUTING.md). Close the shell when you are done.

_sandbox_tmp="${TMPDIR:-/tmp}"
_sandbox_tmp="${_sandbox_tmp%/}"
TASKVOICE_SANDBOX=$(mktemp -d "${_sandbox_tmp}/taskvoice-sandbox.XXXXXX") || return 1
unset _sandbox_tmp
mkdir -p "$TASKVOICE_SANDBOX/task" "$TASKVOICE_SANDBOX/hooks" "$TASKVOICE_SANDBOX/state" "$TASKVOICE_SANDBOX/meetings" "$TASKVOICE_SANDBOX/paper" || return 1
printf 'data.location=%s\nhooks.location=%s\n' "$TASKVOICE_SANDBOX/task" "$TASKVOICE_SANDBOX/hooks" >"$TASKVOICE_SANDBOX/taskrc" || return 1
cat >"$TASKVOICE_SANDBOX/demo.bashrc" <<'EOF' || return 1
PS1='$ '
PROMPT_COMMAND='[ -n "$demo_started" ] && exec true; demo_started=1'
EOF

export TASKRC="$TASKVOICE_SANDBOX/taskrc" TASKDATA="$TASKVOICE_SANDBOX/task"
export TASKVOICE_STATE_DIR="$TASKVOICE_SANDBOX/state"
export TASKVOICE_MEETING_DIR="$TASKVOICE_SANDBOX/meetings"
export TASKVOICE_NOTIFY=false TASKVOICE_RECORD_METRICS=false TASKVOICE_FINDING_TAG=finding
unset KITTY_WINDOW_ID TMUX NO_COLOR
unset GIT_DIR GIT_WORK_TREE GIT_INDEX_FILE GIT_COMMON_DIR GIT_OBJECT_DIRECTORY GIT_ALTERNATE_OBJECT_DIRECTORIES
PS1='$ '
if [ -n "${ZSH_VERSION:-}" ]; then
  # shellcheck disable=SC2034
  PROMPT='$ '
fi

cd "$TASKVOICE_SANDBOX/paper" || return 1
GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_NOSYSTEM=1 git -c core.hooksPath=/dev/null init -q || return 1
GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_NOSYSTEM=1 git -c core.hooksPath=/dev/null -c user.name=demo -c user.email=demo@example.invalid -c commit.gpgsign=false commit -q --no-verify --allow-empty -m "Start the paper" || return 1
for description in "Fix the tokenizer test" "Write the related-work section" \
  "Rerun the baseline on the new data split" "Email the co-authors about the deadline"; do
  "${TASKVOICE_TASK_BIN:-task}" rc.verbose=nothing add project:paper "$description" >/dev/null || return 1
done

echo "taskvoice sandbox ready: $TASKVOICE_SANDBOX (repository paper, 4 open tasks)"
