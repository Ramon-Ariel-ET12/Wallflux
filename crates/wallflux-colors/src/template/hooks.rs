//! Running template hooks (`sh -c`) with a hard timeout.
//!
//! A hook is a user command with a side effect (reload a bar, restart a
//! compositor), not part of producing the theme: a failing or wedged hook is
//! reported and never blocks the remaining templates.

use std::io::Read;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

/// A hook that runs longer than this is killed with its whole process group.
pub const HOOK_TIMEOUT: Duration = Duration::from_secs(10);

/// Run `command` through `sh -c` in `cwd`, killing it after [`HOOK_TIMEOUT`].
pub fn run(command: &str, cwd: Option<&Path>) -> Result<(), String> {
    run_timeout(command, cwd, HOOK_TIMEOUT)
}

/// [`run`] with an explicit timeout (tests use short ones).
pub fn run_timeout(command: &str, cwd: Option<&Path>, timeout: Duration) -> Result<(), String> {
    let mut cmd = Command::new("sh");
    cmd.arg("-c")
        .arg(command)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(dir) = cwd.filter(|d| d.is_dir()) {
        cmd.current_dir(dir);
    }
    // Own process group: killing on timeout must take the whole tree, not just
    // `sh` (a `cmd &` grandchild used to survive).
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut cmd, 0);
    let mut child = cmd.spawn().map_err(|e| format!("cannot run sh -c: {e}"))?;
    // Drain both pipes on their own threads: a hook writing more than a pipe
    // buffer would otherwise block until the timeout, which looks like a hang.
    let stdout = child.stdout.take().map(drain);
    let stderr = child.stderr.take().map(drain);
    let deadline = Instant::now() + timeout;
    let mut pause = Duration::from_millis(1);
    let timed_out = loop {
        match child.try_wait() {
            Ok(Some(_)) => break false,
            Ok(None) if Instant::now() >= deadline => {
                kill_group(&mut child);
                break true;
            }
            Ok(None) => {
                std::thread::sleep(pause);
                // Short commands must not pay 20 ms per poll; long ones must
                // not spin.
                pause = (pause * 2).min(Duration::from_millis(20));
            }
            Err(e) => {
                kill_group(&mut child);
                return Err(format!("cannot wait for sh -c: {e}"));
            }
        }
    };
    let status = child.wait().ok();
    let out = stdout
        .map(|h| h.join().unwrap_or_default())
        .unwrap_or_default();
    let err = stderr
        .map(|h| h.join().unwrap_or_default())
        .unwrap_or_default();
    let err = String::from_utf8_lossy(&err).trim().to_string();
    let _ = out;
    if timed_out {
        return Err(format!("timed out after {}s: {command}", timeout.as_secs()));
    }
    match status {
        Some(status) if status.success() => Ok(()),
        Some(status) => Err(if err.is_empty() {
            format!("exit {status}")
        } else {
            format!("exit {status}: {err}")
        }),
        None => Err(format!("cannot read the exit status: {err}")),
    }
}

/// Read a child pipe to EOF on its own thread.
fn drain<R: Read + Send + 'static>(mut pipe: R) -> std::thread::JoinHandle<Vec<u8>> {
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = pipe.read_to_end(&mut buf);
        buf
    })
}

/// Kill a timed-out child's whole process group, then reap it.
fn kill_group(child: &mut Child) {
    #[cfg(unix)]
    {
        // The group id is the child's pid (see `process_group(0)` above).
        unsafe {
            libc::kill(-(child.id() as i32), libc::SIGKILL);
        }
    }
    let _ = child.kill();
    let _ = child.wait();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_quick_hook_returns_promptly() {
        let started = Instant::now();
        assert!(run_timeout("true", None, Duration::from_secs(5)).is_ok());
        assert!(
            started.elapsed() < Duration::from_millis(150),
            "a trivial hook took {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn a_failing_hook_reports_its_status_and_stderr() {
        let err = run_timeout("echo boom >&2; exit 3", None, Duration::from_secs(5)).unwrap_err();
        assert!(err.contains("exit"), "{err}");
        assert!(err.contains("boom"), "{err}");
    }

    /// A hook may write more than a pipe buffer without looking like a timeout,
    /// and a timed-out hook takes its whole process group with it.
    #[test]
    fn output_is_drained_and_the_group_is_killed_on_timeout() {
        assert!(run_timeout(
            "head -c 200000 /dev/zero | tr '\\0' x",
            None,
            Duration::from_secs(10)
        )
        .is_ok());

        let started = Instant::now();
        let err = run_timeout(
            "sleep 30 & echo started; wait",
            None,
            Duration::from_millis(300),
        )
        .unwrap_err();
        assert!(err.contains("timed out"), "{err}");
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "timeout was not enforced"
        );
    }

    #[test]
    fn hooks_run_in_the_given_directory() {
        let dir = std::env::temp_dir().join(format!("wf-hook-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        run("touch marker", Some(&dir)).unwrap();
        assert!(dir.join("marker").is_file());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
