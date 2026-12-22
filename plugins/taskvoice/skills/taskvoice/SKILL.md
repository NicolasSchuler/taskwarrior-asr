---
name: taskvoice
description: Use the taskvoice MCP tools when the user mentions TODOs, deadlines, project progress or past experimental results, before re-running experiments, or when finishing tracked work.
---

- When the user mentions TODOs, deadlines, project progress, or past experimental results, call `taskvoice` MCP tools (`get_project_context`, `list_todos`, `search_findings`) before proposing work.
- Check `search_findings` before re-running experiments or ablations so past dead ends are not repeated.
- When finishing a tracked task or discovering a reusable dead end, offer to update Taskwarrior via `complete_todo` or `log_finding`.
- Prefer `taskvoice` project context over guessing open tasks from commit history.
