//! `taskvoice try`: a tour of Review, the receipt and undo on practice tasks, with no server and
//! without the user's tasks, settings or data.
//!
//! [`run_try`] makes a private practice folder in the system's temporary directory: a Taskwarrior
//! store whose hooks point at an empty folder, a state folder and an empty config. It runs this
//! executable's hidden `_try-tour` there ([`run_tour`]) with `TASKRC`, `TASKDATA`,
//! `TASKVOICE_CONFIG` and `TASKVOICE_STATE_DIR` pointing into the folder and every other
//! `TASKVOICE_*` variable removed, so every `task` call and every file the tour writes stays inside
//! it. The tour puts fixed proposals into the normal Review: no model is asked. Whatever ends the
//! tour (Enter, Esc, Ctrl+C, a closed terminal, a crash), `try` deletes the folder once its tour
//! has exited; a folder left by a `try` that was itself killed is deleted by the next `try`.

use super::run_undo_flow;
use crate::application::commit::CaptureSource;
use crate::application::retry::{SavedReviewExtras, run_saved_items_flow};
use crate::application::{CaptureOutput, CaptureRequest, FlowOutcome};
use crate::cli::UndoArgs;
use crate::domain::{CommitOptions, ItemKind, StructuredItem};
use crate::process::{process_is_alive, send_stop_signal};
use crate::recovery::store::FailedItemsPayload;
use crate::shutdown::termination_requested;
use crate::taskwarrior::{TASK_BIN_ENV, TaskwarriorClient};
use crate::ui::input::read_prompt_line;
use crate::ui::{UiContext, style, wrap_for_stderr};
use anyhow::{Context as _, bail};
use chrono::{Days, Local};
use std::ffi::OsString;
use std::fs;
use std::io::{self, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus};
use std::time::{Duration, Instant};

/// Start of a practice folder's name in the temporary directory: `taskvoice-try-<pid>-<suffix>`.
const FOLDER_PREFIX: &str = "taskvoice-try-";
/// A file in every practice folder, so only folders `try` made are ever deleted.
const MARKER: &str = ".taskvoice-try";
/// How long the tour may take to end after a termination signal before it is killed.
const STOP_GRACE: Duration = Duration::from_secs(5);
/// How often `try` checks whether its tour has ended.
const POLL: Duration = Duration::from_millis(20);

/// The words the tour pretends were spoken.
const TRANSCRIPT: &str = "I fixed the tokenizer test. Tomorrow I need to email the co-authors \
     about the new deadline. Oh, and the learning-rate warm-up stops the loss spikes in the small \
     model.";

/// The tour ended other than with success. It already said why on the terminal, so `try` exits
/// with an error and prints nothing more ([`crate::ends_quietly`]).
#[derive(Debug, thiserror::Error)]
#[error("the tour of `taskvoice try` ended early ({0})")]
pub(crate) struct TourEnded(ExitStatus);

/// `taskvoice try`: run the tour in a new practice folder, then delete the folder.
pub(crate) async fn run_try(plain: bool) -> anyhow::Result<()> {
    let temp = std::env::temp_dir();
    remove_abandoned_folders(&temp);
    if !(io::stdin().is_terminal() && io::stderr().is_terminal()) {
        bail!("`taskvoice try` is an interactive tour, so it needs a terminal");
    }
    let tw = TaskwarriorClient::default();
    tw.version()?;
    let task_bin = tw
        .resolved_bin_path()
        .context("could not tell where the Taskwarrior binary is")?;
    let folder = PracticeFolder::create(&temp)?;
    let mut tour = tour_command(&folder, &task_bin, plain)?
        .spawn()
        .context("could not start the tour")?;
    let status = wait_for_tour(&mut tour).await;
    let removal = folder.remove();
    let status = status?;
    if let Err(err) = removal {
        eprintln!(
            "warning: could not delete the practice folder {} ({err}); it holds only practice tasks",
            folder.path.display()
        );
    }
    if status.success() {
        Ok(())
    } else {
        Err(TourEnded(status).into())
    }
}

/// The tour process: this executable's `_try-tour`, inside `folder`, with nothing of the user's
/// configuration in its environment.
fn tour_command(folder: &PracticeFolder, task_bin: &Path, plain: bool) -> io::Result<Command> {
    let mut cmd = Command::new(std::env::current_exe()?);
    cmd.arg("--no-notify");
    if plain {
        cmd.arg("--plain");
    }
    cmd.args(["_try-tour", "--dir"]).arg(&folder.path);
    let own_settings: Vec<OsString> = std::env::vars_os()
        .map(|(name, _)| name)
        .filter(|name| name.to_string_lossy().starts_with("TASKVOICE_"))
        .collect();
    for name in own_settings {
        cmd.env_remove(name);
    }
    cmd.current_dir(&folder.path)
        .env("TASKRC", folder.taskrc())
        .env("TASKDATA", folder.data())
        .env("TASKVOICE_CONFIG", folder.config())
        .env("TASKVOICE_STATE_DIR", folder.state())
        .env(TASK_BIN_ENV, task_bin);
    Ok(cmd)
}

