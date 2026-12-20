use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};

use crate::types::{Frame, PortData, PortType};

#[derive(Debug, Clone, PartialEq)]
pub struct PortDefinition {
    pub name: String,
    pub port_type: PortType,
    pub required: bool,
    pub default_value: Option<serde_json::Value>,
}

type StagedOutputFn = dyn Fn(&Path) -> Result<()> + Send + Sync;

/// Callback invoked before or as a staged output file is created, allowing a
/// server job store to persist cleanup obligations for dynamically computed
/// output paths.
#[derive(Clone)]
pub struct StagedOutputHook(Arc<StagedOutputFn>);

impl StagedOutputHook {
    pub fn new(callback: impl Fn(&Path) -> Result<()> + Send + Sync + 'static) -> Self {
        Self(Arc::new(callback))
    }

    pub fn record(&self, path: &Path) -> Result<()> {
        (self.0)(path)
    }
}

impl std::fmt::Debug for StagedOutputHook {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("StagedOutputHook(..)")
    }
}

#[derive(Default)]
pub struct ExecutionContext {
    pub total_frames: Option<u64>,
    pub current_frame: u64,
    pub executing_workflows: HashSet<PathBuf>,
    pub nesting_depth: u32,
    pub cancellation: Option<tokio::sync::watch::Receiver<bool>>,
    /// Files this execution creates for itself. A nested execution must share
    /// the outer context's scratch so its files outlive the inner run.
    pub scratch: ExecutionScratch,
    /// Optional hook for server-managed jobs to durably register staged output
    /// paths before or as temporary staged files are created on disk.
    pub staged_output_hook: Option<StagedOutputHook>,
}

/// Per-execution private directory for files nodes create, such as downloads.
///
/// Created on first use as a fresh owner-only (`0700` on Unix) directory,
/// isolated per execution and OS user so different users never share or
/// collide on a common scratch path. It lives directly under
/// `std::env::temp_dir()`, or under the parent given to [`Self::in_dir`].
/// Removed when the last clone is dropped, i.e. when the top-level execution
/// (one job, CLI run or preview) ends.
#[derive(Clone, Default)]
pub struct ExecutionScratch(Arc<ScratchState>);

#[derive(Default)]
struct ScratchState {
    parent: Option<PathBuf>,
    root: Mutex<Option<PathBuf>>,
    next_dir: AtomicU64,
}

impl ExecutionScratch {
    /// Scratch space rooted in `parent` instead of the system temp directory.
    /// `parent` is created owner-only on first use and kept when the execution
    /// ends; only this execution's root inside it is removed.
    pub fn in_dir(parent: PathBuf) -> Self {
        Self(Arc::new(ScratchState {
            parent: Some(parent),
            root: Mutex::new(None),
            next_dir: AtomicU64::new(0),
        }))
    }

    /// Creates a fresh, empty directory inside this execution's scratch space.
    pub fn allocate_dir(&self) -> Result<PathBuf> {
        let root = {
            let mut guard = self
                .0
                .root
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some(existing) = guard.as_ref() {
                existing.clone()
            } else {
                let created = create_private_scratch_root(self.0.parent.as_deref())?;
                *guard = Some(created.clone());
                created
            }
        };
        let dir = root.join(self.0.next_dir.fetch_add(1, Ordering::Relaxed).to_string());
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            std::fs::DirBuilder::new()
                .mode(0o700)
                .create(&dir)
                .with_context(|| format!("failed to create scratch dir: {}", dir.display()))?;
        }
        #[cfg(not(unix))]
        {
            std::fs::create_dir(&dir)
                .with_context(|| format!("failed to create scratch dir: {}", dir.display()))?;
        }
        Ok(dir)
    }
}

fn create_private_scratch_root(parent: Option<&Path>) -> Result<PathBuf> {
    let mut builder = tempfile::Builder::new();
    #[cfg(unix)]
    let prefix = {
        use std::os::unix::fs::PermissionsExt;
        // SAFETY: `geteuid` is an always-safe POSIX query with no preconditions.
        let uid = unsafe { libc::geteuid() };
        builder.permissions(std::fs::Permissions::from_mode(0o700));
        format!("videnoa-u{uid}-downloads-")
    };
    #[cfg(not(unix))]
    let prefix = "videnoa-downloads-".to_string();

    builder.prefix(&prefix);
    let dir = match parent {
        Some(parent) => {
            create_private_dir_all(parent)?;
            builder.tempdir_in(parent)
        }
        None => builder.tempdir(),
    }
    .context("failed to create private execution scratch root")?;
    Ok(dir.keep())
}

