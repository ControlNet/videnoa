//! Helpers for the FFmpeg child processes Videnoa drives over pipes: starting
//! media tools so they cannot outlive Videnoa, a bounded stderr capture for
//! error messages, a deadline for `wait`, and a deadline-bounded run with
//! concurrent stdin/stdout/stderr.

use std::borrow::Cow;
use std::collections::{BTreeSet, VecDeque};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Component, Path};
use std::process::{
    Child, ChildStderr, ChildStdin, ChildStdout, Command, ExitStatus, Output, Stdio,
};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

/// Bytes of a child's most recent stderr lines kept for error messages.
pub(crate) const STDERR_TAIL_BYTES: usize = 4096;

/// Applied to every child Videnoa starts (see `runtime::command_for`).
///
/// - Unix: the child gets its own process group, so a terminal's Ctrl-C
///   (sent to the whole foreground group) reaches only Videnoa. Videnoa then
///   cancels the job and stops its children in order, instead of FFmpeg
///   being killed mid-write next to the user's output. Unix has no job
///   object, so media tools are started with [`spawn_child`], which ties
///   them to Videnoa's lifetime as far as Unix allows.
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

/// PIDs of the children started by [`spawn_child`] that have not been reaped.
/// A PID is removed under this lock while its process is still unreaped (at
/// most a zombie), so no PID in the set can belong to a different process.
static ACTIVE_CHILDREN: Mutex<BTreeSet<u32>> = Mutex::new(BTreeSet::new());

fn active_children() -> MutexGuard<'static, BTreeSet<u32>> {
    ACTIVE_CHILDREN
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
}

/// Kills every child started by [`spawn_child`] that is still running,
/// together with anything it started in its process group. Called when
/// Videnoa exits without its jobs having stopped, so FFmpeg or mkvmerge do not
/// keep running (and writing) after the worker is gone.
///
/// A no-op on Windows, where the job object set up by [`configure_child`]
/// already kills children when Videnoa exits.
pub fn kill_active_children() {
    #[cfg(unix)]
    for &pid in active_children().iter() {
        // SAFETY: kill only sends a signal. Each PID in the set is an
        // unreaped child that leads its own process group (see
        // `configure_child`), and the lock keeps it from being reaped while
        // the signal is sent, so the group cannot have been reused.
        unsafe {
            libc::kill(-(pid as libc::pid_t), libc::SIGKILL);
        }
    }
}

/// A running child process. Unlike [`Child`], reaping it (with `wait` or a
/// `try_wait` that sees the exit) also removes it from the set that
/// [`kill_active_children`] reads, without a window in which its PID could be
/// reused by another process.
pub(crate) struct TrackedChild {
    child: Child,
    /// Whether the PID is in the set and not yet reaped. Once reaped, the PID
    /// may belong to another process, so it is never used again.
    tracked: bool,
    pub(crate) stdin: Option<ChildStdin>,
    pub(crate) stdout: Option<ChildStdout>,
    pub(crate) stderr: Option<ChildStderr>,
}

impl TrackedChild {
    /// Wraps `child`, which [`kill_active_children`] does not know about.
    fn wrap(mut child: Child) -> Self {
        Self {
            stdin: child.stdin.take(),
            stdout: child.stdout.take(),
            stderr: child.stderr.take(),
            child,
            tracked: false,
        }
    }

    #[cfg(all(test, unix))]
    pub(crate) fn id(&self) -> u32 {
        self.child.id()
    }

    /// Sends SIGKILL (Unix) or terminates the process (Windows). The child
    /// still has to be reaped with `wait` or `try_wait`.
    pub(crate) fn kill(&mut self) -> std::io::Result<()> {
        self.child.kill()
    }

    pub(crate) fn try_wait(&mut self) -> std::io::Result<Option<ExitStatus>> {
        if !self.tracked {
            return self.child.try_wait();
        }
        // Reap and unregister under one lock, so `kill_active_children`
        // never signals a PID that was reaped and then reused.
        let mut active = active_children();
        let status = self.child.try_wait()?;
        if status.is_some() {
            active.remove(&self.child.id());
            self.tracked = false;
        }
        Ok(status)
    }

