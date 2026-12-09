//! Helpers for the FFmpeg child processes Videnoa drives over pipes: a
//! bounded stderr capture for error messages, a deadline for `wait`, and a
//! deadline-bounded run with concurrent stdin/stdout/stderr.

use std::borrow::Cow;
use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Component, Path};
use std::process::{Child, ChildStderr, Command, ExitStatus, Stdio};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

/// Bytes of a child's most recent stderr lines kept for error messages.
pub(crate) const STDERR_TAIL_BYTES: usize = 4096;

/// Applied to every child Videnoa starts (see `runtime::command_for`).
///
/// - Unix: the child gets its own process group, so a terminal's Ctrl-C
///   (sent to the whole foreground group) reaches only Videnoa. Videnoa then
///   cancels the job and stops its children in order, instead of FFmpeg
///   being killed mid-write next to the user's output.
/// - Windows: before the first child starts, this process joins a job
///   object that kills its members when Videnoa exits, however it exits;
///   children inherit it, so FFmpeg never outlives Videnoa. Each child is
///   also started with `CREATE_NO_WINDOW` so the GUI-subsystem desktop build
///   does not open a console window for child processes.
pub(crate) fn configure_child(command: &mut Command) {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;

        static JOINED: std::sync::OnceLock<()> = std::sync::OnceLock::new();
        JOINED.get_or_init(|| {
            if let Err(error) = kill_children_with_this_process() {
                tracing::warn!(%error, "Child processes are not tied to Videnoa's lifetime and may outlive it");
            }
        });
        command.creation_flags(CREATE_NO_WINDOW);
    }
}

/// Puts this process in a job object that kills every member when its last
/// handle closes, which happens when this process exits. Processes started
/// afterwards inherit the job.
#[cfg(windows)]
fn kill_children_with_this_process() -> std::io::Result<()> {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
        SetInformationJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
        JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    };
    use windows_sys::Win32::System::Threading::GetCurrentProcess;

    // SAFETY: plain Win32 calls with valid arguments; the job handle is
    // checked before use and closed on every failure path.
    unsafe {
        let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
        if job.is_null() {
            return Err(std::io::Error::last_os_error());
        }
        let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        let configured = SetInformationJobObject(
            job,
            JobObjectExtendedLimitInformation,
            std::ptr::from_ref(&limits).cast(),
            std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        ) != 0;
        if !configured || AssignProcessToJobObject(job, GetCurrentProcess()) == 0 {
            let error = std::io::Error::last_os_error();
            CloseHandle(job);
            return Err(error);
        }
        // The handle stays open on purpose: it closes when the process exits,
        // and that is what ends the job's other members.
    }
    Ok(())
}

/// `path` as a positional argument for FFmpeg, FFprobe or MKVToolNix. A
/// relative path whose first component starts with `-` would be read as an
/// option, and mkvmerge reads `@file` as an options file and `+file` or
/// `=file` as append or no-split markers, so such paths get a `./` prefix.
pub(crate) fn positional_path(path: &Path) -> Cow<'_, Path> {
    let looks_like_an_option = match path.components().next() {
        Some(Component::Normal(first)) => first.to_string_lossy().starts_with(['-', '@', '+', '=']),
        _ => false,
    };
    if looks_like_an_option {
        Cow::Owned(Path::new(".").join(path))
    } else {
        Cow::Borrowed(path)
    }
}

/// Drains a child's stderr on a background thread so the child never blocks
/// on a full pipe, forwards each line to `log`, and keeps the last
/// [`STDERR_TAIL_BYTES`] of lines so a failure can quote FFmpeg's own message.
pub(crate) struct StderrTail {
    handle: Option<JoinHandle<String>>,
}

