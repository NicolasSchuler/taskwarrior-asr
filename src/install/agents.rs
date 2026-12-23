//! Coding agents: where each keeps its MCP servers (read by `doctor`) and how
//! `taskvoice install AGENT` registers taskvoice's server with it. A new agent is one row of
//! [`AGENTS`].
//!
//! Formats and commands were checked against each agent's documentation on 2026-12-22:
//! Claude Code <https://code.claude.com/docs/en/mcp>, `/permissions`, `/hooks`, `/plugins`;
//! Codex <https://learn.chatgpt.com/docs/extend/mcp>; Gemini CLI
//! <https://geminicli.com/docs/tools/mcp-server/>; Cursor <https://cursor.com/docs/mcp>;
//! VS Code <https://code.visualstudio.com/docs/agents/reference/mcp-configuration>; Zed
//! <https://zed.dev/docs/ai/mcp>; Claude Desktop
//! <https://modelcontextprotocol.io/docs/develop/connect-local-servers>; Antigravity
//! <https://antigravity.google/docs/mcp>. None was tried with the real agent by the project.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, bail};
use serde_json::{Value, json};

use super::json_edit::{JsonInsert, insert_server, parse_jsonc};
use super::{Apply, InstallTarget, IntegrationPaths, shell_word};
use crate::config::display_path;
use crate::process::without_taskvoice_variables;
use crate::state::resolve_link;

pub(super) const AGY_NAME: &str = "Antigravity";

/// The folder an agent's configuration path is relative to.
#[derive(Clone, Copy)]
enum Base {
    Home,
    /// `~/Library/Application Support` on macOS, else `$XDG_CONFIG_HOME` or `~/.config`.
    AppConfig,
    /// `$XDG_CONFIG_HOME` or `~/.config`, also on macOS.
    XdgConfig,
    /// `$CODEX_HOME` or `~/.codex`.
    CodexHome,
    /// `$COPILOT_HOME` or `~/.copilot`.
    CopilotHome,
}

/// How a configuration file lists MCP servers.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Format {
    /// JSON (comments allowed) with the servers under `mcpServers`, or `servers` as VS Code's
    /// profile `mcp.json` has it.
    Json,
    /// Claude Code's `~/.claude.json`: `mcpServers` for every project, and
    /// `projects.<folder>.mcpServers` for one.
    ClaudeCode,
    /// Codex's TOML, with one `[mcp_servers.<name>]` table per server.
    CodexToml,
    /// Zed's `settings.json` (JSON with comments), servers under `context_servers`.
    Zed,
}

struct AgentFile {
    base: Base,
    path: &'static str,
    format: Format,
}

/// How `--apply` registers the server.
enum Register {
    /// Run the agent's own command: `program` with `args(exe)`.
    Command {
        program: &'static str,
        args: fn(&str) -> Vec<String>,
    },
    /// Add `entry(exe)` under `mcpServers` in the agent's first file.
    JsonFile { entry: fn(&str) -> Value },
    /// Only print `entry(exe)` for the user to add.
    PrintOnly { entry: fn(&str) -> Value },
}

pub(crate) struct Agent {
    name: &'static str,
    target: InstallTarget,
    /// The target's name on the command line.
    install_name: &'static str,
    /// Where its user-level servers live; the first is where `--apply` writes for a JSON file.
    files: &'static [AgentFile],
    register: Register,
}

impl Agent {
    pub(crate) fn apply(&self) -> Apply {
        match self.register {
            Register::Command { .. } => Apply::AgentCommand,
            Register::JsonFile { .. } => Apply::JsonEntry,
            Register::PrintOnly { .. } => {
                Apply::PrintOnly("this agent's settings are only printed; nothing to `--apply`")
            }
        }
    }
}

fn stdio_entry(exe: &str) -> Value {
    json!({"command": exe, "args": ["mcp"]})
}

fn typed_stdio_entry(exe: &str) -> Value {
    json!({"type": "stdio", "command": exe, "args": ["mcp"]})
}