    /// Closes stdin (as [`Child::wait`] does) and waits for the child to exit.
    pub(crate) fn wait(&mut self) -> std::io::Result<ExitStatus> {
        drop(self.stdin.take());
        if !self.tracked {
            // Not registered, or already reaped: `Child` has the status.
            return self.child.wait();
        }
        // Block without the lock until the child has exited but is not yet
        // reaped, so `kill_active_children` can still reach it meanwhile.
        wait_for_exit(&mut self.child)?;
        let mut active = active_children();
        let status = self.child.wait();
        active.remove(&self.child.id());
        self.tracked = false;
        status
    }
}

impl Drop for TrackedChild {
    /// Reaps (and unregisters) the child, killing it first if it still runs,
    /// so no owner that gave up on it (an error path, a failed reader thread)
    /// leaves it running or as a zombie.
    fn drop(&mut self) {
        if !self.tracked {
            // `Child` remembers a status it reaped and then never touches the
            // PID again, so this only stops a child that was never reaped.
            if let Ok(None) = self.child.try_wait() {
                let _ = self.child.kill();
                let _ = self.child.wait();
            }
            return;
        }
        if let Ok(None) = self.try_wait() {
            self.kill_group();
            let _ = self.wait();
        }
    }
}

impl TrackedChild {
    /// Sends SIGKILL to the unreaped child's process group, which it leads
    /// (see `configure_child`), so whatever it started stops too.
    #[cfg(unix)]
    fn kill_group(&mut self) {
        // Holding the lock keeps the child from being reaped meanwhile, as
        // in `kill_active_children`.
        let _active = active_children();
        // SAFETY: kill only sends a signal. The child is unreaped, so its
        // PID and process group cannot belong to another process.
        unsafe {
            libc::kill(-(self.child.id() as libc::pid_t), libc::SIGKILL);
        }
    }

    #[cfg(not(unix))]
    fn kill_group(&mut self) {
        let _ = self.child.kill();
    }
}

/// Blocks until `child` has exited, leaving it unreaped where the platform
/// allows it, so the following [`Child::wait`] returns at once.
#[cfg(unix)]
fn wait_for_exit(child: &mut Child) -> std::io::Result<()> {
    loop {
        // SAFETY: an all-zero siginfo_t is a valid value for waitid to fill.
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        // SAFETY: `info` is a valid, writable siginfo_t. WNOWAIT leaves the
        // child unreaped, so its PID stays reserved until `Child::wait`.
        let result = unsafe {
            libc::waitid(
                libc::P_PID,
                child.id() as libc::id_t,
                &mut info,
                libc::WEXITED | libc::WNOWAIT,
            )
        };
        if result == 0 {
            return Ok(());
        }
        let error = std::io::Error::last_os_error();
        match error.raw_os_error() {
            Some(libc::EINTR) => continue,
            // Already reaped by an earlier wait: `Child::wait` has its status.
            Some(libc::ECHILD) => return Ok(()),
            _ => return Err(error),
        }
    }
}

/// Children are never tracked on Windows (see [`spawn_registered`]); a
/// plain wait would do if they were, since nothing signals PIDs there.
#[cfg(windows)]
fn wait_for_exit(child: &mut Child) -> std::io::Result<()> {
    child.wait().map(drop)
}

/// Starts a media tool (FFmpeg, FFprobe, mkvmerge, mkvpropedit) so it does
/// not outlive Videnoa:
///
/// - It is registered for [`kill_active_children`] before anyone can reap it.
/// - On Linux it also gets SIGKILL when Videnoa dies, even from SIGKILL or a
///   crash (see the `spawner` module).
/// - On Windows the job object from [`configure_child`] covers both.
pub(crate) fn spawn_child(mut command: Command) -> std::io::Result<TrackedChild> {
    // `kill_active_children` signals the child's process group.
    configure_child(&mut command);
    #[cfg(target_os = "linux")]
    {
        spawner::run(move || spawn_registered(command))?
    }
    #[cfg(not(target_os = "linux"))]
    {
        spawn_registered(command)
    }
}

