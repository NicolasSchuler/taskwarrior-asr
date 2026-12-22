//! Transcription by a local command (`asr.command`) instead of a server: the audio is written to
//! a private temporary file, the command runs without a shell with `{file}` replaced by that
//! file's path, and what it prints on standard output is the transcript.
//!
//! The command runs as the leader of its own process group. When it runs past the deadline,
//! prints more than [`MAX_TRANSCRIPT_BYTES`], or the transcription is cancelled, the whole group
//! is killed, so programs it started end too. Its standard error is discarded, and errors name
//! only the program's file name and a fixed reason, so neither its messages nor the transcript
//! reach `worker.log` or `perf.jsonl`.

use std::fs;
use std::io;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use tokio::io::AsyncReadExt;
use tokio::process::Command;

use super::AsrError;
use crate::config::{
    ASR_COMMAND_FILE as FILE_PLACEHOLDER, asr_command_problem,
    command_program_name as program_label,
};
use crate::process::ProcessGroupGuard;

/// The most a command may print: far more than any transcript of a capture or meeting chunk.
pub(super) const MAX_TRANSCRIPT_BYTES: u64 = 1024 * 1024;

/// Run `argv` on `audio` (named like `filename`) and return the trimmed transcript.
pub(super) async fn transcribe(
    argv: &[String],
    audio: &[u8],
    filename: &str,
    deadline: Duration,
) -> Result<String, AsrError> {
    let fail = |problem: String| AsrError::Command {
        program: program_label(argv),
        problem,
    };
    if let Some(problem) = asr_command_problem(argv) {
        return Err(fail(problem.into()));
    }
    let Some((program, args)) = argv.split_first() else {
        return Err(fail("needs a program first".into()));
    };
    let workdir =
        PrivateDir::create().map_err(|_| fail("could not get a temporary file".into()))?;
    let path = workdir.0.join(format!("audio.{}", extension(filename)));
    fs::write(&path, audio).map_err(|_| fail("could not get a temporary file".into()))?;
    let path_text = path.to_string_lossy();

    let mut command = Command::new(program);
    command
        .args(
            args.iter()
                .map(|arg| arg.replace(FILE_PLACEHOLDER, &path_text)),
        )
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .process_group(0)
        .kill_on_drop(true);
    let mut child = command.spawn().map_err(|err| {
        fail(match err.kind() {
            io::ErrorKind::NotFound => "was not found".into(),
            io::ErrorKind::PermissionDenied => "is not executable".into(),
            _ => "could not be started".into(),
        })
    })?;
    // Declared after `child`, so it is dropped first: the group dies before the leader is reaped.
    let mut group = ProcessGroupGuard::new(child.id());
    let stdout = child.stdout.take();

    let run = async {
        let read = async {
            let mut out = Vec::new();
            if let Some(stdout) = stdout {
                stdout
                    .take(MAX_TRANSCRIPT_BYTES + 1)
                    .read_to_end(&mut out)
                    .await
                    .map_err(|_| "could not be read".to_string())?;
            }
            if out.len() as u64 > MAX_TRANSCRIPT_BYTES {
                return Err(format!(
                    "printed more than {} MiB",
                    MAX_TRANSCRIPT_BYTES / (1024 * 1024)
                ));
            }
            Ok(out)
        };
        let wait = async {
            child
                .wait()
                .await
                .map_err(|_| "could not be waited for".to_string())
        };
        tokio::try_join!(read, wait)
    };
    let outcome = match tokio::time::timeout(deadline, run).await {
        Ok(finished) => finished,
        Err(_) => Err(format!(
            "did not finish within {}s",
            deadline.as_secs_f64().ceil()
        )),
    };
    let (out, status) = match outcome {
        Ok(done) => {
            group.disarm();
            done
        }
        Err(problem) => {
            // End the group, then reap the leader so no zombie is left behind. (A cancelled
            // transcription cannot wait: its guard kills the group and Tokio reaps the leader.)
            drop(group);
            let _ = child.wait().await;
            return Err(fail(problem));
        }
    };

    if !status.success() {
        return Err(fail(match status.code() {
            Some(code) => format!("exited with status {code}"),
            None => "was ended by a signal".into(),
        }));
    }
    let text =
        String::from_utf8(out).map_err(|_| fail("printed something other than text".into()))?;
    let transcript = text.trim();
    if transcript.is_empty() {
        Err(AsrError::EmptyTranscript)
    } else {
        Ok(transcript.to_owned())
    }
}