fn create_private_dir_all(path: &Path) -> Result<()> {
    #[cfg(unix)]
    let created = {
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(path)
    };
    #[cfg(not(unix))]
    let created = std::fs::create_dir_all(path);
    created.with_context(|| format!("failed to create scratch parent: {}", path.display()))
}

/// Whether `name` is one of the roots [`create_private_scratch_root`] makes.
fn is_scratch_root_name(name: &str) -> bool {
    name.starts_with("videnoa-") && name.contains("downloads-")
}

/// Removes the scratch roots that executions under `parent` left behind when
/// the process was killed before it could clean up. Call it only while no
/// execution can be using `parent`. Symbolic links are removed, never
/// followed, and other entries are left alone. An entry that cannot be read or
/// removed is logged and skipped. Returns how many entries were removed.
///
/// Fails without removing anything when `parent` is a symbolic link or not a
/// directory: a link could lead to scratch that live processes use, such as
/// the system temp directory.
pub fn remove_abandoned_scratch(parent: &Path) -> std::io::Result<usize> {
    match std::fs::symlink_metadata(parent) {
        Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_dir() => {
            return Err(std::io::Error::other(format!(
                "{} is not a plain directory, so its scratch was left alone",
                parent.display()
            )));
        }
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        Err(error) => return Err(error),
    }
    let mut removed = 0;
    for entry in std::fs::read_dir(parent)? {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                warn_scratch_not_removed(parent, &error);
                continue;
            }
        };
        if !entry.file_name().to_str().is_some_and(is_scratch_root_name) {
            continue;
        }
        let path = entry.path();
        // `DirEntry::file_type` does not follow symbolic links, so `is_dir` is
        // a real directory; `remove_dir_all` does not follow the links inside.
        let result = entry.file_type().and_then(|file_type| {
            if file_type.is_dir() {
                std::fs::remove_dir_all(&path)
            } else if is_directory_link(&file_type) {
                std::fs::remove_dir(&path)
            } else {
                std::fs::remove_file(&path)
            }
        });
        match result {
            Ok(()) => removed += 1,
            Err(error) => warn_scratch_not_removed(&path, &error),
        }
    }
    Ok(removed)
}

/// A Windows directory link, which `remove_file` refuses; `remove_dir`
/// removes the link without entering it.
#[cfg(windows)]
fn is_directory_link(file_type: &std::fs::FileType) -> bool {
    use std::os::windows::fs::FileTypeExt;
    file_type.is_symlink_dir()
}

#[cfg(not(windows))]
fn is_directory_link(_file_type: &std::fs::FileType) -> bool {
    false
}

/// Logs a sweep failure, except for an entry that has already gone.
fn warn_scratch_not_removed(path: &Path, error: &std::io::Error) {
    if error.kind() != std::io::ErrorKind::NotFound {
        tracing::warn!(
            path = %path.display(),
            error = %error,
            "failed to remove abandoned execution scratch"
        );
    }
}

impl ExecutionScratch {
    /// The scratch root, if anything has been allocated yet.
    #[cfg(test)]
    pub(crate) fn root(&self) -> Option<PathBuf> {
        self.0
            .root
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }
}

impl Drop for ScratchState {
    fn drop(&mut self) {
        let Some(root) = self
            .root
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take()
        else {
            return;
        };
        if let Err(error) = std::fs::remove_dir_all(&root) {
            if error.kind() != std::io::ErrorKind::NotFound {
                tracing::warn!(
                    path = %root.display(),
                    error = %error,
                    "failed to remove execution scratch dir"
                );
            }
        }
    }
}

/// The error an execution returns when its cancellation was requested.
///
/// Callers recognise it with [`is_cancellation`], which also finds it under
/// added context.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WorkflowCancelled;

impl std::fmt::Display for WorkflowCancelled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("workflow execution cancelled")
    }
}

impl std::error::Error for WorkflowCancelled {}

/// Whether `error` means the execution was cancelled rather than failed.
pub fn is_cancellation(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| cause.is::<WorkflowCancelled>())
}

/// Checks a cloned cancellation receiver without requiring an `ExecutionContext`.
pub(crate) fn check_cancelled_rx(
    cancel_rx: &Option<tokio::sync::watch::Receiver<bool>>,
) -> Result<()> {
    if cancel_rx.as_ref().is_some_and(|rx| *rx.borrow()) {
        return Err(WorkflowCancelled.into());
    }
    Ok(())
}