fn spawn_registered(mut command: Command) -> std::io::Result<TrackedChild> {
    #[cfg(target_os = "linux")]
    spawner::die_with_this_process(&mut command);
    // Spawning under the lock means `kill_active_children` either runs
    // before the child exists or sees it.
    let mut active = active_children();
    let mut child = TrackedChild::wrap(command.spawn()?);
    // Windows needs no set: its job object already kills children.
    if cfg!(unix) {
        active.insert(child.child.id());
        child.tracked = true;
    }
    Ok(child)
}

/// [`spawn_child`] for a child driven by Tokio. It is not registered for
/// [`kill_active_children`]: Tokio reaps it internally at moments that cannot
/// be coordinated with the registry. It is killed when the returned child is
/// dropped (also when the runtime shuts down) and, on Linux, when Videnoa dies.
pub(crate) async fn spawn_async_child(
    mut command: Command,
) -> std::io::Result<tokio::process::Child> {
    configure_child(&mut command);
    #[cfg(target_os = "linux")]
    {
        let handle = tokio::runtime::Handle::current();
        let (reply, spawned) = tokio::sync::oneshot::channel();
        spawner::submit(Box::new(move || {
            // The caller gave up while the job was queued: start nothing.
            if reply.is_closed() {
                return;
            }
            spawner::die_with_this_process(&mut command);
            // Tokio registers the child with the runtime's process driver.
            let _runtime = handle.enter();
            // If the caller is gone, dropping the child here kills it.
            let _ = reply.send(killed_on_drop(command).spawn());
        }))?;
        spawned
            .await
            .map_err(|_| std::io::Error::other("the child spawner failed"))?
    }
    #[cfg(not(target_os = "linux"))]
    killed_on_drop(command).spawn()
}

fn killed_on_drop(command: Command) -> tokio::process::Command {
    let mut command = tokio::process::Command::from(command);
    command.kill_on_drop(true);
    command
}

/// Linux binds a child to its parent with `PR_SET_PDEATHSIG`, but the signal
/// fires when the *thread* that forked the child exits, not the process. A
/// Tokio worker or a job thread that retires would kill the FFmpeg it
/// started. So media tools are forked from one dedicated thread that lives
/// as long as the process does.
#[cfg(target_os = "linux")]
mod spawner {
    use std::os::unix::process::CommandExt;
    use std::process::Command;
    use std::sync::{mpsc, Mutex, PoisonError};

    type Job = Box<dyn FnOnce() + Send>;

    /// Hands `job` to the spawner thread, starting it first if needed.
    pub(super) fn submit(job: Job) -> std::io::Result<()> {
        static JOBS: Mutex<Option<mpsc::Sender<Job>>> = Mutex::new(None);
        sender(&JOBS, start)?
            .send(job)
            .map_err(|_| std::io::Error::other("the child spawner thread has stopped"))
    }

    /// The sender in `slot`, starting the thread with `start` when there is
    /// none yet. A failed start is not kept, so the next call tries again.
    fn sender(
        slot: &Mutex<Option<mpsc::Sender<Job>>>,
        start: impl FnOnce() -> std::io::Result<mpsc::Sender<Job>>,
    ) -> std::io::Result<mpsc::Sender<Job>> {
        let mut slot = slot.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(sender) = slot.as_ref() {
            return Ok(sender.clone());
        }
        let sender = start()?;
        *slot = Some(sender.clone());
        Ok(sender)
    }