/// Wait for the tour to exit. A termination signal for `try` is passed on to it, and a tour that
/// has not ended [`STOP_GRACE`] later is killed, so the folder is deleted in any case.
async fn wait_for_tour(tour: &mut Child) -> io::Result<ExitStatus> {
    let mut stop_sent: Option<Instant> = None;
    loop {
        if let Some(status) = tour.try_wait()? {
            return Ok(status);
        }
        match stop_sent {
            None if termination_requested() => {
                let _ = send_stop_signal(tour.id());
                stop_sent = Some(Instant::now());
            }
            Some(sent) if sent.elapsed() >= STOP_GRACE => {
                let _ = tour.kill();
                return tour.wait();
            }
            _ => {}
        }
        tokio::time::sleep(POLL).await;
    }
}

/// A practice folder in the temporary directory, readable only by the user.
struct PracticeFolder {
    path: PathBuf,
}

impl PracticeFolder {
    fn create(temp: &Path) -> anyhow::Result<Self> {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |since| since.subsec_nanos());
        let path = temp.join(format!("{FOLDER_PREFIX}{}-{nanos:08x}", std::process::id()));
        let mut builder = fs::DirBuilder::new();
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder
            .create(&path)
            .with_context(|| format!("could not create the practice folder {}", path.display()))?;
        let folder = Self { path };
        folder
            .fill()
            .with_context(|| {
                format!(
                    "could not set up the practice folder {}",
                    folder.path.display()
                )
            })
            .inspect_err(|_| {
                let _ = folder.remove();
            })?;
        Ok(folder)
    }

    /// Populate the already-created folder with its marker, an empty hook folder, the store,
    /// the state folder, the `taskrc` and the config.
    fn fill(&self) -> io::Result<()> {
        fs::write(self.path.join(MARKER), "")?;
        for dir in [self.hooks(), self.data(), self.state()] {
            fs::create_dir(dir)?;
        }
        fs::write(
            self.taskrc(),
            format!(
                "data.location={}\nhooks.location={}\n",
                self.data().display(),
                self.hooks().display()
            ),
        )?;
        fs::write(
            self.config(),
            "# taskvoice try: practice settings. No server is used.\n\
             [behavior]\nnotify = false\nrecord_metrics = false\nauto_detect_repo = false\n",
        )
    }

    fn remove(&self) -> io::Result<()> {
        match fs::remove_dir_all(&self.path) {
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
            other => other,
        }
    }

    fn taskrc(&self) -> PathBuf {
        self.path.join("taskrc")
    }
    fn data(&self) -> PathBuf {
        self.path.join("data")
    }
    fn hooks(&self) -> PathBuf {
        self.path.join("hooks")
    }
    fn state(&self) -> PathBuf {
        self.path.join("state")
    }
    fn config(&self) -> PathBuf {
        self.path.join("config.toml")
    }
}

/// Delete the practice folders in `temp` whose `try` no longer runs (it was killed before it
/// could): only folders of this user, with the marker, named after a process that has exited.
fn remove_abandoned_folders(temp: &Path) {
    use std::os::unix::fs::MetadataExt;
    let Ok(entries) = fs::read_dir(temp) else {
        return;
    };
    // SAFETY: geteuid has no preconditions and cannot fail.
    let me = unsafe { libc::geteuid() };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(pid) = name
            .to_str()
            .and_then(|name| name.strip_prefix(FOLDER_PREFIX))
            .and_then(|rest| rest.split_once('-'))
            .and_then(|(pid, _)| pid.parse::<u32>().ok())
        else {
            continue;
        };
        let path = entry.path();
        let ours = fs::symlink_metadata(&path).is_ok_and(|meta| meta.is_dir() && meta.uid() == me)
            && path.join(MARKER).is_file();
        if ours && !process_is_alive(pid) {
            let _ = fs::remove_dir_all(&path);
        }
    }
}