/// The audio file's extension, letters and digits only, `wav` otherwise.
fn extension(filename: &str) -> &str {
    Path::new(filename)
        .extension()
        .and_then(|ext| ext.to_str())
        .filter(|ext| !ext.is_empty() && ext.len() <= 8)
        .filter(|ext| ext.chars().all(|c| c.is_ascii_alphanumeric()))
        .unwrap_or("wav")
}

/// A directory only the user can open, removed with everything in it when dropped.
struct PrivateDir(PathBuf);

impl PrivateDir {
    fn create() -> io::Result<Self> {
        let path = std::env::temp_dir().join(format!("taskvoice-asr-{}", uuid::Uuid::new_v4()));
        fs::DirBuilder::new().mode(0o700).create(&path)?;
        Ok(Self(path))
    }
}

impl Drop for PrivateDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::time::Instant;

    /// An executable shell script in `dir` with `body`.
    fn script(dir: &Path, body: &str) -> String {
        let path = dir.join("fake-asr");
        fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        path.to_string_lossy().into_owned()
    }

    fn argv(program: String, args: &[&str]) -> Vec<String> {
        std::iter::once(program)
            .chain(args.iter().map(|arg| (*arg).to_string()))
            .collect()
    }

    /// The PIDs a script wrote to `pids`, one per line.
    fn pids(dir: &Path) -> Vec<u32> {
        fs::read_to_string(dir.join("pids"))
            .unwrap_or_default()
            .lines()
            .filter_map(|line| line.trim().parse().ok())
            .collect()
    }

    /// Whether `pid` has ended: gone, or a zombie waiting for its parent to collect it.
    fn has_ended(pid: u32) -> bool {
        let out = std::process::Command::new("ps")
            .args(["-o", "stat=", "-p", &pid.to_string()])
            .output()
            .unwrap();
        let stat = String::from_utf8_lossy(&out.stdout);
        stat.trim().is_empty() || stat.trim_start().starts_with('Z')
    }

    fn wait_until_gone(pids: &[u32]) -> bool {
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(5) {
            if pids.iter().all(|pid| has_ended(*pid)) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        false
    }

    #[tokio::test]
    async fn the_command_reads_a_private_copy_and_its_output_is_the_transcript() {
        let dir = tempfile::TempDir::new().unwrap();
        let seen = dir.path().join("seen");
        let program = script(
            dir.path(),
            &format!(
                "echo \"$1\" > '{0}.path'; ls -ld \"$(dirname \"$1\")\" > '{0}.mode'; cat \"$1\" > '{0}.audio'; echo ' Benchmark RoPE '; echo noise >&2",
                seen.display()
            ),
        );
        let text = transcribe(
            &argv(program, &["{file}"]),
            b"RIFF-audio",
            "memo.wav",
            Duration::from_secs(10),
        )
        .await
        .unwrap();
        assert_eq!(text, "Benchmark RoPE");
        assert_eq!(
            fs::read(seen.with_extension("audio")).unwrap(),
            b"RIFF-audio"
        );
        let used = fs::read_to_string(seen.with_extension("path")).unwrap();
        assert!(used.trim().ends_with("/audio.wav"), "{used}");
        assert!(
            fs::read_to_string(seen.with_extension("mode"))
                .unwrap()
                .starts_with("drwx------"),
        );
        assert!(!Path::new(used.trim()).exists(), "the copy was left behind");
    }

    #[tokio::test]
    async fn a_command_past_its_deadline_is_ended_with_the_programs_it_started() {
        let dir = tempfile::TempDir::new().unwrap();
        let program = script(
            dir.path(),
            &format!(
                "sleep 300 & echo $! >> '{0}'; echo $$ >> '{0}'; echo partial; sleep 300",
                dir.path().join("pids").display()
            ),
        );
        // On a busy machine the script may not have started its child before a short deadline;
        // then try again with a longer one.
        for secs in [1, 4, 16] {
            let started = Instant::now();
            let err = transcribe(
                &argv(program.clone(), &["{file}"]),
                b"RIFF",
                "audio.wav",
                Duration::from_secs(secs),
            )
            .await
            .unwrap_err();
            assert!(started.elapsed() < Duration::from_secs(secs + 60));
            assert_eq!(
                err.to_string(),
                format!("speech-to-text command `fake-asr` did not finish within {secs}s")
            );
            let pids = pids(dir.path());
            assert!(wait_until_gone(&pids), "{pids:?} still running");
            if pids.len() >= 2 {
                return;
            }
        }
        panic!("the script never started its child");
    }

    #[tokio::test]
    async fn a_cancelled_transcription_ends_the_command_and_its_children() {
        let dir = tempfile::TempDir::new().unwrap();
        let program = script(
            dir.path(),
            &format!(
                "sleep 300 & echo $! >> '{0}'; echo $$ >> '{0}'; sleep 300",
                dir.path().join("pids").display()
            ),
        );
        let argv = argv(program, &["{file}"]);
        let running = transcribe(&argv, b"RIFF", "audio.wav", Duration::from_secs(120));
        let both_started = async {
            while pids(dir.path()).len() < 2 {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        };
        // Dropping the future is what a cancelled capture does.
        tokio::select! {
            ended = running => panic!("ended on its own: {ended:?}"),
            () = both_started => {}
        }
        let pids = pids(dir.path());
        assert!(wait_until_gone(&pids), "{pids:?} still running");
    }

    #[tokio::test]
    async fn failures_name_the_program_and_a_reason_but_never_what_it_printed() {
        let dir = tempfile::TempDir::new().unwrap();
        let cases = [
            (
                "echo 'secret transcript'; echo 'secret error' >&2; exit 3",
                "exited with status 3",
            ),
            (
                "head -c 2000000 /dev/zero | tr '\\0' 'a'",
                "printed more than 1 MiB",
            ),
            ("printf '\\377\\376'", "printed something other than text"),
        ];
        for (body, problem) in cases {
            let program = script(dir.path(), body);
            let err = transcribe(
                &argv(program, &["{file}"]),
                b"RIFF",
                "audio.wav",
                Duration::from_secs(20),
            )
            .await
            .unwrap_err();
            assert_eq!(
                err.to_string(),
                format!("speech-to-text command `fake-asr` {problem}")
            );
        }
        let silent = script(dir.path(), "echo '   '");
        assert!(matches!(
            transcribe(
                &argv(silent, &["{file}"]),
                b"RIFF",
                "a.wav",
                Duration::from_secs(20)
            )
            .await,
            Err(AsrError::EmptyTranscript)
        ));
        let missing = argv(
            dir.path().join("absent").to_string_lossy().into_owned(),
            &["{file}"],
        );
        let err = transcribe(&missing, b"RIFF", "a.wav", Duration::from_secs(5))
            .await
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "speech-to-text command `absent` was not found"
        );
        let no_file = argv("/bin/echo".into(), &["hello"]);
        let err = transcribe(&no_file, b"RIFF", "a.wav", Duration::from_secs(5))
            .await
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "speech-to-text command `echo` needs an argument {file}, which becomes the audio file's path"
        );
    }

    #[test]
    fn the_copy_keeps_a_plain_extension_only() {
        assert_eq!(extension("memo.mp3"), "mp3");
        assert_eq!(extension("chunk-0001.wav"), "wav");
        assert_eq!(extension("odd.w;av"), "wav");
        assert_eq!(extension("none"), "wav");
    }
}