    fn start() -> std::io::Result<mpsc::Sender<Job>> {
        let (sender, receiver) = mpsc::channel::<Job>();
        // The thread never exits: `JOBS` keeps a sender alive, so the loop
        // never ends.
        std::thread::Builder::new()
            .name("videnoa-child-spawner".into())
            .spawn(move || {
                for job in receiver {
                    // A panicking job must not end the thread: its exit
                    // would kill every child it started.
                    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(job));
                }
            })?;
        Ok(sender)
    }

    /// Runs `job` on the spawner thread and returns its result.
    pub(super) fn run<T: Send + 'static>(
        job: impl FnOnce() -> T + Send + 'static,
    ) -> std::io::Result<T> {
        let (reply, result) = mpsc::sync_channel(1);
        submit(Box::new(move || {
            let _ = reply.send(job());
        }))?;
        result
            .recv()
            .map_err(|_| std::io::Error::other("the child spawner failed"))
    }

    /// Makes the child get SIGKILL when the thread spawning it exits. Only
    /// call this on the spawner thread, which never exits before the process.
    pub(super) fn die_with_this_process(command: &mut Command) {
        // SAFETY: getpid has no preconditions.
        let parent = unsafe { libc::getpid() };
        // SAFETY: the hook runs in the forked child before exec and only
        // calls prctl, getppid and _exit, which are async-signal-safe; it
        // neither allocates nor takes locks.
        unsafe {
            command.pre_exec(move || {
                // prctl is variadic and reads four unsigned longs after the
                // option, so pass all of them at that width.
                if libc::prctl(
                    libc::PR_SET_PDEATHSIG,
                    libc::SIGKILL as libc::c_ulong,
                    0 as libc::c_ulong,
                    0 as libc::c_ulong,
                    0 as libc::c_ulong,
                ) != 0
                {
                    return Err(std::io::Error::last_os_error());
                }
                // Videnoa died between fork and prctl, so the signal will
                // never come: exit now instead of running orphaned.
                if libc::getppid() != parent {
                    libc::_exit(1);
                }
                Ok(())
            });
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn a_failed_start_is_retried_by_the_next_call() {
            let slot = Mutex::new(None);
            let error = sender(&slot, || Err(std::io::Error::other("no threads left")))
                .expect_err("the start failed");
            assert_eq!(error.to_string(), "no threads left");
            assert!(slot.lock().unwrap().is_none());

            let (started, jobs) = mpsc::channel::<Job>();
            sender(&slot, || Ok(started)).expect("the second start succeeds");
            // A running spawner is reused, not started again.
            sender(&slot, || panic!("started twice"))
                .unwrap()
                .send(Box::new(|| {}))
                .unwrap();
            assert!(jobs.try_recv().is_ok());
        }
    }
}