const AGENTS: [Agent; 8] = [
    Agent {
        name: "Claude Code",
        target: InstallTarget::Claude,
        install_name: "claude",
        files: &[AgentFile {
            base: Base::Home,
            path: ".claude.json",
            format: Format::ClaudeCode,
        }],
        register: Register::Command {
            program: "claude",
            args: |exe| {
                [
                    "mcp",
                    "add",
                    "--scope",
                    "user",
                    "taskvoice",
                    "--",
                    exe,
                    "mcp",
                ]
                .map(String::from)
                .to_vec()
            },
        },
    },
    Agent {
        name: "Codex",
        target: InstallTarget::Codex,
        install_name: "codex",
        files: &[AgentFile {
            base: Base::CodexHome,
            path: "config.toml",
            format: Format::CodexToml,
        }],
        register: Register::Command {
            program: "codex",
            args: |exe| {
                ["mcp", "add", "taskvoice", "--", exe, "mcp"]
                    .map(String::from)
                    .to_vec()
            },
        },
    },
    Agent {
        name: "Gemini CLI",
        target: InstallTarget::Gemini,
        install_name: "gemini",
        files: &[AgentFile {
            base: Base::Home,
            path: ".gemini/settings.json",
            format: Format::Json,
        }],
        register: Register::Command {
            program: "gemini",
            args: |exe| {
                ["mcp", "add", "-s", "user", "taskvoice", exe, "mcp"]
                    .map(String::from)
                    .to_vec()
            },
        },
    },
    Agent {
        name: AGY_NAME,
        target: InstallTarget::Agy,
        install_name: "agy",
        files: &[AgentFile {
            base: Base::Home,
            path: ".gemini/config/mcp_config.json",
            format: Format::Json,
        }],
        register: Register::Command {
            program: "agy",
            args: |exe| {
                ["mcp", "add", "taskvoice", exe, "mcp"]
                    .map(String::from)
                    .to_vec()
            },
        },
    },
    Agent {
        name: "Cursor",
        target: InstallTarget::Cursor,
        install_name: "cursor",
        files: &[AgentFile {
            base: Base::Home,
            path: ".cursor/mcp.json",
            format: Format::Json,
        }],
        register: Register::JsonFile {
            entry: typed_stdio_entry,
        },
    },
    Agent {
        name: "VS Code",
        target: InstallTarget::Vscode,
        install_name: "vscode",
        files: &[
            AgentFile {
                base: Base::CopilotHome,
                path: "mcp-config.json",
                format: Format::Json,
            },
            AgentFile {
                base: Base::AppConfig,
                path: "Code/User/mcp.json",
                format: Format::Json,
            },
        ],
        register: Register::JsonFile {
            entry: |exe| json!({"type": "stdio", "command": exe, "args": ["mcp"], "tools": ["*"]}),
        },
    },
    Agent {
        name: "Claude Desktop",
        target: InstallTarget::ClaudeDesktop,
        install_name: "claude-desktop",
        files: &[AgentFile {
            base: Base::AppConfig,
            path: "Claude/claude_desktop_config.json",
            format: Format::Json,
        }],
        register: Register::JsonFile { entry: stdio_entry },
    },
    Agent {
        name: "Zed",
        target: InstallTarget::Zed,
        install_name: "zed",
        files: &[AgentFile {
            base: Base::XdgConfig,
            path: "zed/settings.json",
            format: Format::Zed,
        }],
        register: Register::PrintOnly { entry: stdio_entry },
    },
];

pub(super) fn agent(target: InstallTarget) -> Option<&'static Agent> {
    AGENTS.iter().find(|agent| agent.target == target)
}

