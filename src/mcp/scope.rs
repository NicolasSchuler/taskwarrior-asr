//! Which project a tool call works in, and why. A call's own `cwd` or `project` wins; without
//! them the client's project folder (`CLAUDE_PROJECT_DIR`, then MCP roots) comes before the
//! directory the server started in and the last repository taskvoice ran in. `--lock-project`
//! confines all of it.

use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use super::McpServer;
use crate::config::Config;
use crate::context::{ContextSource, ResolvedContext, detect_git_metadata, resolve_context_using};
use crate::domain::sanitize_project;
use crate::taskwarrior::project_matches_scope;

/// Where the project of a call came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ScopeSource {
    CwdArgument,
    ProjectArgument,
    LockedProject,
    StartupProject,
    ClientProjectDir,
    ClientRoot,
    StartDirectory,
    LastRepository,
    AllProjects,
}

impl ScopeSource {
    fn code(self) -> &'static str {
        match self {
            Self::CwdArgument => "cwd_argument",
            Self::ProjectArgument => "project_argument",
            Self::LockedProject => "locked_project",
            Self::StartupProject => "startup_project",
            Self::ClientProjectDir => "client_project_dir",
            Self::ClientRoot => "client_root",
            Self::StartDirectory => "start_directory",
            Self::LastRepository => "last_repository",
            Self::AllProjects => "all_projects",
        }
    }

    fn reason(self) -> &'static str {
        match self {
            Self::CwdArgument => "the call's `cwd`",
            Self::ProjectArgument => "the call's `project`",
            Self::LockedProject => "the server is locked to this project (--lock-project)",
            Self::StartupProject => "the project given with -p when the server started",
            Self::ClientProjectDir => "the client's project folder (CLAUDE_PROJECT_DIR)",
            Self::ClientRoot => "the client's first workspace root (MCP roots)",
            Self::StartDirectory => "the directory the server started in",
            Self::LastRepository => {
                "the last repository taskvoice ran in, because no cwd was passed and the server did not start in a repository"
            }
            Self::AllProjects => "`all_projects` was requested",
        }
    }
}

/// A resolved call scope: the repository context plus why it was chosen.
pub(super) struct Scope {
    pub ctx: ResolvedContext,
    pub source: ScopeSource,
    pub directory: Option<PathBuf>,
}

impl Scope {
    /// The `scope` object of a result. `all_projects` reports an intentional global read.
    pub fn describe(&self, all_projects: bool) -> Value {
        let source = if all_projects {
            ScopeSource::AllProjects
        } else {
            self.source
        };
        let project = if all_projects {
            None
        } else {
            self.ctx.project.as_deref()
        };
        let mut reason = source.reason().to_string();
        if project.is_none() && !all_projects {
            reason.push_str("; no project there, so tasks of every project are visible");
        }
        let directory = self
            .directory
            .as_ref()
            .or(self.ctx.repo_root.as_ref())
            .map(|d| d.display().to_string());
        json!({
            "project": project,
            "source": source.code(),
            "reason": reason,
            "directory": directory,
        })
    }
}

/// The `project` argument of a call.
#[derive(Clone, Copy)]
pub(super) enum ProjectArg<'a> {
    /// Not given.
    Omitted,
    /// `""` on a create tool: save without a project.
    Global,
    Named(&'a str),
}

impl<'a> ProjectArg<'a> {
    /// Read-tool form: an empty string counts as omitted.
    pub fn from_filter(project: Option<&'a str>) -> Self {
        match project.map(str::trim) {
            None | Some("") => Self::Omitted,
            Some(name) => Self::Named(name),
        }
    }

    /// Create-tool form: an empty string means "no project".
    pub fn from_create(project: Option<&'a str>) -> Self {
        match project.map(str::trim) {
            None => Self::Omitted,
            Some("") => Self::Global,
            Some(name) => Self::Named(name),
        }
    }
}

impl McpServer {
    /// Resolve the scope of a call. Only omitted `cwd` and `project` permit the client folder,
    /// start directory and last-repository fallbacks; an invalid directory or project is an
    /// error, never a silent switch to everything.
    pub(super) fn resolve_scope(
        &self,
        cwd: Option<&str>,
        project: ProjectArg<'_>,
    ) -> Result<Scope, String> {
        if let ProjectArg::Named(name) = project
            && sanitize_project(name).is_none()
        {
            return Err("Invalid Taskwarrior project name".into());
        }
        let cwd = cwd.map(existing_dir).transpose()?;
        if let Some(lock) = self.options.lock_project.as_deref() {
            return self.locked_scope(lock, cwd, project);
        }
        if matches!(project, ProjectArg::Global) {
            // An explicit `project: ""` creates a global item: take no project, finding_tag,
            // default tags, or repo settings from any repository or `last_repo`.
            let mut global_cfg = self.config.clone();
            global_cfg.behavior.auto_detect_repo = false;
            let (dir, _) = self.client_or_start_dir();
            let ctx = self.context(&global_cfg, cwd.unwrap_or(&dir), None, false);
            return Ok(Scope {
                ctx,
                source: ScopeSource::ProjectArgument,
                directory: None,
            });
        }
        let named = match project {
            ProjectArg::Named(name) => Some(name),
            _ => None,
        };

        if let Some(dir) = cwd {
            let ctx = self.context(&self.config, dir, named, false);
            let source = if named.is_some() {
                ScopeSource::ProjectArgument
            } else {
                ScopeSource::CwdArgument
            };
            return Ok(Scope {
                ctx,
                source,
                directory: Some(dir.to_path_buf()),
            });
        }

        let (dir, dir_source) = self.client_or_start_dir();
        if !matches!(project, ProjectArg::Omitted) {
            // An explicit project (or explicit "no project") never falls back to `last_repo`.
            let ctx = self.context(&self.config, &dir, named, false);
            return Ok(Scope {
                ctx,
                source: ScopeSource::ProjectArgument,
                directory: None,
            });
        }
        if let Some(startup) = self.default_project.as_deref() {
            let ctx = self.context(&self.config, &dir, Some(startup), false);
            return Ok(Scope {
                ctx,
                source: ScopeSource::StartupProject,
                directory: None,
            });
        }
        let ctx = self.context(&self.config, &dir, None, true);
        let source = if ctx.source == ContextSource::LastRepo {
            ScopeSource::LastRepository
        } else {
            dir_source
        };
        let directory = (source != ScopeSource::LastRepository).then_some(dir);
        Ok(Scope {
            ctx,
            source,
            directory,
        })
    }