/// [`Command::output`] for a media tool started with [`spawn_child`]: stdin
/// is null and stdout and stderr are captured in full.
pub(crate) fn child_output(mut command: Command) -> std::io::Result<Output> {
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = spawn_child(command)?;
    // On an error the child is dropped, which kills and reaps it.
    let stdout = read_to_end_on_thread(child.stdout.take().expect("stdout is piped"))?;
    let stderr = read_to_end_on_thread(child.stderr.take().expect("stderr is piped"))?;
    let status = child.wait()?;
    let read = |reader: JoinHandle<std::io::Result<Vec<u8>>>| {
        reader
            .join()
            .map_err(|_| std::io::Error::other("pipe reader panicked"))?
    };
    Ok(Output {
        status,
        stdout: read(stdout)?,
        stderr: read(stderr)?,
    })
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
    /// Starts the reader. Fails, instead of panicking, when the thread cannot
    /// be started.
    pub(crate) fn spawn(
        stderr: ChildStderr,
        log: impl Fn(&str) + Send + 'static,
    ) -> std::io::Result<Self> {
        let handle = thread::Builder::new()
            .name("videnoa-stderr-tail".into())
            .spawn(move || {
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
            })?;
        Ok(Self {
            handle: Some(handle),
        })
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
    child: &mut TrackedChild,
    timeout: Duration,
) -> std::io::Result<Option<ExitStatus>> {
    let deadline = Instant::now() + timeout;
    wait_unless(child, &|| Instant::now() >= deadline)
}

/// Waits for `child` to exit, polling `stop`. When `stop` returns true
/// first, the child is killed and reaped and `Ok(None)` is returned.
pub(crate) fn wait_unless(
    child: &mut TrackedChild,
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

/// Reads `pipe` to its end on a background thread. Fails, instead of
/// panicking, when the thread cannot be started.
pub(crate) fn read_to_end_on_thread(
    mut pipe: impl Read + Send + 'static,
) -> std::io::Result<JoinHandle<std::io::Result<Vec<u8>>>> {
    thread::Builder::new()
        .name("videnoa-pipe-reader".into())
        .spawn(move || {
            let mut bytes = Vec::new();
            pipe.read_to_end(&mut bytes).map(|_| bytes)
        })
}

/// Result of [`child_output_with_timeout`] and [`output_with_timeout`].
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

/// Runs the media tool `command` to completion within `timeout`, killing it
/// on expiry. It is started with [`spawn_child`].
///
/// `stdin` (if any) is written from its own thread while stdout and stderr
/// are drained concurrently, so a child that writes a lot before reading its
/// input cannot deadlock the pipes. stdout is kept in full and stderr as a
/// bounded tail.
pub(crate) fn child_output_with_timeout(
    command: Command,
    stdin: Option<Vec<u8>>,
    timeout: Duration,
) -> std::io::Result<TimedOutput> {
    child_output_with_timeout_unless(command, stdin, timeout, &|| false)
}

/// [`child_output_with_timeout`] that also kills the child as soon as `stop`
/// returns true, for a job that is cancelled. The output then has no status,
/// like on a timeout: the caller checks `stop` itself to tell them apart.
pub(crate) fn child_output_with_timeout_unless(
    mut command: Command,
    stdin: Option<Vec<u8>>,
    timeout: Duration,
    stop: &dyn Fn() -> bool,
) -> std::io::Result<TimedOutput> {
    pipe_all(&mut command, stdin.is_some());
    collect_with_timeout(spawn_child(command)?, stdin, timeout, stop)
}

/// [`child_output_with_timeout`] for a quick query that is not a media tool
/// (nvidia-smi): it is started on the calling thread, which keeps the cheap
/// `posix_spawn` path, and is not tied to Videnoa's lifetime.
#[cfg(target_os = "linux")]
pub(crate) fn output_with_timeout(
    command: &mut Command,
    stdin: Option<Vec<u8>>,
    timeout: Duration,
) -> std::io::Result<TimedOutput> {
    pipe_all(command, stdin.is_some());
    collect_with_timeout(
        TrackedChild::wrap(command.spawn()?),
        stdin,
        timeout,
        &|| false,
    )
}

fn pipe_all(command: &mut Command, has_stdin: bool) {
    command
        .stdin(if has_stdin {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
}

fn collect_with_timeout(
    mut child: TrackedChild,
    stdin: Option<Vec<u8>>,
    timeout: Duration,
    stop: &dyn Fn() -> bool,
) -> std::io::Result<TimedOutput> {
    // When a helper thread cannot start, returning drops the child, which
    // kills and reaps it; that closes the pipes, so the helpers already
    // started finish too.
    let writer = match (stdin, child.stdin.take()) {
        (Some(data), Some(mut pipe)) => Some(
            thread::Builder::new()
                .name("videnoa-pipe-writer".into())
                .spawn(move || {
                    // Dropping the pipe afterwards signals EOF.
                    pipe.write_all(&data)
                })?,
        ),
        _ => None,
    };
    let reader = read_to_end_on_thread(child.stdout.take().expect("stdout is piped"))?;
    let mut stderr = StderrTail::spawn(child.stderr.take().expect("stderr is piped"), |line| {
        tracing::debug!(target: "ffmpeg_subprocess_stderr", "{line}");
    })?;

    let deadline = Instant::now() + timeout;
    let status = wait_unless(&mut child, &|| stop() || Instant::now() >= deadline)?;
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
    #[cfg(unix)]
    use std::sync::Arc;

    #[cfg(unix)]
    fn spawn_sh(script: &str) -> TrackedChild {
        let mut command = sh(script);
        command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        spawn_child(command).unwrap()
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
        })
        .unwrap();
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
        let output = child_output_with_timeout(
            sh("printf 'note\\n' >&2; tr a-z A-Z"),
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
        let output = child_output_with_timeout(
            sh(script),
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
        let output = child_output_with_timeout(
            sh("printf 'waiting for GPU\\n' >&2; exec sleep 30"),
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
    fn output_unless_stopped_kills_the_child_promptly() {
        let start = Instant::now();
        let output = child_output_with_timeout_unless(
            sh("exec sleep 30"),
            None,
            Duration::from_secs(60),
            &|| start.elapsed() >= Duration::from_millis(100),
        )
        .unwrap();
        assert!(output.status.is_none());
        assert!(start.elapsed() < Duration::from_secs(10));
    }

    #[cfg(target_os = "linux")]
    fn is_running(pid: u32) -> bool {
        // A reaped child is gone; an unreaped one shows as a zombie.
        std::fs::read_to_string(format!("/proc/{pid}/stat"))
            .ok()
            .and_then(|stat| stat.get(stat.rfind(')')? + 2..)?.chars().next())
            .is_some_and(|state| state != 'Z')
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn dropping_a_running_child_kills_and_reaps_it_and_its_group() {
        // The shell leads its own process group and starts `sleep` in it.
        let mut command = sh("sleep 60 & echo started; wait");
        command.stdout(Stdio::piped());
        let mut child = spawn_child(command).unwrap();
        let pid = child.id();
        let mut started = String::new();
        BufReader::new(child.stdout.take().unwrap())
            .read_line(&mut started)
            .unwrap();
        assert_eq!(started.trim(), "started");

        drop(child);

        assert!(!is_running(pid), "the dropped child still runs");
        assert!(
            !Path::new(&format!("/proc/{pid}")).exists(),
            "the dropped child was not reaped"
        );
        assert!(!active_children().contains(&pid));
        assert!(
            group_is_gone_within(pid, Duration::from_secs(2)),
            "the dropped child's process group outlived it"
        );
    }

    #[test]
    #[cfg(unix)]
    fn output_with_timeout_reports_failures_with_stderr() {
        let output = child_output_with_timeout(
            sh("printf 'Invalid data found\\n' >&2; exit 4"),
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

    /// Names the helper test a test runs in a child copy of this test binary.
    #[cfg(unix)]
    const HELPER_ENV: &str = "VIDENOA_SUBPROCESS_TEST_HELPER";

    /// Whether this process was started by [`helper_process`] to run `name`.
    #[cfg(unix)]
    fn running_as_helper(name: &str) -> bool {
        std::env::var(HELPER_ENV).as_deref() == Ok(name)
    }

    /// This test binary running only the helper test `name`, in its own
    /// process: the helpers kill children globally, or are killed themselves.
    #[cfg(unix)]
    fn helper_process(name: &str) -> Command {
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args([
                "--exact",
                &format!("subprocess::tests::{name}"),
                "--nocapture",
                "--test-threads=1",
            ])
            .env(HELPER_ENV, name);
        command
    }

    /// Polls until no process is left in process group `group`.
    #[cfg(unix)]
    fn group_is_gone_within(group: u32, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        loop {
            // SAFETY: signal 0 only checks that the group exists.
            if unsafe { libc::kill(-(group as libc::pid_t), 0) } != 0 {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            thread::sleep(Duration::from_millis(20));
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn children_outlive_the_thread_that_started_them() {
        run_helper("helper_spawns_from_a_short_lived_thread");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn helper_spawns_from_a_short_lived_thread() {
        if !running_as_helper("helper_spawns_from_a_short_lived_thread") {
            return;
        }
        // PR_SET_PDEATHSIG fires when the forking thread exits. Spawning from
        // a thread that then ends must not kill the child.
        let mut child = thread::spawn(|| {
            let mut command = Command::new("sleep");
            command
                .arg("60")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            spawn_child(command).unwrap()
        })
        .join()
        .unwrap();
        thread::sleep(Duration::from_millis(150));
        let status = child.try_wait().unwrap();
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(
            status.is_none(),
            "the child died with its spawning thread: {status:?}"
        );
        println!("HELPER_DONE");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn children_die_when_videnoa_is_killed() {
        use std::os::unix::process::ExitStatusExt;

        let mut helper = helper_process("helper_starts_a_child_and_waits");
        helper.stdout(Stdio::piped());
        let mut helper = helper.spawn().unwrap();
        // libtest prints the test name on the same line before the output.
        let pid: Option<u32> = BufReader::new(helper.stdout.take().unwrap())
            .lines()
            .map_while(Result::ok)
            .find_map(|line| line.split_once("CHILD_PID=")?.1.trim().parse().ok());
        let running = pid.is_some_and(|pid| Path::new(&format!("/proc/{pid}")).exists());

        helper.kill().unwrap();
        assert_eq!(helper.wait().unwrap().signal(), Some(libc::SIGKILL));
        let pid = pid.expect("the helper should report its child's PID");
        assert!(running, "the child should be running");

        // The orphan is reaped by init once dead; until then it is a zombie.
        let deadline = Instant::now() + Duration::from_secs(2);
        let dead = loop {
            let state = std::fs::read_to_string(format!("/proc/{pid}/stat"))
                .ok()
                .and_then(|stat| stat.get(stat.rfind(')')? + 2..)?.chars().next());
            if matches!(state, None | Some('Z')) {
                break true;
            }
            if Instant::now() >= deadline {
                break false;
            }
            thread::sleep(Duration::from_millis(20));
        };
        if !dead {
            // SAFETY: plain kill of the leftover test child.
            unsafe { libc::kill(pid as libc::pid_t, libc::SIGKILL) };
        }
        assert!(dead, "the child outlived the SIGKILLed parent");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn helper_starts_a_child_and_waits() {
        if !running_as_helper("helper_starts_a_child_and_waits") {
            return;
        }
        let mut command = Command::new("sleep");
        command
            .arg("60")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let child = spawn_child(command).unwrap();
        println!("CHILD_PID={}", child.id());
        // The test SIGKILLs this process now.
        thread::sleep(Duration::from_secs(60));
    }

    /// Runs the helper test `name` in its own process and fails unless it
    /// ran to the end and passed.
    #[cfg(unix)]
    fn run_helper(name: &str) {
        let output = helper_process(name).output().unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{stdout}{stderr}");
        assert!(
            stdout.contains("HELPER_DONE"),
            "{name} did not run: {stdout}"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn output_without_threads_left_fails_and_reaps_the_child() {
        run_helper("helper_collects_output_without_threads");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn helper_collects_output_without_threads() {
        if !running_as_helper("helper_collects_output_without_threads") {
            return;
        }
        // SAFETY: geteuid has no preconditions.
        if unsafe { libc::geteuid() } == 0 {
            // Root is exempt from RLIMIT_NPROC, so no thread start fails.
            println!("HELPER_DONE");
            return;
        }
        let mut command = sh("exec sleep 60");
        pipe_all(&mut command, true);
        let child = spawn_child(command).unwrap();
        let pid = child.id();

        // From now on this user may not start another task, so every helper
        // thread fails to start with EAGAIN.
        // SAFETY: an all-zero rlimit is a valid value for getrlimit to fill.
        let mut limit: libc::rlimit = unsafe { std::mem::zeroed() };
        // SAFETY: `limit` is a valid, writable rlimit.
        assert_eq!(
            unsafe { libc::getrlimit(libc::RLIMIT_NPROC, &mut limit) },
            0
        );
        limit.rlim_cur = 1;
        // SAFETY: lowers only the soft limit, which needs no privilege.
        assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_NPROC, &limit) }, 0);

        let result =
            collect_with_timeout(child, Some(vec![0; 16]), Duration::from_secs(60), &|| false);
        let error = result.err().expect("no helper thread can start");
        assert_eq!(error.raw_os_error(), Some(libc::EAGAIN), "{error}");
        assert!(!is_running(pid), "the child still runs");
        assert!(
            !Path::new(&format!("/proc/{pid}")).exists(),
            "the child was not reaped"
        );
        assert!(!active_children().contains(&pid));
        println!("HELPER_DONE");
    }

    #[cfg(unix)]
    #[test]
    fn kill_active_children_stops_running_children_and_their_groups() {
        run_helper("helper_kills_active_children");
    }

    #[cfg(unix)]
    #[test]
    fn helper_kills_active_children() {
        use std::os::unix::process::ExitStatusExt;

        if !running_as_helper("helper_kills_active_children") {
            return;
        }
        // The shell leads its own process group and starts `sleep` in it.
        let mut command = sh("sleep 60 & echo started; wait");
        command.stdout(Stdio::piped());
        let mut child = spawn_child(command).unwrap();
        let pid = child.id();
        let mut started = String::new();
        BufReader::new(child.stdout.take().unwrap())
            .read_line(&mut started)
            .unwrap();
        assert_eq!(started.trim(), "started");
        assert!(active_children().contains(&pid));

        let start = Instant::now();
        kill_active_children();
        let status = child.wait().unwrap();
        assert!(start.elapsed() < Duration::from_secs(2));
        assert_eq!(status.signal(), Some(libc::SIGKILL));
        assert!(
            !active_children().contains(&pid),
            "reaped child still tracked"
        );
        assert!(
            group_is_gone_within(pid, Duration::from_secs(2)),
            "the child's process group outlived kill_active_children"
        );
        println!("HELPER_DONE");
    }

    #[cfg(unix)]
    #[test]
    fn reaped_children_are_no_longer_tracked() {
        let mut child = spawn_sh("exit 0");
        let pid = child.id();
        assert!(child.wait().unwrap().success());
        assert!(!active_children().contains(&pid));

        let mut child = spawn_sh("exit 0");
        let pid = child.id();
        assert!(wait_or_kill(&mut child, Duration::from_secs(5))
            .unwrap()
            .is_some());
        assert!(!active_children().contains(&pid));
    }

    /// Stands in for a new child that got the PID of one already reaped.
    #[cfg(unix)]
    fn assert_reused_pid_survives(child: TrackedChild, pid: u32) {
        let mut child = child;
        active_children().insert(pid);
        let still_tracked = || active_children().contains(&pid);
        let again = child.wait();
        let after_wait = still_tracked();
        let polled = child.try_wait();
        let after_try_wait = still_tracked();
        drop(child);
        let after_drop = still_tracked();
        active_children().remove(&pid);
        assert!(again.unwrap().success());
        assert!(polled.unwrap().is_some());
        assert!(after_wait, "a second wait unregistered the reused PID");
        assert!(after_try_wait, "try_wait unregistered the reused PID");
        assert!(after_drop, "drop unregistered the reused PID");
    }

    #[cfg(unix)]
    #[test]
    fn a_reaped_child_never_touches_its_pid_again() {
        let mut child = spawn_sh("exit 0");
        let pid = child.id();
        assert!(child.tracked);
        assert!(child.wait().unwrap().success());
        assert!(!child.tracked);
        assert_reused_pid_survives(child, pid);

        let mut child = spawn_sh("exit 0");
        let pid = child.id();
        while child.try_wait().unwrap().is_none() {
            thread::sleep(Duration::from_millis(5));
        }
        assert!(!child.tracked);
        assert_reused_pid_survives(child, pid);
    }
}