/// The hidden `_try-tour`, inside the practice folder `dir` that `try` made: seed two practice
/// tasks, open Review on fixed proposals, then offer to undo what was saved.
pub(crate) fn run_tour(
    request: CaptureRequest<'_>,
    output: CaptureOutput,
    dir: &Path,
) -> anyhow::Result<()> {
    ensure_inside_practice_folder(dir, request.state_dir)?;
    let ui = output.ui;
    say_hello(dir, ui);
    TaskwarriorClient::default()
        .commit_batch_with_source(
            &practice_tasks(),
            &CommitOptions::default(),
            request.state_dir,
            Some("try"),
        )
        .context("could not create the practice tasks")?;
    say(&format!(
        "Suppose you have two tasks, “{}” and “{}”, and just said the words below. Review shows what taskvoice proposes: Enter saves it all to the practice tasks, and the keys at the bottom skip or edit an item first.",
        style::bold(ui.color, PRACTICE_TASKS[0]),
        style::bold(ui.color, PRACTICE_TASKS[1]),
    ));
    eprintln!();
    let saved = FailedItemsPayload {
        items: proposals(),
        transcript: Some(TRANSCRIPT.to_string()),
    };
    let outcome = run_saved_items_flow(
        request,
        output,
        saved,
        CaptureSource::Voice,
        SavedReviewExtras::default(),
    )?;
    if outcome == FlowOutcome::Committed && !termination_requested() {
        if ask_to_undo(ui)? {
            run_undo_flow(request, output, &UndoArgs::default())?;
        } else if !termination_requested() {
            say(&style::muted(
                ui.color,
                "Kept. Outside the tour, `taskvoice undo` takes back the newest change.",
            ));
        }
    }
    if !termination_requested() {
        say_goodbye(ui);
    }
    Ok(())
}

/// Refuse to run anywhere but in a practice folder `try` made, with the environment it set up:
/// run by hand, the tour would add practice tasks to the user's own list.
fn ensure_inside_practice_folder(dir: &Path, state_dir: &Path) -> anyhow::Result<()> {
    let folder = PracticeFolder {
        path: dir.to_path_buf(),
    };
    let points_into = |var: &str, path: PathBuf| std::env::var_os(var) == Some(path.into());
    let inside = dir.join(MARKER).is_file()
        && points_into("TASKRC", folder.taskrc())
        && points_into("TASKDATA", folder.data())
        && state_dir == folder.state();
    if !inside {
        bail!("`_try-tour` runs inside `taskvoice try` only; run `taskvoice try`");
    }
    Ok(())
}

/// Print `text` indented by two, broken between words on a terminal.
fn say(text: &str) {
    eprintln!("  {}", wrap_for_stderr(text, 2));
}

fn say_hello(dir: &Path, ui: UiContext) {
    eprintln!(
        "{} {}",
        style::cyan(ui.color, "◆"),
        style::bold(ui.color, "taskvoice try · a short tour"),
    );
    say("Your own tasks and settings stay untouched, and nothing is sent anywhere.");
    say(&style::muted(
        ui.color,
        "The practice tasks are kept in a folder that is deleted when the tour ends:",
    ));
    eprintln!("  {}\n", style::muted(ui.color, &dir.display().to_string()));
}

/// Ask whether to undo the change just saved. Enter or yes agrees; the end of input or a closed
/// terminal declines.
fn ask_to_undo(ui: UiContext) -> io::Result<bool> {
    eprintln!();
    say("Every change taskvoice makes can be undone.");
    let mut err = io::stderr().lock();
    write!(
        err,
        "  {} [Y/n] ",
        style::bold(ui.color, "Undo this one now?")
    )?;
    err.flush()?;
    drop(err);
    let answer = read_prompt_line()?;
    if answer.is_empty() {
        eprintln!();
        return Ok(false);
    }
    Ok(matches!(
        answer.trim().to_ascii_lowercase().as_str(),
        "" | "y" | "yes"
    ))
}

/// Where to go from here: what works at once, then what needs servers.
fn say_goodbye(ui: UiContext) {
    eprintln!(
        "\n{} {}",
        style::cyan(ui.color, "◆"),
        wrap_for_stderr("That was the tour; the practice tasks are deleted now.", 2),
    );
    say(&format!(
        "To speak or type tasks in your own words, connect your servers with {}. These work on your own tasks right away, without any server:",
        style::cyan(ui.color, "`taskvoice init`"),
    ));
    for command in ["taskvoice add \"Email the co-authors\"", "taskvoice today"] {
        eprintln!("    {}", style::cyan(ui.color, command));
    }
}

/// The titles of the tasks the tour starts with; the proposals finish the first one.
const PRACTICE_TASKS: [&str; 2] = ["Fix the tokenizer test", "Write the related-work section"];

fn practice_tasks() -> Vec<StructuredItem> {
    PRACTICE_TASKS
        .into_iter()
        .map(|description| item(ItemKind::Todo, description))
        .collect()
}