/// Runs `future` to completion on a dedicated current-thread Tokio runtime.
///
/// Outside a Tokio runtime (CLI, synchronous tests), the runtime runs on the
/// calling thread. Inside a Tokio runtime (`spawn_blocking` workers or async
/// tests), it runs on a scoped thread so `block_on` never panics on nested
/// runtime entry and always joins before returning.
pub(crate) fn block_on_http<F, T>(future: F) -> Result<T>
where
    F: std::future::Future<Output = Result<T>> + Send,
    T: Send,
{
    let run = move || -> Result<T> {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .context("failed to build async HTTP runtime")?;
        let result = rt.block_on(future);
        // Detached blocking tasks (such as OS `getaddrinfo` lookups) cannot be
        // cancelled; dropping `rt` synchronously would wait for them to finish.
        rt.shutdown_background();
        result
    };

    if tokio::runtime::Handle::try_current().is_ok() {
        std::thread::scope(|scope| {
            scope
                .spawn(run)
                .join()
                .unwrap_or_else(|_| Err(anyhow::anyhow!("HTTP worker thread panicked")))
        })
    } else {
        run()
    }
}

/// Resolves as soon as cancellation becomes `true` on `cancel_rx`, and stays
/// pending forever if there is no receiver or the sender drops while `false`.
pub(crate) async fn wait_for_cancellation(
    cancel_rx: &mut Option<tokio::sync::watch::Receiver<bool>>,
) {
    let Some(rx) = cancel_rx.as_mut() else {
        std::future::pending::<()>().await;
        return;
    };

    loop {
        if *rx.borrow_and_update() {
            return;
        }
        if rx.changed().await.is_err() {
            if *rx.borrow_and_update() {
                return;
            }
            std::future::pending::<()>().await;
        }
    }
}

/// Awaits `future`, dropping it and returning [`WorkflowCancelled`] as soon as
/// cancellation fires on `cancel_rx`.
pub(crate) async fn select_or_cancel<F, T>(
    cancel_rx: &mut Option<tokio::sync::watch::Receiver<bool>>,
    future: F,
) -> Result<T>
where
    F: std::future::Future<Output = T>,
{
    tokio::select! {
        biased;
        () = wait_for_cancellation(cancel_rx) => Err(WorkflowCancelled.into()),
        output = future => Ok(output),
    }
}

/// Sleeps for `duration`, returning [`WorkflowCancelled`] promptly if
/// cancellation fires first.
pub(crate) async fn sleep_or_cancel(
    cancel_rx: &mut Option<tokio::sync::watch::Receiver<bool>>,
    duration: std::time::Duration,
) -> Result<()> {
    if duration.is_zero() {
        return check_cancelled_rx(cancel_rx);
    }
    select_or_cancel(cancel_rx, tokio::time::sleep(duration)).await
}

impl ExecutionContext {
    pub fn check_cancelled(&self) -> Result<()> {
        if self.cancellation.as_ref().is_some_and(|rx| *rx.borrow()) {
            return Err(WorkflowCancelled.into());
        }
        Ok(())
    }

    pub fn record_staged_output(&self, path: &Path) -> Result<()> {
        if let Some(hook) = &self.staged_output_hook {
            hook.record(path)?;
        }
        Ok(())
    }

    pub fn progress(&self) -> Option<f32> {
        let total = self.total_frames?;
        if total == 0 {
            return Some(0.0);
        }

        Some((self.current_frame as f32 / total as f32).clamp(0.0, 1.0))
    }
}

/// Core node trait that all nodes implement.
pub trait Node: Send + Sync {
    fn node_type(&self) -> &str;
    fn input_ports(&self) -> Vec<PortDefinition>;
    fn output_ports(&self) -> Vec<PortDefinition>;

    /// Whether `key` is a configuration param of this node that is not an
    /// input port, such as the port list of a WorkflowOutput. Validation
    /// rejects any other param that does not name an input port.
    fn accepts_config_param(&self, _key: &str) -> bool {
        false
    }
    fn execute(
        &mut self,
        inputs: &HashMap<String, PortData>,
        ctx: &ExecutionContext,
    ) -> Result<HashMap<String, PortData>>;
}