impl StderrTail {
    pub(crate) fn spawn(stderr: ChildStderr, log: impl Fn(&str) + Send + 'static) -> Self {
        let handle = thread::spawn(move || {
            let mut tail: VecDeque<String> = VecDeque::new();
            let mut tail_bytes = 0_usize;
            for line in BufReader::new(stderr).lines() {
                let line = match line {
                    Ok(line) => line,
                    Err(error) => {
                        log(&format!("read error: {error}"));
                        break;
                    }
                };
                if line.is_empty() {
                    continue;
                }
                log(&line);
                // Count the newline that joins lines back together.
                tail_bytes += line.len() + 1;
                tail.push_back(line);
                while tail_bytes > STDERR_TAIL_BYTES && tail.len() > 1 {
                    tail_bytes -= tail.pop_front().map_or(0, |dropped| dropped.len() + 1);
                }
            }
            tail.into_iter().collect::<Vec<_>>().join("\n")
        });
        Self {
            handle: Some(handle),
        }
    }

    /// A tail with no reader, for tests whose child has no stderr pipe.
    #[cfg(test)]
    pub(crate) fn none() -> Self {
        Self { handle: None }
    }

    /// Waits for the child's stderr to close (the child has exited or closed
    /// it) and returns the retained tail. Empty once already joined.
    pub(crate) fn join(&mut self) -> String {
        self.handle
            .take()
            .and_then(|handle| handle.join().ok())
            .unwrap_or_default()
    }
}

/// `tail` formatted for appending to an error message.
pub(crate) fn describe_stderr(tail: &str) -> String {
    let tail = tail.trim();
    if tail.is_empty() {
        "(no stderr output)".to_string()
    } else {
        format!("stderr: {tail}")
    }
}

/// Waits for `child` to exit. When `timeout` elapses first, the child is
/// killed and reaped and `Ok(None)` is returned.
pub(crate) fn wait_or_kill(
    child: &mut Child,
    timeout: Duration,
) -> std::io::Result<Option<ExitStatus>> {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(Some(status));
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Ok(None);
        }
        thread::sleep(Duration::from_millis(20));
    }
}

/// Waits for `child` to exit, polling `stop`. When `stop` returns true
/// first, the child is killed and reaped and `Ok(None)` is returned.
pub(crate) fn wait_unless(
    child: &mut Child,
    stop: &dyn Fn() -> bool,
) -> std::io::Result<Option<ExitStatus>> {
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(Some(status));
        }
        if stop() {
            let _ = child.kill();
            let _ = child.wait();
            return Ok(None);
        }
        thread::sleep(Duration::from_millis(20));
    }
}

/// Reads `pipe` to its end on a background thread.
pub(crate) fn read_to_end_on_thread(
    mut pipe: impl Read + Send + 'static,
) -> JoinHandle<std::io::Result<Vec<u8>>> {
    thread::spawn(move || {
        let mut bytes = Vec::new();
        pipe.read_to_end(&mut bytes).map(|_| bytes)
    })
}

/// Result of [`output_with_timeout`].
pub(crate) struct TimedOutput {
    /// `None` when the deadline passed and the child was killed.
    pub(crate) status: Option<ExitStatus>,
    pub(crate) stdout: Vec<u8>,
    /// The last [`STDERR_TAIL_BYTES`] of stderr lines.
    pub(crate) stderr: String,
    /// Set when stdin could not be written completely (usually because the
    /// child exited early; its stderr then says why).
    pub(crate) stdin_error: Option<std::io::Error>,
    timeout: Duration,
}

impl TimedOutput {
    /// Fails unless the child exited successfully and took all of stdin.
    /// `what` names the process in the error.
    pub(crate) fn check(&self, what: &str) -> anyhow::Result<()> {
        let stderr = describe_stderr(&self.stderr);
        match self.status {
            None => anyhow::bail!(
                "{what} timed out after {}s and was killed; {stderr}",
                self.timeout.as_secs_f64()
            ),
            Some(status) if !status.success() => {
                anyhow::bail!("{what} exited with {status}; {stderr}")
            }
            Some(_) => match &self.stdin_error {
                Some(error) => anyhow::bail!("failed to write {what} input: {error}; {stderr}"),
                None => Ok(()),
            },
        }
    }
}