fn resolve(file: &AgentFile, paths: &IntegrationPaths) -> Option<PathBuf> {
    let home = || paths.home.clone();
    let base = match file.base {
        Base::Home => home(),
        Base::AppConfig => paths.app_config.clone(),
        Base::XdgConfig => paths.xdg_config.clone(),
        Base::CodexHome => paths
            .codex_home
            .clone()
            .or_else(|| home().map(|h| h.join(".codex"))),
        Base::CopilotHome => paths
            .copilot_home
            .clone()
            .or_else(|| home().map(|h| h.join(".copilot"))),
    };
    Some(base?.join(file.path))
}

/// The user-level servers in `text` as `(name, command)`, or `None` when it does not parse.
/// With `all_projects`, Claude Code's per-project servers count too.
fn servers(
    text: &str,
    format: Format,
    all_projects: bool,
) -> Option<Vec<(String, Option<String>)>> {
    let entries = |section: Option<&Value>| -> Vec<(String, Option<String>)> {
        section
            .and_then(Value::as_object)
            .map(|servers| {
                servers
                    .iter()
                    .map(|(name, entry)| {
                        let command = entry
                            .get("command")
                            .and_then(|c| c.as_str().or_else(|| c.get("path")?.as_str()));
                        (name.clone(), command.map(str::to_string))
                    })
                    .collect()
            })
            .unwrap_or_default()
    };
    match format {
        Format::CodexToml => {
            let config = text.parse::<toml::Table>().ok()?;
            let servers = config.get("mcp_servers").and_then(toml::Value::as_table);
            Some(
                servers
                    .map(|servers| {
                        servers
                            .iter()
                            .map(|(name, entry)| {
                                let command = entry.get("command").and_then(|c| c.as_str());
                                (name.clone(), command.map(str::to_string))
                            })
                            .collect()
                    })
                    .unwrap_or_default(),
            )
        }
        Format::Zed => Some(entries(parse_jsonc(text).ok()?.get("context_servers"))),
        Format::Json | Format::ClaudeCode => {
            let config = parse_jsonc(text).ok()?;
            let mut found = entries(config.get("mcpServers"));
            if format == Format::Json {
                found.extend(entries(config.get("servers")));
            }
            if format == Format::ClaudeCode && all_projects {
                for project in config
                    .get("projects")
                    .and_then(Value::as_object)
                    .into_iter()
                    .flat_map(|projects| projects.values())
                {
                    found.extend(entries(project.get("mcpServers")));
                }
            }
            Some(found)
        }
    }
}

fn runs_taskvoice(command: Option<&str>) -> bool {
    command
        .and_then(|command| Path::new(command.trim()).file_stem())
        .is_some_and(|stem| stem == "taskvoice")
}

/// The agents whose configuration registers a server named `taskvoice` or running it, in
/// [`AGENTS`] order. Only server entries count, so a note that mentions taskvoice does not.
pub(super) fn registered(paths: &IntegrationPaths) -> Vec<&'static str> {
    AGENTS
        .iter()
        .filter(|agent| {
            agent.files.iter().any(|file| {
                resolve(file, paths)
                    .and_then(|path| fs::read_to_string(path).ok())
                    .and_then(|text| servers(&text, file.format, true))
                    .is_some_and(|servers| {
                        servers.iter().any(|(name, cmd)| {
                            name == "taskvoice" || runs_taskvoice(cmd.as_deref())
                        })
                    })
            })
        })
        .map(|agent| agent.name)
        .collect()
}

/// What the agent's user-level files already hold.
enum Existing {
    Nothing,
    /// An entry runs taskvoice: its name and file.
    Ours(String, PathBuf),
    /// A server named `taskvoice` runs something else.
    Taken(PathBuf),
}

fn existing(agent: &Agent, paths: &IntegrationPaths) -> Existing {
    for file in agent.files {
        let Some(path) = resolve(file, paths) else {
            continue;
        };
        let Some(servers) = fs::read_to_string(&path)
            .ok()
            .and_then(|text| servers(&text, file.format, false))
        else {
            continue;
        };
        if let Some((name, _)) = servers
            .iter()
            .find(|(_, cmd)| runs_taskvoice(cmd.as_deref()))
        {
            return Existing::Ours(name.clone(), path);
        }
        if servers.iter().any(|(name, _)| name == "taskvoice") {
            return Existing::Taken(path);
        }
    }
    Existing::Nothing
}