/// What a model might propose for [`TRANSCRIPT`]: finish the first practice task, a new task due
/// tomorrow and a finding.
fn proposals() -> Vec<StructuredItem> {
    let tomorrow = Local::now()
        .date_naive()
        .checked_add_days(Days::new(1))
        .map(|day| day.format("%Y-%m-%d").to_string());
    vec![
        StructuredItem {
            target: Some("1".to_string()),
            ..item(ItemKind::Complete, "")
        },
        StructuredItem {
            due: tomorrow,
            ..item(
                ItemKind::Todo,
                "Email the co-authors about the new deadline",
            )
        },
        item(
            ItemKind::Finding,
            "Learning-rate warm-up stops the loss spikes in the small model",
        ),
    ]
}

fn item(kind: ItemKind, description: &str) -> StructuredItem {
    StructuredItem {
        kind,
        description: description.to_string(),
        target: None,
        project: None,
        due: None,
        wait: None,
        priority: None,
        tags: Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Only this user's marked practice folders of processes that have exited are deleted.
    #[test]
    fn abandoned_practice_folders_are_deleted_and_nothing_else() {
        let temp = tempfile::TempDir::new().unwrap();
        let mut exited = Command::new("true").spawn().unwrap();
        exited.wait().unwrap();
        let dead = exited.id();
        let alive = std::process::id();
        let make = |name: String, marker: bool| {
            let path = temp.path().join(name);
            fs::create_dir(&path).unwrap();
            if marker {
                fs::write(path.join(MARKER), "").unwrap();
            }
            path
        };
        let abandoned = make(format!("{FOLDER_PREFIX}{dead}-1"), true);
        let running = make(format!("{FOLDER_PREFIX}{alive}-1"), true);
        let unmarked = make(format!("{FOLDER_PREFIX}{dead}-2"), false);
        let other = make(format!("other-{dead}-1"), true);
        remove_abandoned_folders(temp.path());
        assert!(!abandoned.exists());
        for kept in [running, unmarked, other] {
            assert!(kept.exists(), "{}", kept.display());
        }
    }

    /// The folder gets its store with hooks in an empty folder, state and config, and is gone
    /// after `remove`.
    #[test]
    fn a_practice_folder_holds_its_own_store_and_is_removed_whole() {
        let temp = tempfile::TempDir::new().unwrap();
        let folder = PracticeFolder::create(temp.path()).unwrap();
        let taskrc = fs::read_to_string(folder.taskrc()).unwrap();
        assert!(taskrc.contains(&format!("hooks.location={}", folder.hooks().display())));
        assert!(fs::read_dir(folder.hooks()).unwrap().next().is_none());
        assert!(folder.state().is_dir() && folder.config().is_file());
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&folder.path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o700);
        }
        folder.remove().unwrap();
        assert!(!folder.path.exists());
        folder.remove().unwrap();
    }

    /// The tour gets the practice store, state and config, none of the user's `TASKVOICE_*`
    /// settings (keys and server addresses included), and runs inside the practice folder.
    #[test]
    fn the_tour_runs_on_the_practice_folder_without_the_users_settings() {
        let temp = tempfile::TempDir::new().unwrap();
        let folder = PracticeFolder::create(temp.path()).unwrap();
        let cmd = tour_command(&folder, Path::new("/usr/bin/task"), true).unwrap();
        let envs: std::collections::HashMap<_, _> = cmd.get_envs().collect();
        let set = |name: &str| envs.get(std::ffi::OsStr::new(name)).copied().flatten();
        assert_eq!(set("TASKRC"), Some(folder.taskrc().as_os_str()));
        assert_eq!(set("TASKDATA"), Some(folder.data().as_os_str()));
        assert_eq!(set("TASKVOICE_CONFIG"), Some(folder.config().as_os_str()));
        assert_eq!(set("TASKVOICE_STATE_DIR"), Some(folder.state().as_os_str()));
        assert_eq!(
            set(TASK_BIN_ENV),
            Some(std::ffi::OsStr::new("/usr/bin/task"))
        );
        let kept = ["TASKVOICE_CONFIG", "TASKVOICE_STATE_DIR", TASK_BIN_ENV];
        for (name, _) in std::env::vars_os() {
            let name_text = name.to_string_lossy();
            if name_text.starts_with("TASKVOICE_") && !kept.contains(&name_text.as_ref()) {
                assert_eq!(envs.get(name.as_os_str()), Some(&None), "{name_text}");
            }
        }
        assert_eq!(cmd.get_current_dir(), Some(folder.path.as_path()));
        let args: Vec<_> = cmd.get_args().collect();
        assert_eq!(args[..3], ["--no-notify", "--plain", "_try-tour"]);
        folder.remove().unwrap();
    }

    /// The hidden tour refuses a folder `try` did not set up.
    #[test]
    fn the_tour_refuses_to_run_outside_a_practice_folder() {
        let temp = tempfile::TempDir::new().unwrap();
        let err =
            ensure_inside_practice_folder(temp.path(), &temp.path().join("state")).unwrap_err();
        assert!(err.to_string().contains("run `taskvoice try`"), "{err}");
    }
}