/// Runs `command` to completion within `timeout`, killing it on expiry.
///
/// `stdin` (if any) is written from its own thread while stdout and stderr
/// are drained concurrently, so a child that writes a lot before reading its
/// input cannot deadlock the pipes. stdout is kept in full and stderr as a
/// bounded tail.
pub(crate) fn output_with_timeout(
    command: &mut Command,
    stdin: Option<Vec<u8>>,
    timeout: Duration,
) -> std::io::Result<TimedOutput> {
    let mut child = command
        .stdin(if stdin.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;

    let writer = match (stdin, child.stdin.take()) {
        (Some(data), Some(mut pipe)) => Some(thread::spawn(move || {
            // Dropping the pipe afterwards signals EOF.
            pipe.write_all(&data)
        })),
        _ => None,
    };
    let mut stdout_pipe = child.stdout.take().expect("stdout is piped");
    let reader = thread::spawn(move || {
        let mut stdout = Vec::new();
        stdout_pipe.read_to_end(&mut stdout).map(|_| stdout)
    });
    let mut stderr = StderrTail::spawn(child.stderr.take().expect("stderr is piped"), |line| {
        tracing::debug!(target: "ffmpeg_subprocess_stderr", "{line}");
    });

    let status = wait_or_kill(&mut child, timeout)?;
    // The child has exited (or was killed), so every pipe is closed or
    // broken and the helper threads finish.
    let stdin_error = writer
        .and_then(|writer| writer.join().ok())
        .and_then(Result::err);
    let stdout = reader
        .join()
        .unwrap_or_else(|_| Ok(Vec::new()))
        .unwrap_or_default();
    Ok(TimedOutput {
        status,
        stdout,
        stderr: stderr.join(),
        stdin_error,
        timeout,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn positional_paths_never_look_like_options() {
        for (path, expected) in [
            ("-x.mkv", "./-x.mkv"),
            ("@opts.json", "./@opts.json"),
            ("+part.mkv", "./+part.mkv"),
            ("=part.mkv", "./=part.mkv"),
            ("-out/.x.videnoa-direct.mkv", "./-out/.x.videnoa-direct.mkv"),
            ("episode.mkv", "episode.mkv"),
            ("dir/-x.mkv", "dir/-x.mkv"),
            ("./-x.mkv", "./-x.mkv"),
            ("/videos/@x.mkv", "/videos/@x.mkv"),
        ] {
            assert_eq!(
                positional_path(Path::new(path)),
                Path::new(expected),
                "{path}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn children_run_in_their_own_process_group() {
        let mut command = Command::new("sleep");
        command.arg("5");
        configure_child(&mut command);
        let mut child = command.spawn().unwrap();
        let pid = child.id() as libc::pid_t;
        // SAFETY: getpgid only reads process attributes.
        let (child_group, own_group) = unsafe { (libc::getpgid(pid), libc::getpgid(0)) };
        child.kill().unwrap();
        child.wait().unwrap();
        assert_eq!(child_group, pid);
        assert_ne!(child_group, own_group);
    }
    use std::sync::{Arc, Mutex};

    #[cfg(unix)]
    fn spawn_sh(script: &str) -> Child {
        Command::new("sh")
            .args(["-c", script])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap()
    }

    #[test]
    #[cfg(unix)]
    fn stderr_tail_logs_every_line_and_keeps_the_last_bytes() {
        // 300 lines of 20 bytes exceed the 4 KiB tail; only the newest survive.
        let mut child = spawn_sh(
            "i=0; while [ $i -lt 300 ]; do printf 'line-%014d\\n' $i >&2; i=$((i+1)); done",
        );
        let logged = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&logged);
        let mut tail = StderrTail::spawn(child.stderr.take().unwrap(), move |line| {
            sink.lock().unwrap().push(line.to_string());
        });
        child.wait().unwrap();

        let tail = tail.join();
        assert_eq!(logged.lock().unwrap().len(), 300);
        assert!(tail.len() <= STDERR_TAIL_BYTES, "{}", tail.len());
        assert!(tail.ends_with("line-00000000000299"), "{tail}");
        assert!(!tail.contains("line-00000000000000"), "{tail}");
        assert_eq!(describe_stderr(&tail), format!("stderr: {tail}"));
        assert_eq!(describe_stderr(" \n"), "(no stderr output)");
    }

    #[test]
    #[cfg(unix)]
    fn wait_or_kill_returns_the_status_of_a_finished_child() {
        let mut child = spawn_sh("exit 3");
        let status = wait_or_kill(&mut child, Duration::from_secs(5))
            .unwrap()
            .expect("child should exit before the deadline");
        assert_eq!(status.code(), Some(3));
    }

    #[test]
    #[cfg(unix)]
    fn wait_or_kill_kills_a_child_that_outlives_the_deadline() {
        let mut child = spawn_sh("sleep 30");
        let start = Instant::now();
        let status = wait_or_kill(&mut child, Duration::from_millis(100)).unwrap();
        assert!(status.is_none());
        assert!(start.elapsed() < Duration::from_secs(5));
        // The child was reaped: a second wait reports the kill, not a hang.
        assert!(!child.wait().unwrap().success());
    }

    #[cfg(unix)]
    fn sh(script: &str) -> Command {
        let mut command = Command::new("sh");
        command.args(["-c", script]);
        command
    }

    #[test]
    #[cfg(unix)]
    fn output_with_timeout_feeds_stdin_and_collects_stdout_and_stderr() {
        let output = output_with_timeout(
            &mut sh("printf 'note\\n' >&2; tr a-z A-Z"),
            Some(b"pixels".to_vec()),
            Duration::from_secs(10),
        )
        .unwrap();
        assert!(output.status.unwrap().success());
        assert_eq!(output.stdout, b"PIXELS");
        assert_eq!(output.stderr, "note");
        assert!(output.stdin_error.is_none());
        output.check("tr").unwrap();
    }

    #[test]
    #[cfg(unix)]
    fn output_with_timeout_reads_stderr_while_writing_stdin() {
        // The child fills its stderr pipe (64 KiB on Linux) before it reads
        // stdin; writing all of stdin before draining stderr would deadlock.
        let script = "i=0; while [ $i -lt 4000 ]; do \
                      printf 'warning line %06d padding padding\\n' $i >&2; i=$((i+1)); done; \
                      exec cat > /dev/null";
        let output = output_with_timeout(
            &mut sh(script),
            Some(vec![7_u8; 4 * 1024 * 1024]),
            Duration::from_secs(30),
        )
        .unwrap();
        assert!(output.status.unwrap().success());
        assert!(output.stdin_error.is_none());
        assert!(output
            .stderr
            .ends_with("warning line 003999 padding padding"));
    }

    #[test]
    #[cfg(unix)]
    fn output_with_timeout_kills_a_hung_child() {
        let start = Instant::now();
        let output = output_with_timeout(
            &mut sh("printf 'waiting for GPU\\n' >&2; exec sleep 30"),
            Some(vec![0_u8; 16]),
            Duration::from_millis(200),
        )
        .unwrap();
        assert!(start.elapsed() < Duration::from_secs(10));
        assert!(output.status.is_none());
        let message = output.check("preview decoder").unwrap_err().to_string();
        assert!(message.contains("preview decoder"), "{message}");
        assert!(message.contains("timed out after 0.2s"), "{message}");
        assert!(message.contains("waiting for GPU"), "{message}");
    }

    #[test]
    #[cfg(unix)]
    fn output_with_timeout_reports_failures_with_stderr() {
        let output = output_with_timeout(
            &mut sh("printf 'Invalid data found\\n' >&2; exit 4"),
            None,
            Duration::from_secs(10),
        )
        .unwrap();
        let message = output.check("ffprobe").unwrap_err().to_string();
        assert!(
            message.contains("ffprobe exited with exit status: 4"),
            "{message}"
        );
        assert!(message.contains("Invalid data found"), "{message}");
    }
}