/// The agents whose command is in one of `dirs`, as `(name, install target)`.
pub(super) fn on_path(dirs: &[PathBuf]) -> Vec<(&'static str, &'static str)> {
    AGENTS
        .iter()
        .filter_map(|agent| match agent.register {
            Register::Command { program, .. } => {
                crate::taskwarrior::find_executable(dirs.iter().cloned(), program)?;
                Some((agent.name, agent.install_name))
            }
            _ => None,
        })
        .collect()
}

/// `taskvoice install AGENT [--apply]`.
pub(super) fn install(
    target: InstallTarget,
    apply: bool,
    paths: &IntegrationPaths,
    exe: &Path,
    read_tools: &[&str],
) -> anyhow::Result<String> {
    let Some(agent) = agent(target) else {
        bail!("no coding agent for this target");
    };
    let exe = exe.display().to_string();
    let target_name = agent.install_name;
    let mut out = String::new();
    match &agent.register {
        Register::Command { program, args } => {
            let argv = args(&exe);
            let line = std::iter::once(program.to_string())
                .chain(argv.iter().map(|a| shell_word(a)))
                .collect::<Vec<_>>()
                .join(" ");
            if apply {
                out.push_str(&run_registration(agent, paths, program, &argv, &line)?);
            } else {
                out.push_str(&format!(
                    "# Register taskvoice's MCP server with {} for all your projects\n# (`taskvoice install {target_name} --apply` runs this command):\n{line}\n",
                    agent.name
                ));
            }
        }
        Register::JsonFile { entry } => {
            let path = resolve(&agent.files[0], paths).context("no home folder")?;
            let entry = entry(&exe);
            if apply {
                out.push_str(&add_to_file(agent, paths, &path, &entry)?);
            } else {
                out.push_str(&format!(
                    "# Add to {} (`taskvoice install {target_name} --apply` adds only this entry\n# and keeps the rest of the file):\n{}\n",
                    display_path(&path),
                    pretty(&json!({"mcpServers": {"taskvoice": entry}}))
                ));
            }
        }
        Register::PrintOnly { entry } => {
            let path = resolve(&agent.files[0], paths).context("no home folder")?;
            out.push_str(&format!(
                "# Add to {} (merge `taskvoice` into an existing \"context_servers\"):\n{}\n",
                display_path(&path),
                pretty(&json!({"context_servers": {"taskvoice": entry(&exe)}}))
            ));
        }
    }
    out.push_str(&extras(agent, read_tools));
    Ok(out)
}

fn pretty(value: &Value) -> String {
    serde_json::to_string_pretty(value).unwrap_or_else(|_| value.to_string())
}

fn run_registration(
    agent: &Agent,
    paths: &IntegrationPaths,
    program: &str,
    argv: &[String],
    line: &str,
) -> anyhow::Result<String> {
    match existing(agent, paths) {
        Existing::Ours(name, path) => {
            return Ok(format!(
                "✓ {} already runs taskvoice's MCP server (`{name}` in {}); nothing changed.\n\n",
                agent.name,
                display_path(&path)
            ));
        }
        Existing::Taken(path) => bail!(
            "{} already has a different MCP server named `taskvoice` in {}; nothing changed. Remove or rename it, then run this again.",
            agent.name,
            display_path(&path)
        ),
        Existing::Nothing => {}
    }
    match without_taskvoice_variables(&mut Command::new(program))
        .args(argv)
        .status()
    {
        Ok(status) if status.success() => Ok(format!(
            "✓ Registered taskvoice's MCP server with {} by running:\n  {line}\n\n",
            agent.name
        )),
        Ok(status) => bail!("`{line}` failed ({status}); taskvoice changed nothing itself"),
        Err(err) => bail!(
            "could not run `{program}` ({err}). Install {} or put it on your PATH, or run this yourself:\n  {line}",
            agent.name
        ),
    }
}