/// Sub-trait for nodes that process frames one-at-a-time.
pub trait FrameProcessor: Node {
    fn process_frame(&mut self, frame: Frame, ctx: &ExecutionContext) -> Result<Frame>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_port_definition_creation() {
        let input = PortDefinition {
            name: "input".to_string(),
            port_type: PortType::VideoFrames,
            required: true,
            default_value: None,
        };

        let output = PortDefinition {
            name: "strength".to_string(),
            port_type: PortType::Float,
            required: false,
            default_value: Some(serde_json::json!(1.0)),
        };

        assert_eq!(input.name, "input");
        assert_eq!(input.port_type, PortType::VideoFrames);
        assert!(input.required);
        assert!(input.default_value.is_none());

        assert_eq!(output.name, "strength");
        assert_eq!(output.port_type, PortType::Float);
        assert!(!output.required);
        assert_eq!(output.default_value, Some(serde_json::json!(1.0)));
    }

    #[test]
    fn check_cancelled_reports_a_recognisable_cancellation() {
        let (tx, rx) = tokio::sync::watch::channel(false);
        let ctx = ExecutionContext {
            cancellation: Some(rx),
            ..Default::default()
        };
        ctx.check_cancelled().expect("not cancelled yet");

        tx.send(true).expect("receiver is alive");
        let error = ctx
            .check_cancelled()
            .expect_err("a cancelled context must fail")
            .context("execution failed for node 'sr'");

        assert!(is_cancellation(&error), "{error:#}");
        assert_eq!(
            format!("{error:#}"),
            "execution failed for node 'sr': workflow execution cancelled"
        );
        assert!(!is_cancellation(&anyhow::anyhow!(
            "workflow execution cancelled"
        )));
    }

    #[test]
    fn execution_scratch_uses_private_per_execution_dir_outside_shared_path() {
        let scratch = ExecutionScratch::default();
        let dir = scratch.allocate_dir().expect("allocate scratch dir");
        let root = scratch.root().expect("scratch root should be initialized");

        let shared_root = std::env::temp_dir().join("videnoa");
        assert!(
            !root.starts_with(&shared_root),
            "scratch root must not live under shared path {}: got {}",
            shared_root.display(),
            root.display()
        );
        assert!(dir.starts_with(&root));
        assert!(dir.is_dir());

        #[cfg(unix)]
        {
            use std::os::unix::fs::{MetadataExt, PermissionsExt};
            let root_meta = std::fs::metadata(&root).expect("stat scratch root");
            let dir_meta = std::fs::metadata(&dir).expect("stat scratch dir");
            // SAFETY: `geteuid` is an always-safe POSIX query.
            let euid = unsafe { libc::geteuid() };

            assert_eq!(root_meta.uid(), euid);
            assert_eq!(
                root_meta.permissions().mode() & 0o777,
                0o700,
                "scratch root must be owner-only (0700)"
            );
            assert_eq!(
                dir_meta.permissions().mode() & 0o777,
                0o700,
                "scratch subdir must be owner-only (0700)"
            );
        }

        drop(scratch);
        assert!(!dir.exists());
        assert!(!root.exists());
    }

    #[test]
    fn execution_scratch_isolates_concurrent_executions_and_cleans_up_on_last_drop() {
        let first = ExecutionScratch::default();
        let second = ExecutionScratch::default();
        let first_clone = first.clone();

        let dir_a = first.allocate_dir().unwrap();
        let dir_b = second.allocate_dir().unwrap();
        let root_a = first.root().unwrap();
        let root_b = second.root().unwrap();

        assert_ne!(root_a, root_b);
        assert!(dir_a.is_dir());
        assert!(dir_b.is_dir());

        drop(first);
        assert!(
            dir_a.is_dir(),
            "clone must keep scratch alive until top-level execution drops"
        );
        drop(second);
        assert!(!root_b.exists());
        assert!(root_a.exists());

        drop(first_clone);
        assert!(!root_a.exists());
    }

    #[test]
    fn execution_scratch_in_dir_roots_under_the_parent_and_leaves_it() {
        let base = tempfile::tempdir().unwrap();
        let parent = base.path().join("scratch");
        let scratch = ExecutionScratch::in_dir(parent.clone());
        let dir = scratch.allocate_dir().expect("allocate scratch dir");
        let root = scratch.root().expect("scratch root should be initialized");

        assert_eq!(root.parent(), Some(parent.as_path()));
        assert!(dir.starts_with(&root));
        assert!(dir.is_dir());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            for path in [&parent, &root, &dir] {
                let mode = std::fs::metadata(path).unwrap().permissions().mode();
                assert_eq!(mode & 0o777, 0o700, "{} must be owner-only", path.display());
            }
        }