    /// Every call on a server started with `--lock-project`. A directory (the call's `cwd`, or
    /// the client or start folder) lends its repository settings only when that repository's
    /// own project is inside the lock: another repository's tags, Git reference, finding tag
    /// and Markdown mirror must not leak in, even when the call names a project inside the
    /// lock. An explicit `cwd` elsewhere is refused; an implicit folder elsewhere is ignored.
    /// `last_repo` is never read.
    fn locked_scope(
        &self,
        lock: &str,
        cwd: Option<&Path>,
        project: ProjectArg<'_>,
    ) -> Result<Scope, String> {
        let (named, source) = match project {
            ProjectArg::Named(name) if project_matches_scope(Some(name), lock) => {
                (Some(name), ScopeSource::ProjectArgument)
            }
            ProjectArg::Named(_) | ProjectArg::Global => {
                return Err(locked_out(lock, "the `project` argument"));
            }
            ProjectArg::Omitted if cwd.is_some() => (None, ScopeSource::CwdArgument),
            // `with_options` keeps a startup `-p` inside the lock.
            ProjectArg::Omitted => match self.default_project.as_deref() {
                Some(startup) => (Some(startup), ScopeSource::StartupProject),
                None => (None, ScopeSource::LockedProject),
            },
        };
        let dir = match cwd {
            Some(dir) => dir.to_path_buf(),
            None => self.client_or_start_dir().0,
        };
        let ctx = self.context(&self.config, &dir, named, false);
        let inside = ctx.repo_root.is_some()
            && project_matches_scope(ctx.repo_default_project.as_deref(), lock);
        if inside {
            // Without a named project the repository's own (inside the lock) applies.
            return Ok(Scope {
                ctx,
                source,
                directory: Some(dir),
            });
        }
        if cwd.is_some() {
            return Err(locked_out(lock, "the `cwd` directory"));
        }
        let mut no_repo = self.config.clone();
        no_repo.behavior.auto_detect_repo = false;
        let ctx = self.context(&no_repo, &dir, Some(named.unwrap_or(lock)), false);
        Ok(Scope {
            ctx,
            source,
            directory: None,
        })
    }

    /// The context of `dir`, with Git metadata remembered between calls. Never
    /// records `last_repo`: only captures do.
    fn context(
        &self,
        config: &Config,
        dir: &Path,
        project: Option<&str>,
        last_repo_fallback: bool,
    ) -> ResolvedContext {
        resolve_context_using(
            |d| self.git.metadata(d, detect_git_metadata),
            config,
            dir,
            &self.state_dir,
            project,
            last_repo_fallback,
            false,
        )
    }

    /// The client's project folder, then its first root, then the start directory.
    fn client_or_start_dir(&self) -> (PathBuf, ScopeSource) {
        if let Some(dir) = self
            .options
            .client_project_dir
            .as_ref()
            .filter(|d| d.is_dir())
        {
            return (dir.clone(), ScopeSource::ClientProjectDir);
        }
        if let Some(root) = self.session().roots.iter().find(|r| r.is_dir()) {
            return (root.clone(), ScopeSource::ClientRoot);
        }
        (self.default_cwd.clone(), ScopeSource::StartDirectory)
    }

    /// Refuse a flag that would reach past `--lock-project`.
    pub(super) fn refuse_when_locked(&self, requested: bool, flag: &str) -> Result<(), String> {
        match self.options.lock_project.as_deref() {
            Some(lock) if requested => Err(locked_out(lock, &format!("`{flag}: true`"))),
            _ => Ok(()),
        }
    }

    /// Refuse moving a task to a project outside `--lock-project` (`""` removes the project).
    pub(super) fn check_destination(&self, project: Option<&str>) -> Result<(), String> {
        match (self.options.lock_project.as_deref(), project) {
            (Some(lock), Some(dest)) if !project_matches_scope(Some(dest.trim()), lock) => {
                Err(locked_out(lock, "the new `project`"))
            }
            _ => Ok(()),
        }
    }
}

/// The call's `cwd`, which must be an existing directory.
fn existing_dir(cwd: &str) -> Result<&Path, String> {
    let dir = Path::new(cwd);
    if dir.is_dir() {
        Ok(dir)
    } else {
        Err("Field `cwd` must name an existing directory".into())
    }
}

fn locked_out(lock: &str, what: &str) -> String {
    format!(
        "Refused: this server is locked to project `{lock}` (taskvoice mcp --lock-project), and {what} points outside it."
    )
}