fn add_to_file(
    agent: &Agent,
    paths: &IntegrationPaths,
    path: &Path,
    entry: &Value,
) -> anyhow::Result<String> {
    if let Existing::Ours(name, other) = existing(agent, paths)
        && other != path
    {
        return Ok(format!(
            "✓ {} already runs taskvoice's MCP server (`{name}` in {}); nothing changed.\n\n",
            agent.name,
            display_path(&other)
        ));
    }
    let target =
        resolve_link(path).with_context(|| format!("could not write {}", path.display()))?;
    let text = match fs::read_to_string(&target) {
        Ok(text) => text,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(err) => {
            return Err(anyhow::Error::from(err).context(format!(
                "could not read {}; nothing changed",
                path.display()
            )));
        }
    };
    let result = insert_server(&text, "mcpServers", "taskvoice", entry, |_, value| {
        runs_taskvoice(value.get("command").and_then(Value::as_str))
    })
    .map_err(|problem| {
        anyhow::anyhow!(
            "{} is not valid JSON ({problem}); nothing changed",
            display_path(path)
        )
    })?;
    match result {
        JsonInsert::AlreadyPresent(name) => Ok(format!(
            "✓ {} already runs taskvoice's MCP server (`{name}` in {}); nothing changed.\n\n",
            agent.name,
            display_path(path)
        )),
        JsonInsert::NameTaken => bail!(
            "{} already has a different MCP server named `taskvoice`; nothing changed. Remove or rename it, then run this again.",
            display_path(path)
        ),
        JsonInsert::Inserted(updated) => {
            let mut backup_note = String::new();
            if !text.is_empty() {
                let backup = backup_path(&target);
                // Owner-only from the start: the settings can hold other servers' keys.
                crate::state::write_private_file_atomic(&backup, text.as_bytes(), true)
                    .with_context(|| {
                        format!("could not back up {}; nothing changed", path.display())
                    })?;
                backup_note = format!(" (the previous version is in {})", display_path(&backup));
            }
            crate::state::write_file_atomic_preserving_mode(&target, updated.as_bytes(), false)
                .with_context(|| format!("could not write {}", path.display()))?;
            Ok(format!(
                "✓ Added taskvoice's MCP server to {}{backup_note}. Restart {} to load it.\n\n",
                display_path(path),
                agent.name
            ))
        }
    }
}

/// `mcp.json` → `mcp.json.taskvoice.bak`, next to it.
pub(super) fn backup_path(path: &Path) -> PathBuf {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(".taskvoice.bak");
    path.with_file_name(name)
}

/// Optional read-only tool allowlist for the Antigravity CLI (`settings.json`). Meeting tools
/// are left out so meeting summaries and transcripts still need approval.
pub(super) fn agy_allowlist(read_tools: &[&str]) -> String {
    let allow: Vec<String> = read_tools
        .iter()
        .map(|tool| format!("mcp(taskvoice/{tool})"))
        .collect();
    pretty(&json!({"permissions": {"allow": allow}}))
}

const AGENTS_MD_SNIPPET: &str = "\
- When the user mentions TODOs, deadlines, project progress, or past experimental results, call `taskvoice` MCP tools (`get_project_context`, `list_todos`, `search_findings`) before proposing work.
- Check `search_findings` before re-running experiments or ablations so past dead ends are not repeated.
- When finishing a tracked task or discovering a reusable dead end, offer to update Taskwarrior via `complete_todo` or `log_finding`.
- Prefer `taskvoice` project context over guessing open tasks from commit history.";

/// The command a session-start hook runs: the repository's brief, or nothing outside one.
const SESSION_BRIEF: &str =
    "taskvoice context --repo-only --limit 30 --findings-limit 10 2>/dev/null || true";