        drop(scratch);
        assert!(!root.exists());
        assert!(parent.is_dir());
    }

    #[test]
    fn remove_abandoned_scratch_tolerates_a_missing_parent() {
        let base = tempfile::tempdir().unwrap();
        assert_eq!(
            remove_abandoned_scratch(&base.path().join("scratch")).unwrap(),
            0
        );
    }

    #[cfg(unix)]
    #[test]
    fn remove_abandoned_scratch_removes_only_scratch_roots_without_following_links() {
        use std::os::unix::fs::symlink;

        let base = tempfile::tempdir().unwrap();
        let outside = base.path().join("outside");
        std::fs::create_dir(&outside).unwrap();
        std::fs::write(outside.join("library.mkv"), b"keep").unwrap();
        let parent = base.path().join("scratch");
        std::fs::create_dir(&parent).unwrap();

        // A root a killed job left behind, with a link to the outside inside it.
        let leftover = parent.join("videnoa-u1000-downloads-abc123");
        std::fs::create_dir_all(leftover.join("0")).unwrap();
        std::fs::write(leftover.join("0/episode.mkv.part"), b"partial").unwrap();
        symlink(&outside, leftover.join("0/link")).unwrap();
        // A link and a file that only look like scratch roots.
        let link = parent.join("videnoa-u1000-downloads-link");
        symlink(&outside, &link).unwrap();
        let stray = parent.join("videnoa-downloads-stray");
        std::fs::write(&stray, b"stray").unwrap();
        // Things the sweep has no business touching.
        std::fs::write(parent.join("keep.txt"), b"keep").unwrap();
        std::fs::create_dir(parent.join("notes")).unwrap();

        assert_eq!(remove_abandoned_scratch(&parent).unwrap(), 3);

        assert!(!leftover.exists());
        assert!(std::fs::symlink_metadata(&link).is_err());
        assert!(!stray.exists());
        assert_eq!(std::fs::read(outside.join("library.mkv")).unwrap(), b"keep");
        assert!(parent.join("keep.txt").is_file());
        assert!(parent.join("notes").is_dir());
    }

    #[cfg(unix)]
    #[test]
    fn remove_abandoned_scratch_refuses_a_parent_that_is_a_link_or_not_a_directory() {
        use std::os::unix::fs::symlink;

        // A linked parent could lead to scratch that live processes use, such
        // as the system temp directory.
        let base = tempfile::tempdir().unwrap();
        let elsewhere = base.path().join("elsewhere");
        let live = elsewhere.join("videnoa-u1000-downloads-live");
        std::fs::create_dir_all(&live).unwrap();
        std::fs::write(live.join("episode.mkv"), b"in use").unwrap();
        let linked = base.path().join("scratch");
        symlink(&elsewhere, &linked).unwrap();
        let file = base.path().join("file");
        std::fs::write(&file, b"not a directory").unwrap();

        assert!(remove_abandoned_scratch(&linked).is_err());
        assert!(remove_abandoned_scratch(&file).is_err());
        assert_eq!(std::fs::read(live.join("episode.mkv")).unwrap(), b"in use");
    }

    #[cfg(unix)]
    #[test]
    fn remove_abandoned_scratch_goes_on_after_an_entry_it_cannot_remove() {
        use std::os::unix::fs::PermissionsExt;

        // SAFETY: `geteuid` is an always-safe POSIX query.
        if unsafe { libc::geteuid() } == 0 {
            return; // root ignores the permission that makes removal fail
        }
        let base = tempfile::tempdir().unwrap();
        let parent = base.path().join("scratch");
        let stuck = parent.join("videnoa-u1000-downloads-stuck");
        let locked = stuck.join("0");
        std::fs::create_dir_all(&locked).unwrap();
        std::fs::write(locked.join("episode.mkv"), b"partial").unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o500)).unwrap();
        let other = parent.join("videnoa-u1000-downloads-other");
        std::fs::create_dir_all(&other).unwrap();

        let removed = remove_abandoned_scratch(&parent);
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o700)).unwrap();

        assert_eq!(removed.unwrap(), 1);
        assert!(!other.exists());
        assert!(locked.join("episode.mkv").is_file());
    }

    #[test]
    fn block_on_http_does_not_wait_for_detached_blocking_tasks() {
        let started = std::time::Instant::now();
        let result = block_on_http(async {
            tokio::task::spawn_blocking(|| {
                std::thread::sleep(std::time::Duration::from_millis(500));
            });
            Ok(())
        });
        assert!(result.is_ok(), "{result:?}");
        assert!(
            started.elapsed() < std::time::Duration::from_millis(100),
            "block_on_http waited on blocking pool during drop: {:?}",
            started.elapsed()
        );
    }
}