/// What else an agent can use, after the registration.
fn extras(agent: &Agent, read_tools: &[&str]) -> String {
    let mut out = String::new();
    match agent.target {
        InstallTarget::Claude => {
            let allow: Vec<String> = read_tools
                .iter()
                .map(|tool| format!("mcp__taskvoice__{tool}"))
                .collect();
            out.push_str(&format!(
                "\n# Optional: let Claude Code run taskvoice's read-only tools without asking.\n# Merge into ~/.claude/settings.json:\n{}\n",
                pretty(&json!({"permissions": {"allow": allow}}))
            ));
            out.push_str(&format!(
                "\n# Optional: start each session with the repository's open tasks and recent findings.\n# Merge into ~/.claude/settings.json:\n{}\n",
                pretty(&json!({"hooks": {"SessionStart": [{
                    "matcher": "startup|clear|compact",
                    "hooks": [{"type": "command", "command": SESSION_BRIEF, "timeout": 15}]
                }]}}))
            ));
            out.push_str(
                "\n# Or, instead of all of the above, install the taskvoice plugin for Claude Code (server,\n# session brief and a skill; taskvoice must be on your PATH):\nclaude plugin marketplace add NicolasSchuler/taskwarrior-asr\nclaude plugin install taskvoice@taskvoice\n",
            );
        }
        InstallTarget::Agy => {
            out.push_str(&format!(
                "\n# Optional: allow read-only calls without prompts in ~/.gemini/antigravity-cli/settings.json:\n{}\n",
                agy_allowlist(read_tools)
            ));
        }
        _ => {}
    }
    out.push_str(
        "\n# Optional: install the reusable agent skill (SKILL.md; add --to AGENT for an agent-specific folder):\ntaskvoice install skill --apply\n",
    );
    out.push_str(&format!(
        "\n# Optional: lines for your AGENTS.md (or CLAUDE.md, GEMINI.md):\n{AGENTS_MD_SNIPPET}\n"
    ));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The names `lib.rs` passes in.
    fn read_tools() -> Vec<&'static str> {
        crate::mcp::auto_approved_tool_names().collect()
    }
    use std::os::unix::fs::PermissionsExt;

    fn paths(root: &Path) -> IntegrationPaths {
        IntegrationPaths {
            home: Some(root.join("home")),
            app_config: Some(root.join("app")),
            xdg_config: Some(root.join("home/.config")),
            codex_home: None,
            copilot_home: None,
            kitty_conf: Some(root.join("home/.config/kitty/kitty.conf")),
        }
    }

    fn write(path: PathBuf, text: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    #[test]
    fn coding_agents_count_only_when_their_config_registers_taskvoice() {
        let tmp = tempfile::TempDir::new().unwrap();
        let p = paths(tmp.path());
        let home = p.home.clone().unwrap();
        let app = p.app_config.clone().unwrap();
        assert!(registered(&p).is_empty());

        // Claude Code, registered for one project only (its default local scope).
        write(
            home.join(".claude.json"),
            r#"{"numStartups": 3, "projects": {"/work/paper": {"mcpServers": {"taskvoice": {"command": "taskvoice", "args": ["mcp"]}}}}}"#,
        );
        // Codex, under another name but running taskvoice.
        write(
            home.join(".codex/config.toml"),
            "[mcp_servers.tasks]\ncommand = \"/opt/bin/taskvoice\"\nargs = [\"-p\", \"paper\", \"mcp\"]\n",
        );
        // Gemini CLI only mentions taskvoice in unrelated text: not a registration.
        write(
            home.join(".gemini/settings.json"),
            r#"{"mcpServers": {"other": {"command": "other-server", "args": ["taskvoice"]}}, "note": "taskvoice"}"#,
        );
        // VS Code's profile `mcp.json` keeps servers under `servers`, with comments.
        write(
            app.join("Code/User/mcp.json"),
            "// mine\n{\"servers\": {\"taskvoice\": {\"type\": \"stdio\", \"command\": \"taskvoice\", \"args\": [\"mcp\"],},},}",
        );
        // A file that does not parse counts as no registration.
        write(home.join(".cursor/mcp.json"), "{ not json");
        // Zed's settings, with comments.
        write(
            home.join(".config/zed/settings.json"),
            "{\n  // servers\n  \"context_servers\": {\"tv\": {\"command\": \"/x/taskvoice\"}}\n}",
        );

        assert_eq!(registered(&p), ["Claude Code", "Codex", "VS Code", "Zed"]);

        write(
            home.join(".gemini/config/mcp_config.json"),
            r#"{"mcpServers": {"taskvoice": {"command": "taskvoice", "args": ["mcp"]}}}"#,
        );
        let codex_home = tmp.path().join("codex");
        let moved = IntegrationPaths {
            codex_home: Some(codex_home.clone()),
            ..p.clone()
        };
        // `CODEX_HOME` moves Codex's config, so the one under the home folder no longer counts.
        assert_eq!(
            registered(&moved),
            ["Claude Code", "Antigravity", "VS Code", "Zed"]
        );
        write(
            codex_home.join("config.toml"),
            "[mcp_servers.taskvoice]\ncommand = \"taskvoice\"\nargs = [\"mcp\"]\n",
        );
        assert_eq!(
            registered(&moved),
            ["Claude Code", "Codex", "Antigravity", "VS Code", "Zed"]
        );
    }

    #[test]
    fn json_apply_adds_one_entry_keeps_the_file_and_can_be_repeated() {
        let tmp = tempfile::TempDir::new().unwrap();
        let p = paths(tmp.path());
        let exe = Path::new("/opt/tv/bin/taskvoice");
        let cursor = p.home.clone().unwrap().join(".cursor/mcp.json");
        let original =
            "{\n  // keep me\n  \"mcpServers\": {\n    \"other\": {\"command\": \"x\"}\n  }\n}\n";
        write(cursor.clone(), original);
        fs::set_permissions(&cursor, fs::Permissions::from_mode(0o640)).unwrap();

        let printed = install(InstallTarget::Cursor, false, &p, exe, &[]).unwrap();
        assert!(
            printed.contains("\"command\": \"/opt/tv/bin/taskvoice\""),
            "{printed}"
        );
        assert_eq!(
            fs::read_to_string(&cursor).unwrap(),
            original,
            "printing changes nothing"
        );

        let first = install(InstallTarget::Cursor, true, &p, exe, &[]).unwrap();
        assert!(first.contains("Added taskvoice's MCP server"), "{first}");
        let after = fs::read_to_string(&cursor).unwrap();
        assert!(after.starts_with("{\n  // keep me\n  \"mcpServers\": {\n    \"other\": {\"command\": \"x\"},\n    \"taskvoice\": {"), "{after}");
        let parsed = parse_jsonc(&after).unwrap();
        assert_eq!(
            parsed["mcpServers"]["taskvoice"],
            typed_stdio_entry("/opt/tv/bin/taskvoice")
        );
        assert_eq!(fs::read_to_string(backup_path(&cursor)).unwrap(), original);
        // Settings files can hold other servers' keys: the copy is private whatever the original is.
        assert_eq!(
            fs::metadata(backup_path(&cursor))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        assert_eq!(
            fs::metadata(&cursor).unwrap().permissions().mode() & 0o777,
            0o640
        );

        let second = install(InstallTarget::Cursor, true, &p, exe, &[]).unwrap();
        assert!(second.contains("already runs taskvoice"), "{second}");
        assert_eq!(fs::read_to_string(&cursor).unwrap(), after);

        // A different server under taskvoice's name is never replaced.
        let desktop = p
            .app_config
            .clone()
            .unwrap()
            .join("Claude/claude_desktop_config.json");
        let taken = r#"{"mcpServers": {"taskvoice": {"command": "/usr/bin/other"}}}"#;
        write(desktop.clone(), taken);
        let err = install(InstallTarget::ClaudeDesktop, true, &p, exe, &[]).unwrap_err();
        assert!(err.to_string().contains("different MCP server"), "{err}");
        assert_eq!(fs::read_to_string(&desktop).unwrap(), taken);

        // A file that is not JSON is left alone too.
        let broken = "{ \"mcpServers\": ";
        write(desktop.clone(), broken);
        assert!(install(InstallTarget::ClaudeDesktop, true, &p, exe, &[]).is_err());
        assert_eq!(fs::read_to_string(&desktop).unwrap(), broken);

        // A missing file is created with just the entry.
        let vscode = tmp.path().join("home/.copilot/mcp-config.json");
        install(InstallTarget::Vscode, true, &p, exe, &[]).unwrap();
        assert_eq!(
            parse_jsonc(&fs::read_to_string(&vscode).unwrap()).unwrap()["mcpServers"]["taskvoice"]
                ["tools"],
            json!(["*"])
        );
    }

    /// The Claude Code plugin in `plugins/taskvoice` runs the same server, brief and agent
    /// guidance that `install claude` prints.
    #[test]
    fn the_claude_code_plugin_matches_what_install_claude_prints() {
        let mcp: Value =
            serde_json::from_str(include_str!("../../plugins/taskvoice/.mcp.json")).unwrap();
        assert_eq!(mcp["mcpServers"]["taskvoice"], stdio_entry("taskvoice"));
        let hooks: Value =
            serde_json::from_str(include_str!("../../plugins/taskvoice/hooks/hooks.json")).unwrap();
        assert_eq!(
            hooks["hooks"]["SessionStart"][0]["hooks"][0]["command"],
            SESSION_BRIEF
        );
        let skill = include_str!("../../plugins/taskvoice/skills/taskvoice/SKILL.md");
        assert!(skill.starts_with("---\nname: taskvoice\ndescription: "));
        assert_eq!(
            skill,
            super::super::skill::SKILL_MD,
            "plugins/taskvoice/skills/taskvoice/SKILL.md must match skills/taskvoice/SKILL.md"
        );
        let manifest: Value = serde_json::from_str(include_str!(
            "../../plugins/taskvoice/.claude-plugin/plugin.json"
        ))
        .unwrap();
        let marketplace: Value =
            serde_json::from_str(include_str!("../../.claude-plugin/marketplace.json")).unwrap();
        assert_eq!(manifest["name"], "taskvoice");
        assert_eq!(marketplace["name"], "taskvoice");
        assert_eq!(marketplace["plugins"][0]["name"], manifest["name"]);
        assert_eq!(marketplace["plugins"][0]["source"], "./plugins/taskvoice");
    }

    #[test]
    fn claude_code_extras_come_from_the_tool_table() {
        let tmp = tempfile::TempDir::new().unwrap();
        let text = install(
            InstallTarget::Claude,
            false,
            &paths(tmp.path()),
            Path::new("/b/taskvoice"),
            &read_tools(),
        )
        .unwrap();
        assert!(
            text.contains("claude mcp add --scope user taskvoice -- /b/taskvoice mcp\n"),
            "{text}"
        );
        for tool in read_tools() {
            assert!(
                text.contains(&format!("\"mcp__taskvoice__{tool}\"")),
                "{text}"
            );
        }
        assert!(!text.contains("mcp__taskvoice__add_todo"), "{text}");
        assert!(text.contains(SESSION_BRIEF), "{text}");
        let agy = install(
            InstallTarget::Agy,
            false,
            &paths(tmp.path()),
            Path::new("/b/taskvoice"),
            &read_tools(),
        )
        .unwrap();
        assert!(
            agy.contains("agy mcp add taskvoice /b/taskvoice mcp\n"),
            "{agy}"
        );
        assert!(text.contains("taskvoice install skill --apply"), "{text}");
        assert!(agy.contains("taskvoice install skill --apply"), "{agy}");
        assert_eq!(AGENTS_MD_SNIPPET.lines().count(), 4);
    }
}
