//! Inference backend configuration: CUDA EP, TensorRT EP, and IoBinding support.
//!
//! Provides [`InferenceBackend`] enum and [`build_session`] helper to create
//! `ort::Session` with the appropriate execution providers and optional TRT engine caching.

use std::collections::HashMap;
use std::ffi::OsString;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{channel, RecvTimeoutError};
use std::sync::{Mutex, Once, OnceLock};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{anyhow, bail, Context, Result};
use ort::{
    environment::Environment,
    ep::{ExecutionProvider, TensorRT, CUDA},
    memory::{AllocationDevice, Allocator, AllocatorType, MemoryInfo, MemoryType},
    session::{
        builder::{GraphOptimizationLevel, SessionBuilder},
        Session,
    },
    value::{DynTensorValueType, DynValue, Tensor},
};
use sha2::{Digest, Sha256};
use tokio::sync::watch;
use tracing::{debug, error, info, warn};

use crate::node::{check_cancelled_rx, PortDefinition};
use crate::types::{PortData, PortType};

/// Inference backend selection.
///
/// Default is `Cuda`. `Tensorrt` requires TensorRT runtime libraries (`libnvinfer.so.10` or `nvinfer.dll`)
/// to be installed; if unavailable, the session falls back to CUDA EP automatically.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum InferenceBackend {
    #[default]
    Cuda,
    Tensorrt,
}

impl InferenceBackend {
    /// Parse from string (case-insensitive). Returns `Cuda` for unknown values.
    pub fn from_str_lossy(s: &str) -> Self {
        match s.to_ascii_lowercase().as_str() {
            "tensorrt" | "trt" => Self::Tensorrt,
            _ => Self::Cuda,
        }
    }
}

impl std::fmt::Display for InferenceBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Cuda => write!(f, "cuda"),
            Self::Tensorrt => write!(f, "tensorrt"),
        }
    }
}

pub struct SessionConfig<'a> {
    pub model_path: &'a Path,
    pub backend: &'a InferenceBackend,
    pub trt_cache_dir: Option<&'a Path>,
    /// CUDA device the session runs on, for both the TensorRT and CUDA EPs.
    pub device_id: i32,
    /// The job's cancel signal. Waiting for another session's TensorRT build
    /// on the same cache entry stops when it fires.
    pub cancellation: Option<watch::Receiver<bool>>,
}

/// The engine cache entry of a TensorRT session that was given none. It is a
/// directory of its own because recovery moves a whole entry aside, which must
/// not take the keyed entries in `trt_cache` along.
const UNKEYED_TRT_CACHE_ENTRY: &str = "trt_cache/unkeyed";

impl<'a> SessionConfig<'a> {
    fn trt_cache_entry(&self) -> &'a Path {
        self.trt_cache_dir
            .unwrap_or_else(|| Path::new(UNKEYED_TRT_CACHE_ENTRY))
    }
}

/// The `device_id` input of an inference node: the CUDA device to run on,
/// 0 when unset.
pub fn read_device_id(inputs: &HashMap<String, PortData>) -> Result<i32> {
    match inputs.get("device_id") {
        None => Ok(0),
        Some(PortData::Int(value)) => i32::try_from(*value)
            .ok()
            .filter(|id| *id >= 0)
            .ok_or_else(|| anyhow!("device_id must be a non-negative Int, got {value}")),
        Some(_) => bail!("device_id must be an Int"),
    }
}

/// The `device_id` input port shared by the inference nodes.
pub fn device_id_port() -> PortDefinition {
    PortDefinition {
        name: "device_id".to_string(),
        port_type: PortType::Int,
        required: false,
        default_value: Some(serde_json::json!(0)),
    }
}

fn output_memory_contract(cuda_pinned: bool) -> (AllocationDevice<'static>, MemoryType) {
    if cuda_pinned {
        (AllocationDevice::CUDA_PINNED, MemoryType::CPUOutput)
    } else {
        (AllocationDevice::CPU, MemoryType::Default)
    }
}

fn output_memory_info(cuda_pinned: bool) -> ort::Result<MemoryInfo<'static>> {
    let (device, memory_type) = output_memory_contract(cuda_pinned);
    MemoryInfo::new(device, 0, AllocatorType::Device, memory_type)
}

pub(crate) fn inference_output_memory_info(session: &Session) -> ort::Result<MemoryInfo<'static>> {
    let pinned = output_memory_info(true)?;
    match Allocator::new(session, pinned.clone()) {
        Ok(_) => Ok(pinned),
        Err(_) => output_memory_info(false),
    }
}

/// A CUDA-pinned host allocator for model inputs, when the session runs on
/// CUDA. Pinned inputs let ONNX Runtime copy them to the GPU with DMA instead
/// of staging pageable memory.
pub(crate) fn pinned_input_allocator(session: &Session) -> Option<Allocator> {
    let memory = MemoryInfo::new(
        AllocationDevice::CUDA_PINNED,
        0,
        AllocatorType::Device,
        MemoryType::CPUInput,
    )
    .ok()?;
    Allocator::new(session, memory).ok()
}

pub(crate) fn ensure_inference_output_memory(
    value: &DynValue,
    expected: &MemoryInfo<'_>,
) -> Result<()> {
    let tensor = value.view().downcast::<DynTensorValueType>()?;
    let memory = tensor.memory_info();
    anyhow::ensure!(
        memory.allocation_device() == expected.allocation_device()
            && memory.memory_type() == expected.memory_type(),
        "expected inference output memory device={} memory_type={:?}, got device={} memory_type={:?}",
        expected.allocation_device().as_str(),
        expected.memory_type(),
        memory.allocation_device().as_str(),
        memory.memory_type()
    );

    static LOG_ONCE: Once = Once::new();
    LOG_ONCE.call_once(|| {
        debug!(
            allocation_device = memory.allocation_device().as_str(),
            memory_type = ?memory.memory_type(),
            "Verified inference output memory"
        );
    });

    Ok(())
}

#[derive(Clone, Copy, Debug, Default)]
struct CacheStats {
    file_count: u64,
    total_bytes: u64,
}

fn cache_stats(root: &Path) -> CacheStats {
    if !root.exists() {
        return CacheStats::default();
    }

    let mut stats = CacheStats::default();
    let mut stack = vec![root.to_path_buf()];

    while let Some(dir) = stack.pop() {
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(_) => continue,
        };

        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
                continue;
            }

            let meta = match entry.metadata() {
                Ok(meta) => meta,
                Err(_) => continue,
            };

            if meta.is_file() {
                stats.file_count += 1;
                stats.total_bytes += meta.len();
            }
        }
    }

    stats
}

/// The process's ONNX Runtime environment, created on first use. `ort`
/// allows one environment per process, and every session needs it.
///
/// It is never released. Releasing it at exit (from the executable's
/// `.fini_array`) runs after the C++ static destructors that `libonnxruntime`
/// and the CUDA provider registered with `__cxa_atexit`, so `ReleaseEnv` then
/// works on destroyed state and corrupts the heap: the process intermittently
/// aborted with "corrupted double-linked list" in libcuda's destructor after a
/// successful CUDA job. A static is never dropped, and the OS reclaims the
/// environment on exit.
pub(crate) fn ort_environment() -> Result<&'static Environment> {
    static ENVIRONMENT: OnceLock<Environment> = OnceLock::new();
    static INIT: Mutex<()> = Mutex::new(());
    if let Some(environment) = ENVIRONMENT.get() {
        return Ok(environment);
    }
    let _init = INIT
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(environment) = ENVIRONMENT.get() {
        return Ok(environment);
    }
    let environment = ort::init().build()?;
    Ok(ENVIRONMENT.get_or_init(|| environment))
}

/// Build an `ort::Session` with the requested backend and fallback chain.
///
/// For `InferenceBackend::Tensorrt`:
///   - Registers TRT EP with engine caching, then CUDA EP as fallback.
///   - If TRT runtime is unavailable, CUDA EP is used automatically.
///
/// For `InferenceBackend::Cuda`:
///   - Registers CUDA EP only.
///
/// In both cases, if CUDA EP is also unavailable, ORT falls back to CPU.
pub fn build_session(config: &SessionConfig<'_>) -> Result<Session> {
    let session = match config.backend {
        InferenceBackend::Tensorrt => {
            open_trt_cache_entry(config.trt_cache_entry(), &config.cancellation, |entry| {
                commit_tensorrt_session(config.model_path, config.device_id, entry)
            })?
        }
        InferenceBackend::Cuda => {
            if !CUDA::is_available().unwrap_or(false) {
                warn!("CUDA EP is not available — inference will fall back to CPU");
            }

            debug!(
                backend = "cuda",
                device_id = config.device_id,
                "Building session with CUDA EP"
            );

            session_builder()?
                .with_execution_providers([CUDA::default()
                    .with_device_id(config.device_id)
                    .build()
                    .error_on_failure()])
                .map_err(|error| -> ort::Error { error.into() })?
                .commit_from_file(config.model_path)
                .with_context(|| {
                    format!("Failed to load ONNX model: {}", config.model_path.display())
                })?
        }
    };

    Ok(session)
}

fn session_builder() -> Result<SessionBuilder> {
    Ok(Session::builder(ort_environment()?)?
        .with_optimization_level(GraphOptimizationLevel::Level3)
        .map_err(|error| -> ort::Error { error.into() })?)
}

/// Create a session with the TensorRT EP (CUDA EP fallback) whose engine
/// cache is `cache_dir`. A missing engine is built and written there, which
/// can take several minutes: while the session is created for static input
/// shapes, at the first run for dynamic ones (see [`open_trt_cache_entry`]).
///
/// The caller holds the lock of the cache entry.
fn commit_tensorrt_session(model_path: &Path, device_id: i32, cache_dir: &Path) -> Result<Session> {
    if let Err(e) = std::fs::create_dir_all(cache_dir) {
        warn!(
            dir = %cache_dir.display(),
            error = %e,
            "Failed to create TRT cache directory"
        );
    }

    let cache_path = cache_dir.to_string_lossy().to_string();
    let before = cache_stats(cache_dir);
    let started = Instant::now();

    debug!(
        backend = "tensorrt",
        device_id,
        cache_dir = %cache_dir.display(),
        "Building session with TensorRT EP (CUDA EP fallback)"
    );

    info!(
        cache_dir = %cache_dir.display(),
        cache_files = before.file_count,
        cache_bytes = before.total_bytes,
        "Initializing TensorRT session (first run may take several minutes)"
    );

    let builder = session_builder()?;
    let (stop_tx, stop_rx) = channel::<()>();
    let cache_dir_for_log = cache_dir.display().to_string();
    let progress_thread = thread::spawn(move || {
        let tick = Duration::from_secs(15);
        let mut elapsed = 15_u64;
        loop {
            match stop_rx.recv_timeout(tick) {
                Ok(_) | Err(RecvTimeoutError::Disconnected) => break,
                Err(RecvTimeoutError::Timeout) => {
                    info!(
                        elapsed_secs = elapsed,
                        cache_dir = %cache_dir_for_log,
                        "TensorRT session initialization still in progress"
                    );
                    elapsed += 15;
                }
            }
        }
    });

    // TRT EP may fail at runtime if libnvinfer.so.10 (or nvinfer.dll) is not installed.
    // The fallback CUDA EP ensures inference still works.
    let session_result = builder
        .with_execution_providers([
            TensorRT::default()
                .with_engine_cache(true)
                .with_engine_cache_path(&cache_path)
                .with_fp16(true)
                .with_device_id(device_id)
                .build(),
            CUDA::default().with_device_id(device_id).build(),
        ])
        .map_err(|error| -> ort::Error { error.into() })?
        .commit_from_file(model_path)
        .with_context(|| format!("Failed to load ONNX model: {}", model_path.display()));

    let _ = stop_tx.send(());
    let _ = progress_thread.join();

    let elapsed = started.elapsed().as_secs_f64();
    match session_result {
        Ok(session) => {
            let after = cache_stats(cache_dir);
            let cache_updated =
                after.file_count > before.file_count || after.total_bytes > before.total_bytes;

            if cache_updated {
                info!(
                    elapsed_secs = elapsed,
                    cache_dir = %cache_dir.display(),
                    cache_files_before = before.file_count,
                    cache_files_after = after.file_count,
                    cache_bytes_before = before.total_bytes,
                    cache_bytes_after = after.total_bytes,
                    "TensorRT session ready; engine cache updated"
                );
            } else if after.file_count == 0 {
                info!(
                    elapsed_secs = elapsed,
                    cache_dir = %cache_dir.display(),
                    "TensorRT session ready; no cached engine, the first run builds it"
                );
            } else {
                info!(
                    elapsed_secs = elapsed,
                    cache_dir = %cache_dir.display(),
                    cache_files = after.file_count,
                    cache_bytes = after.total_bytes,
                    "TensorRT session ready; using existing cache"
                );
            }

            Ok(session)
        }
        Err(error_value) => {
            let after = cache_stats(cache_dir);
            error!(
                elapsed_secs = elapsed,
                cache_dir = %cache_dir.display(),
                cache_files_before = before.file_count,
                cache_files_after = after.file_count,
                cache_bytes_before = before.total_bytes,
                cache_bytes_after = after.total_bytes,
                error = %error_value,
                "TensorRT session initialization failed"
            );
            Err(error_value)
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TrtTileIdentity {
    pub tile_size: usize,
    pub original_h: usize,
    pub original_w: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TrtCacheIdentity {
    pub device_id: usize,
    pub input_h: usize,
    pub input_w: usize,
    pub tile: Option<TrtTileIdentity>,
}

/// The inference runtime a TensorRT engine was built with.
///
/// A serialized engine only loads in the TensorRT build that wrote it, and the
/// TensorRT EP of ONNX Runtime leaves stale engines to the user, so both are
/// part of the cache key: upgrading either builds new engines instead of
/// loading old ones.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TrtRuntimeIdentity {
    /// `getInferLibVersion()` of the TensorRT library, e.g. `100900` for
    /// 10.9.0, or `none` when it cannot be loaded (the session then falls
    /// back to the CUDA EP and writes no engine).
    pub tensorrt: String,
    /// The git commit of the ONNX Runtime build, from its build info. The
    /// build info of the bundled library reports no version number.
    pub onnxruntime: String,
}

impl TrtRuntimeIdentity {
    /// The runtime of this process. The first call loads ONNX Runtime and the
    /// TensorRT library.
    pub fn current() -> &'static Self {
        static CURRENT: OnceLock<TrtRuntimeIdentity> = OnceLock::new();
        CURRENT.get_or_init(|| Self {
            tensorrt: tensorrt_library_version()
                .map_or_else(|| "none".to_string(), |version| version.to_string()),
            onnxruntime: onnxruntime_build_identity(ort::info()),
        })
    }
}

#[cfg(unix)]
const TENSORRT_LIBRARIES: &[&str] = &["libnvinfer.so.10"];
#[cfg(windows)]
const TENSORRT_LIBRARIES: &[&str] = &["nvinfer_10.dll", "nvinfer.dll"];

/// `getInferLibVersion()` of the TensorRT library the TensorRT EP loads.
fn tensorrt_library_version() -> Option<i32> {
    TENSORRT_LIBRARIES.iter().find_map(|name| {
        // SAFETY: this loads the TensorRT library by the name the TensorRT EP
        // resolves (it is normally resident already) and calls
        // `getInferLibVersion`, an argument-less C function returning the
        // library version. The handle is leaked so the library stays mapped,
        // as it does for the EP.
        unsafe {
            let library = libloading::Library::new(*name).ok()?;
            let version = library
                .get::<unsafe extern "C" fn() -> i32>(b"getInferLibVersion")
                .ok()
                .map(|get_version| get_version());
            std::mem::forget(library);
            version
        }
    })
}

/// The `git-commit-id` field of `ort::info()`, or the first 12 hex digits of
/// the build info's SHA-256 when it has none.
fn onnxruntime_build_identity(build_info: &str) -> String {
    build_info
        .split(',')
        .find_map(|field| field.trim().strip_prefix("git-commit-id="))
        .map(str::trim)
        .filter(|commit| !commit.is_empty() && commit.chars().all(|c| c.is_ascii_alphanumeric()))
        .map_or_else(
            || hex::encode(Sha256::digest(build_info))[..12].to_string(),
            str::to_string,
        )
}

/// Format: `trt-{tensorrt}_ort-{onnxruntime}_device-{device_id}_{model_hash}_{input_h}x{input_w}[_tile-{tile_size}_orig-{original_h}x{original_w}]`
pub fn trt_cache_key(
    identity: TrtCacheIdentity,
    model_hash: &str,
    runtime: &TrtRuntimeIdentity,
) -> String {
    let base = format!(
        "trt-{}_ort-{}_device-{}_{}_{}x{}",
        runtime.tensorrt,
        runtime.onnxruntime,
        identity.device_id,
        model_hash,
        identity.input_h,
        identity.input_w
    );
    match identity.tile {
        Some(tile) => format!(
            "{base}_tile-{}_orig-{}x{}",
            tile.tile_size, tile.original_h, tile.original_w
        ),
        None => base,
    }
}

pub fn resolve_trt_cache_dir(base_dir: &Path, cache_key: Option<&str>) -> PathBuf {
    match cache_key {
        Some(key) => base_dir.join(key),
        None => base_dir.to_path_buf(),
    }
}

pub fn model_trt_cache_dir(
    base_dir: &Path,
    model_path: &Path,
    identity: TrtCacheIdentity,
    runtime: &TrtRuntimeIdentity,
    cancellation: &Option<watch::Receiver<bool>>,
) -> Result<PathBuf> {
    let model_hash = hash_model_file(model_path, cancellation)?;
    let key = trt_cache_key(identity, &model_hash, runtime);
    Ok(resolve_trt_cache_dir(base_dir, Some(&key)))
}

/// Largest model file hashed for a cache key, well above the 2 GiB that an
/// ONNX protobuf can hold without external data.
const MAX_HASHED_MODEL_BYTES: u64 = 4 << 30;

/// Bytes hashed between two cancellation checks.
const MODEL_HASH_CHUNK_BYTES: usize = 64 * 1024;

/// SHA-256 of the regular file `model_path`, in lowercase hex.
///
/// A FIFO, device or directory is rejected before anything is read: opening
/// a FIFO without `O_NONBLOCK` blocks until a writer appears, and a device
/// such as `/dev/zero` never ends.
fn hash_model_file(
    model_path: &Path,
    cancellation: &Option<watch::Receiver<bool>>,
) -> Result<String> {
    check_cancelled_rx(cancellation)?;
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK);
    }
    let read_error = || format!("failed to read ONNX model: {}", model_path.display());
    let mut file = options.open(model_path).with_context(read_error)?;
    let metadata = file.metadata().with_context(read_error)?;
    if !metadata.is_file() {
        bail!("ONNX model is not a regular file: {}", model_path.display());
    }
    if metadata.len() > MAX_HASHED_MODEL_BYTES {
        bail!(
            "ONNX model is larger than {MAX_HASHED_MODEL_BYTES} bytes: {}",
            model_path.display()
        );
    }

    let mut hasher = Sha256::new();
    let mut chunk = vec![0_u8; MODEL_HASH_CHUNK_BYTES];
    let mut hashed = 0_u64;
    loop {
        check_cancelled_rx(cancellation)?;
        let read = match file.read(&mut chunk) {
            Ok(0) => break,
            Ok(read) => read,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error).with_context(read_error),
        };
        hashed += read as u64;
        if hashed > MAX_HASHED_MODEL_BYTES {
            bail!(
                "ONNX model grew past {MAX_HASHED_MODEL_BYTES} bytes while it was read: {}",
                model_path.display()
            );
        }
        hasher.update(&chunk[..read]);
    }
    Ok(hex::encode(hasher.finalize()))
}

/// Open a session whose TensorRT engine cache is the keyed directory `entry`.
/// `open` creates the session with the engine cache at the path it is given.
///
/// The session is always opened on `entry` itself. For a model with dynamic
/// input shapes (all shipped SR and FI models) and no explicit TensorRT
/// profiles, the TensorRT EP loads or builds the engine at the first run,
/// after the session exists, so the engine cannot be built aside and renamed
/// into place. [`TrtCachedSession`] guards those runs. For a model with static
/// input shapes, the EP loads or builds it while the session is created.
///
/// - Session creation holds an exclusive lock on `<entry>.lock`, so processes
///   that share the cache never create sessions on the same entry at the
///   same time. For static shapes this means one build; the next opener waits
///   and loads it.
/// - An entry whose build was interrupted is moved aside first.
/// - If the session cannot be created because the cached engine does not
///   deserialize, the entry is moved aside to `<entry>.broken-<unix-ms>` and
///   the session is created once more on a fresh entry. The EP reports a bad
///   engine this way only for static shapes; for dynamic shapes the error
///   comes from the first run.
pub(crate) fn open_trt_cache_entry<T>(
    entry: &Path,
    cancellation: &Option<watch::Receiver<bool>>,
    mut open: impl FnMut(&Path) -> Result<T>,
) -> Result<T> {
    let _lock = lock_trt_cache_entry(entry, cancellation)?;
    if trt_build_was_interrupted(entry) {
        discard_interrupted_trt_build(entry)?;
    }
    create_trt_cache_entry(entry)?;
    match open(entry) {
        Err(error) if is_engine_load_error(&error) => {
            warn!(
                entry = %entry.display(),
                error = %format!("{error:#}"),
                "Cached TensorRT engine cannot be loaded; building it again"
            );
            set_aside_trt_cache_entry(entry)?;
            create_trt_cache_entry(entry)?;
            open(entry)
        }
        result => result,
    }
}

/// The smallest and largest size seen on each axis of each model input.
type ShapeBounds = Vec<Vec<(usize, usize)>>;

/// Whether the TensorRT EP runs `shapes` with the engine it already has. It
/// keeps one range per axis and builds a new engine when a size falls outside.
fn bounds_cover(bounds: &ShapeBounds, shapes: &[&[usize]]) -> bool {
    bounds.len() == shapes.len()
        && bounds.iter().zip(shapes).all(|(axes, shape)| {
            axes.len() == shape.len()
                && axes
                    .iter()
                    .zip(*shape)
                    .all(|((min, max), size)| (min..=max).contains(&size))
        })
}

/// Extends `bounds` to `shapes`, or starts over when the number of inputs or
/// the rank of one differs.
fn widen_bounds(bounds: &mut Option<ShapeBounds>, shapes: &[&[usize]]) {
    let Some(bounds) = bounds.as_mut().filter(|bounds| {
        bounds.len() == shapes.len()
            && bounds
                .iter()
                .zip(shapes)
                .all(|(axes, shape)| axes.len() == shape.len())
    }) else {
        let fresh = shapes
            .iter()
            .map(|shape| shape.iter().map(|&size| (size, size)).collect())
            .collect();
        *bounds = Some(fresh);
        return;
    };
    for (axes, shape) in bounds.iter_mut().zip(shapes) {
        for ((min, max), &size) in axes.iter_mut().zip(*shape) {
            *min = size.min(*min);
            *max = size.max(*max);
        }
    }
}

/// A session whose runs may load, build or rewrite the TensorRT engine cache.
///
/// For dynamic input shapes the TensorRT EP reads the cached engine at the
/// first run, and builds and writes one whenever an input size falls outside
/// the range the engine was built for. Such runs hold the lock of the cache
/// entry. A `<entry>.building` file marks a run that writes the cache, so a
/// process killed in the middle of it leaves a trace for the next one.
struct TrtCachedSession<S> {
    /// `None` only after the session could not be created again.
    session: Option<S>,
    /// The input sizes this session ran, `None` before its first run. Once
    /// set, the session has loaded or built a working engine.
    warmed_bounds: Option<ShapeBounds>,
    /// Set by a failed build. The EP may have dropped its engine and read the
    /// cache again, so the next run needs the lock whatever its shapes.
    engine_dropped: bool,
    /// Stops a wait for the lock of the entry, which another session may hold
    /// for minutes while it builds.
    cancellation: Option<watch::Receiver<bool>>,
}

impl<S> TrtCachedSession<S> {
    fn new(session: S) -> Self {
        Self {
            session: Some(session),
            warmed_bounds: None,
            engine_dropped: false,
            cancellation: None,
        }
    }

    /// Runs `run`, whose model inputs have `shapes`, on the session. `rebuild`
    /// creates the session again on the entry; the lock is already held, so it
    /// must not take it.
    ///
    /// When the first run fails because the cached engine is unusable, the
    /// entry is moved aside and `run` is called once more on a new session.
    /// Later runs only build, so their failure says nothing about the cache:
    /// it is kept, unless the failed run already wrote to it.
    fn run<T>(
        &mut self,
        entry: &Path,
        shapes: &[&[usize]],
        mut rebuild: impl FnMut(&Path) -> Result<S>,
        mut run: impl FnMut(&mut S) -> Result<T>,
    ) -> Result<T> {
        if let (Some(session), Some(bounds)) = (&mut self.session, &self.warmed_bounds) {
            if !self.engine_dropped && bounds_cover(bounds, shapes) {
                return run(session);
            }
        }

        let _lock = lock_trt_cache_entry(entry, &self.cancellation)?;
        if trt_build_was_interrupted(entry) {
            self.close_session();
            discard_interrupted_trt_build(entry)?;
        }
        create_trt_cache_entry(entry)?;
        if self.session.is_none() {
            self.open_session(entry, &mut rebuild)?;
        }

        let mut had_cached_files = has_trt_cache_files(entry);
        let is_first_run = self.warmed_bounds.is_none();
        let mut files_before = None;
        // A first run with a cached engine normally only loads it. Being
        // killed then must not cost the engine, so it is not marked; should
        // it fail after changing the files, it is marked then.
        if !had_cached_files {
            info!(
                entry = %entry.display(),
                ?shapes,
                "Building the TensorRT engine for new input shapes (may take several minutes)"
            );
            mark_trt_build(entry)?;
        } else if is_first_run {
            files_before = Some(trt_cache_snapshot(entry)?);
        } else {
            info!(
                entry = %entry.display(),
                ?shapes,
                "Checking or building the TensorRT engine for new input shapes"
            );
            files_before = Some(trt_cache_snapshot(entry)?);
            mark_trt_build(entry)?;
        }
        let session = self.session.as_mut().context("session is not open")?;
        let mut result = run(session);

        if let Err(error) = &result {
            if is_first_run && had_cached_files && is_trt_run_cache_error(error) {
                warn!(
                    entry = %entry.display(),
                    error = %format!("{error:#}"),
                    "Cached TensorRT engine cannot be used; building it again"
                );
                self.close_session();
                set_aside_trt_cache_entry(entry)?;
                create_trt_cache_entry(entry)?;
                mark_trt_build(entry)?;
                had_cached_files = false;
                result = self.open_session(entry, &mut rebuild).and_then(&mut run);
            }
        }

        self.engine_dropped = result.is_err();
        if result.is_ok() {
            widen_bounds(&mut self.warmed_bounds, shapes);
        } else if !had_cached_files {
            if let Err(error) = remove_trt_cache_files(entry) {
                // The marker stays, so the next run discards the entry.
                warn!(
                    entry = %entry.display(),
                    error = %format!("{error:#}"),
                    "Failed to remove the files of a failed TensorRT build"
                );
                return result;
            }
        } else if files_before.is_some() && trt_cache_snapshot(entry).ok() != files_before {
            // The marker stays, so the next run discards the entry.
            warn!(
                entry = %entry.display(),
                "A failed TensorRT build changed the engine cache; the next run discards it"
            );
            if is_first_run {
                if let Err(error) = mark_trt_build(entry) {
                    warn!(
                        entry = %entry.display(),
                        error = %format!("{error:#}"),
                        "Failed to mark the changed TensorRT engine cache"
                    );
                }
            }
            return result;
        }
        unmark_trt_build(entry);
        result
    }

    /// Drops the session. This comes before its entry is moved aside, which
    /// Windows refuses while a file in it is open, and before a replacement is
    /// created, so that both never hold GPU memory at the same time.
    fn close_session(&mut self) {
        self.session = None;
        self.warmed_bounds = None;
        self.engine_dropped = false;
    }

    fn open_session(
        &mut self,
        entry: &Path,
        rebuild: &mut impl FnMut(&Path) -> Result<S>,
    ) -> Result<&mut S> {
        let session = rebuild(entry).context("failed to create the TensorRT session again")?;
        Ok(self.session.insert(session))
    }
}

/// A reusable model input tensor and the allocator that owns its memory.
pub(crate) struct SessionInput {
    // Declared before the allocator so it is released first.
    pub(crate) tensor: Tensor<f32>,
    pub(crate) _allocator: Option<Allocator>,
}

/// A session and the input tensor allocated from it. The allocator belongs to
/// the `OrtSession` but does not keep it alive, so a tensor that outlived its
/// session would free its memory through a released allocator. Storing both
/// together drops the tensor first, also when the session is replaced.
struct SessionWithInput {
    // Declared before the session so it is released first.
    input: Option<SessionInput>,
    session: Session,
}

impl SessionWithInput {
    fn new(session: Session) -> Self {
        Self {
            input: None,
            session,
        }
    }
}

/// How to create a TensorRT session again.
struct TrtSessionSource {
    model_path: PathBuf,
    device_id: i32,
    cache_entry: PathBuf,
}

/// The session of an inference node. Runs on the TensorRT backend are guarded
/// as described in [`TrtCachedSession`]; other backends run directly.
pub(crate) struct ManagedSession {
    cached: TrtCachedSession<SessionWithInput>,
    trt: Option<TrtSessionSource>,
}

impl ManagedSession {
    /// Wraps the `session` that [`build_session`] created from `config`.
    pub(crate) fn new(session: Session, config: &SessionConfig<'_>) -> Self {
        let trt = (*config.backend == InferenceBackend::Tensorrt).then(|| TrtSessionSource {
            model_path: config.model_path.to_path_buf(),
            device_id: config.device_id,
            cache_entry: config.trt_cache_entry().to_path_buf(),
        });
        let mut cached = TrtCachedSession::new(SessionWithInput::new(session));
        cached.cancellation = config.cancellation.clone();
        Self { cached, trt }
    }

    /// Runs `run` on the session. `shapes` are the shapes of the model inputs.
    /// `run` may be called a second time, on a new session.
    pub(crate) fn run<T>(
        &mut self,
        shapes: &[&[usize]],
        mut run: impl FnMut(&mut Session) -> Result<T>,
    ) -> Result<T> {
        self.run_with_input(shapes, |session, _| run(session))
    }

    /// Like [`run`](Self::run), with the reusable input tensor that belongs to
    /// the session. It is `None` until `run` fills it, and again whenever the
    /// session is new.
    pub(crate) fn run_with_input<T>(
        &mut self,
        shapes: &[&[usize]],
        mut run: impl FnMut(&mut Session, &mut Option<SessionInput>) -> Result<T>,
    ) -> Result<T> {
        let mut run = |open: &mut SessionWithInput| run(&mut open.session, &mut open.input);
        match &self.trt {
            Some(source) => self.cached.run(
                &source.cache_entry,
                shapes,
                |entry| {
                    commit_tensorrt_session(&source.model_path, source.device_id, entry)
                        .map(SessionWithInput::new)
                },
                run,
            ),
            None => run(self
                .cached
                .session
                .as_mut()
                .context("session is not open")?),
        }
    }
}

fn create_trt_cache_entry(entry: &Path) -> Result<()> {
    std::fs::create_dir_all(entry)
        .with_context(|| format!("failed to create TRT cache entry: {}", entry.display()))
}

/// `<entry>.<suffix>`, next to `entry`.
fn trt_cache_sibling(entry: &Path, suffix: &str) -> PathBuf {
    let mut name = entry.file_name().map(OsString::from).unwrap_or_default();
    name.push(format!(".{suffix}"));
    entry.with_file_name(name)
}

/// The TensorRT EP fails session creation with "TensorRT EP could not
/// deserialize engine from cache: <path>" when a cached engine is unusable.
fn is_engine_load_error(error: &anyhow::Error) -> bool {
    format!("{error:#}").contains("deserialize engine")
}

/// Whether a run failed because of the cached engine. For dynamic input shapes
/// the TensorRT EP of ONNX Runtime 1.23 reports an engine it cannot
/// deserialize as "TensorRT EP Failed to Build Engine."; a build that fails is
/// "failed to create engine from network".
fn is_trt_run_cache_error(error: &anyhow::Error) -> bool {
    const CACHE_ERRORS: &[&str] = &[
        "deserialize engine",
        "failed to build engine",
        "deserializeprofile",
        "could not build execution context",
        "failed to create context",
    ];
    let message = format!("{error:#}").to_ascii_lowercase();
    !message.contains("out of memory") && CACHE_ERRORS.iter().any(|text| message.contains(text))
}

/// The engine and profile files the TensorRT EP keeps directly in `entry`.
fn trt_cache_files(entry: &Path) -> std::io::Result<Vec<PathBuf>> {
    let mut files = Vec::new();
    for file in std::fs::read_dir(entry)? {
        let path = file?.path();
        if path
            .extension()
            .is_some_and(|extension| extension == "engine" || extension == "profile")
        {
            files.push(path);
        }
    }
    Ok(files)
}

/// Whether `entry` holds an engine. A profile alone, left by a build that
/// stopped before writing its engine, is not a cache to load.
fn has_trt_cache_files(entry: &Path) -> bool {
    trt_cache_files(entry).is_ok_and(|files| {
        files.iter().any(|file| {
            file.extension()
                .is_some_and(|extension| extension == "engine")
        })
    })
}

/// Name, length and modification time of each engine and profile file.
type TrtCacheSnapshot = Vec<(PathBuf, u64, SystemTime)>;

fn trt_cache_snapshot(entry: &Path) -> Result<TrtCacheSnapshot> {
    let snapshot = || -> std::io::Result<TrtCacheSnapshot> {
        let mut files = Vec::new();
        for path in trt_cache_files(entry)? {
            let metadata = std::fs::metadata(&path)?;
            files.push((path, metadata.len(), metadata.modified()?));
        }
        files.sort();
        Ok(files)
    };
    snapshot().with_context(|| format!("failed to read TRT cache entry: {}", entry.display()))
}

fn remove_trt_cache_files(entry: &Path) -> Result<()> {
    for file in trt_cache_files(entry)? {
        std::fs::remove_file(&file)
            .with_context(|| format!("failed to remove {}", file.display()))?;
    }
    Ok(())
}

/// Marks `entry` as being written. The marker is next to the entry, which
/// holds only the files of the TensorRT EP.
fn mark_trt_build(entry: &Path) -> Result<()> {
    let marker = trt_cache_sibling(entry, "building");
    std::fs::File::create(&marker)
        .with_context(|| format!("failed to create {}", marker.display()))?;
    Ok(())
}

fn unmark_trt_build(entry: &Path) {
    let marker = trt_cache_sibling(entry, "building");
    match std::fs::remove_file(&marker) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => warn!(
            marker = %marker.display(),
            %error,
            "Failed to remove the TensorRT build marker; the engine will be built again"
        ),
        _ => {}
    }
}

/// Whether a run that was writing `entry` never finished, or failed halfway.
/// The caller holds the lock of the entry, so no such run is still going.
fn trt_build_was_interrupted(entry: &Path) -> bool {
    trt_cache_sibling(entry, "building").exists()
}

/// Moves `entry` aside and removes its marker.
fn discard_interrupted_trt_build(entry: &Path) -> Result<()> {
    warn!(
        entry = %entry.display(),
        "A TensorRT engine build was interrupted; discarding its cache entry"
    );
    if std::fs::read_dir(entry).is_ok_and(|mut files| files.next().is_some()) {
        set_aside_trt_cache_entry(entry)?;
    }
    let marker = trt_cache_sibling(entry, "building");
    std::fs::remove_file(&marker).with_context(|| format!("failed to remove {}", marker.display()))
}

/// How often a wait for the lock of a cache entry checks for a cancel.
const TRT_CACHE_LOCK_POLL: Duration = Duration::from_millis(50);

/// Takes the lock of `entry`, waiting while another session holds it. The
/// wait, and the moment after the lock is taken, return
/// [`crate::node::WorkflowCancelled`] once `cancellation` fires.
fn lock_trt_cache_entry(
    entry: &Path,
    cancellation: &Option<watch::Receiver<bool>>,
) -> Result<crate::file_lock::FileLock> {
    let lock_path = trt_cache_sibling(entry, "lock");
    if let Some(parent) = lock_path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        std::fs::create_dir_all(parent).with_context(|| {
            format!("failed to create TRT cache directory: {}", parent.display())
        })?;
    }
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&lock_path)
        .with_context(|| format!("failed to open TRT cache lock: {}", lock_path.display()))?;
    let mut waiting = false;
    loop {
        check_cancelled_rx(cancellation)?;
        match lock.try_lock() {
            Ok(()) => break,
            Err(std::fs::TryLockError::WouldBlock) => {
                if !waiting {
                    waiting = true;
                    info!(
                        entry = %entry.display(),
                        "Waiting for another session to finish opening or building this TensorRT engine"
                    );
                }
                thread::sleep(TRT_CACHE_LOCK_POLL);
            }
            Err(std::fs::TryLockError::Error(error)) => {
                return Err(error).with_context(|| {
                    format!("failed to lock TRT cache entry: {}", lock_path.display())
                });
            }
        }
    }
    let lock = crate::file_lock::FileLock::new(lock);
    // A cancel that came during a long wait stops before a session is
    // created or a run starts a build.
    check_cancelled_rx(cancellation)?;
    Ok(lock)
}

fn set_aside_trt_cache_entry(entry: &Path) -> Result<()> {
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis());
    // The caller holds the lock of the entry, so a free name stays free.
    let mut broken = trt_cache_sibling(entry, &format!("broken-{millis}"));
    let mut attempt = 0;
    while broken.exists() {
        attempt += 1;
        broken = trt_cache_sibling(entry, &format!("broken-{millis}-{attempt}"));
    }
    std::fs::rename(entry, &broken).with_context(|| {
        format!(
            "failed to move unusable TRT cache entry {} aside",
            entry.display()
        )
    })?;
    warn!(
        entry = %entry.display(),
        moved_to = %broken.display(),
        "Moved unusable TensorRT engine cache aside"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use ort::memory::AllocationDevice;
    use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
    use std::sync::Arc;

    #[test]
    fn output_memory_info_when_cuda_pinned_uses_cpu_output_memory() {
        // Given: output tensors produced by a CUDA execution provider.

        // When: the pinned output memory contract is selected.
        let (device, memory_type) = output_memory_contract(true);

        // Then: ONNX Runtime receives CUDA-pinned host memory.
        assert_eq!(device, AllocationDevice::CUDA_PINNED);
        assert_eq!(memory_type, MemoryType::CPUOutput);
    }

    #[test]
    fn output_memory_info_when_cpu_fallback_uses_default_cpu_memory() {
        // Given: a session that fell back to the CPU execution provider.

        // When: the fallback output memory contract is selected.
        let (device, memory_type) = output_memory_contract(false);

        // Then: output binding remains CPU-compatible.
        assert_eq!(device, AllocationDevice::CPU);
        assert_eq!(memory_type, MemoryType::Default);
    }

    #[test]
    #[ignore]
    fn inference_output_memory_info_when_session_is_cpu_only_uses_cpu() {
        // Given: a real ONNX Runtime session with environment execution providers disabled.
        let mut builder = Session::builder(ort_environment().expect("create environment"))
            .expect("create session builder");
        builder = builder
            .with_no_environment_execution_providers()
            .expect("disable environment execution providers");
        let model_path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../models/RealESRGAN_x4plus_anime_6B.onnx");
        let session = builder
            .commit_from_file(model_path)
            .expect("create CPU-only session");

        // When: the session-specific output memory contract is selected.
        let memory = inference_output_memory_info(&session).expect("select output memory");

        // Then: the CPU session does not request a CUDA-pinned allocator.
        assert_eq!(memory.allocation_device(), AllocationDevice::CPU);
        assert_eq!(memory.memory_type(), MemoryType::Default);
    }

    #[test]
    fn test_backend_from_str_lossy() {
        assert_eq!(
            InferenceBackend::from_str_lossy("cuda"),
            InferenceBackend::Cuda
        );
        assert_eq!(
            InferenceBackend::from_str_lossy("CUDA"),
            InferenceBackend::Cuda
        );
        assert_eq!(
            InferenceBackend::from_str_lossy("tensorrt"),
            InferenceBackend::Tensorrt
        );
        assert_eq!(
            InferenceBackend::from_str_lossy("TensorRT"),
            InferenceBackend::Tensorrt
        );
        assert_eq!(
            InferenceBackend::from_str_lossy("trt"),
            InferenceBackend::Tensorrt
        );
        assert_eq!(
            InferenceBackend::from_str_lossy("TRT"),
            InferenceBackend::Tensorrt
        );
        assert_eq!(
            InferenceBackend::from_str_lossy("unknown"),
            InferenceBackend::Cuda
        );
        assert_eq!(InferenceBackend::from_str_lossy(""), InferenceBackend::Cuda);
    }

    #[test]
    fn test_backend_default() {
        assert_eq!(InferenceBackend::default(), InferenceBackend::Cuda);
    }

    #[test]
    fn test_backend_display() {
        assert_eq!(InferenceBackend::Cuda.to_string(), "cuda");
        assert_eq!(InferenceBackend::Tensorrt.to_string(), "tensorrt");
    }

    fn runtime(tensorrt: &str, onnxruntime: &str) -> TrtRuntimeIdentity {
        TrtRuntimeIdentity {
            tensorrt: tensorrt.to_string(),
            onnxruntime: onnxruntime.to_string(),
        }
    }

    #[test]
    fn test_trt_cache_key() {
        let key = trt_cache_key(
            TrtCacheIdentity {
                device_id: 0,
                input_h: 1080,
                input_w: 1920,
                tile: None,
            },
            "abc123",
            &runtime("100900", "a83fc4d58c"),
        );
        assert_eq!(key, "trt-100900_ort-a83fc4d58c_device-0_abc123_1080x1920");
    }

    #[test]
    fn test_trt_cache_key_small_input() {
        let key = trt_cache_key(
            TrtCacheIdentity {
                device_id: 1,
                input_h: 160,
                input_w: 240,
                tile: Some(TrtTileIdentity {
                    tile_size: 64,
                    original_h: 157,
                    original_w: 239,
                }),
            },
            "def456",
            &runtime("100700", "a83fc4d58c"),
        );
        assert_eq!(
            key,
            "trt-100700_ort-a83fc4d58c_device-1_def456_160x240_tile-64_orig-157x239"
        );
    }

    #[test]
    fn trt_cache_key_changes_with_the_tensorrt_or_onnxruntime_build() {
        let identity = TrtCacheIdentity {
            device_id: 0,
            input_h: 1088,
            input_w: 1920,
            tile: None,
        };
        let baseline = trt_cache_key(identity, "model", &runtime("100700", "a83fc4d58c"));

        assert_ne!(
            baseline,
            trt_cache_key(identity, "model", &runtime("100900", "a83fc4d58c"))
        );
        assert_ne!(
            baseline,
            trt_cache_key(identity, "model", &runtime("100700", "5c1b7ccbff"))
        );
    }

    #[test]
    fn onnxruntime_build_identity_uses_the_commit_or_a_hash_of_the_build_info() {
        assert_eq!(
            onnxruntime_build_identity(
                "ORT Build Info: git-branch=HEAD, git-commit-id=a83fc4d58c, build type=Release"
            ),
            "a83fc4d58c"
        );
        let hashed = onnxruntime_build_identity("ORT Build Info: build type=Release");
        assert_eq!(hashed.len(), 12);
        assert!(hashed.chars().all(|c| c.is_ascii_hexdigit()));
        assert_ne!(
            hashed,
            onnxruntime_build_identity("ORT Build Info: build type=Debug")
        );
    }

    #[test]
    #[ignore = "loads the ONNX Runtime and TensorRT libraries"]
    fn trt_runtime_identity_reads_the_loaded_libraries() {
        let runtime = TrtRuntimeIdentity::current();

        assert!(runtime.tensorrt.parse::<i32>().is_ok(), "{runtime:?}");
        assert!(!runtime.onnxruntime.is_empty(), "{runtime:?}");
    }

    fn write_engine(dir: &Path, contents: &str) -> Result<()> {
        std::fs::write(dir.join("model.engine"), contents)?;
        Ok(())
    }

    fn siblings(entry: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(entry.parent().unwrap())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn trt_cache_session_is_opened_on_the_entry_itself() {
        // The TensorRT EP writes the engine at the first run for models with
        // dynamic input shapes, after the session exists, so the session
        // must point at the final entry.
        let temp = tempfile::tempdir().unwrap();
        let entry = temp.path().join("key");
        let mut opened = Vec::new();

        open_trt_cache_entry(&entry, &None, |dir| {
            opened.push(dir.to_path_buf());
            assert!(dir.is_dir(), "the entry must exist before the session");
            write_engine(dir, "engine")
        })
        .expect("open should succeed");

        assert_eq!(opened, vec![entry.clone()]);
        assert_eq!(
            std::fs::read_to_string(entry.join("model.engine")).unwrap(),
            "engine"
        );
        assert_eq!(siblings(&entry), vec!["key", "key.lock"]);
    }

    #[test]
    fn existing_trt_cache_entry_is_loaded_in_place() {
        let temp = tempfile::tempdir().unwrap();
        let entry = temp.path().join("key");
        std::fs::create_dir_all(&entry).unwrap();
        write_engine(&entry, "cached").unwrap();
        let mut opened = Vec::new();

        open_trt_cache_entry(&entry, &None, |dir| {
            opened.push(dir.to_path_buf());
            Ok(())
        })
        .unwrap();

        assert_eq!(opened, vec![entry.clone()]);
    }

    #[test]
    fn undeserializable_trt_cache_entry_is_moved_aside_and_rebuilt_once() {
        let temp = tempfile::tempdir().unwrap();
        let entry = temp.path().join("key");
        std::fs::create_dir_all(&entry).unwrap();
        write_engine(&entry, "stale").unwrap();
        let mut opened = Vec::new();

        open_trt_cache_entry(&entry, &None, |dir| {
            opened.push(dir.to_path_buf());
            if std::fs::read_to_string(dir.join("model.engine")).is_ok_and(|e| e == "stale") {
                anyhow::bail!(
                    "TensorRT EP could not deserialize engine from cache: {}",
                    dir.display()
                );
            }
            write_engine(dir, "rebuilt")
        })
        .expect("the entry should be rebuilt");

        assert_eq!(opened, vec![entry.clone(), entry.clone()]);
        assert_eq!(
            std::fs::read_to_string(entry.join("model.engine")).unwrap(),
            "rebuilt"
        );
        let names = siblings(&entry);
        assert_eq!(names.len(), 3, "{names:?}");
        assert!(names[1].starts_with("key.broken-"), "{names:?}");
        assert_eq!(names[2], "key.lock");
    }

    #[test]
    fn trt_cache_entry_that_stays_undeserializable_is_not_retried_again() {
        let temp = tempfile::tempdir().unwrap();
        let entry = temp.path().join("key");
        std::fs::create_dir_all(&entry).unwrap();
        write_engine(&entry, "stale").unwrap();
        let mut calls = 0;

        open_trt_cache_entry(&entry, &None, |dir| -> Result<()> {
            calls += 1;
            anyhow::bail!(
                "TensorRT EP could not deserialize engine from cache: {}",
                dir.display()
            )
        })
        .expect_err("the second failure must be returned");

        assert_eq!(calls, 2);
    }

    #[test]
    fn other_errors_on_an_existing_trt_cache_entry_keep_it() {
        let temp = tempfile::tempdir().unwrap();
        let entry = temp.path().join("key");
        std::fs::create_dir_all(&entry).unwrap();
        write_engine(&entry, "cached").unwrap();
        let mut calls = 0;

        let error = open_trt_cache_entry(&entry, &None, |_| -> Result<()> {
            calls += 1;
            anyhow::bail!("CUDA out of memory")
        })
        .expect_err("the error must be returned");

        assert_eq!(error.to_string(), "CUDA out of memory");
        assert_eq!(calls, 1);
        assert_eq!(siblings(&entry), vec!["key", "key.lock"]);
    }

    #[test]
    fn concurrent_opens_of_a_trt_cache_entry_take_turns() {
        let temp = tempfile::tempdir().unwrap();
        let entry = temp.path().join("key");
        let builds = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let opening = Arc::new(std::sync::Barrier::new(2));

        // Builds the engine unless it is already in the entry, as the
        // TensorRT EP does for a model with static input shapes.
        let open = |builds: &std::sync::atomic::AtomicUsize, dir: &Path| -> Result<()> {
            if !dir.join("model.engine").exists() {
                builds.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                write_engine(dir, "engine")?;
            }
            Ok(())
        };

        let first = {
            let entry = entry.clone();
            let builds = Arc::clone(&builds);
            let opening = Arc::clone(&opening);
            thread::spawn(move || {
                open_trt_cache_entry(&entry, &None, |dir| {
                    opening.wait();
                    // Hold the lock while the second opener reaches it.
                    thread::sleep(Duration::from_millis(200));
                    open(&builds, dir)
                })
            })
        };
        opening.wait();
        open_trt_cache_entry(&entry, &None, |dir| open(&builds, dir)).unwrap();
        first.join().unwrap().unwrap();

        assert_eq!(builds.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    /// Stands in for a session on the TensorRT EP of ONNX Runtime 1.23 with
    /// dynamic input shapes: the first run reads the cached profile and
    /// engine, and a size outside the known range builds and writes new ones.
    #[derive(Default)]
    struct FakeSession {
        id: usize,
        ranges: Option<[(usize, usize); 2]>,
    }

    #[derive(Default)]
    struct FakeProvider {
        sessions: AtomicUsize,
        runs: AtomicUsize,
        builds: AtomicUsize,
        /// Returned by every build, after part of the engine was written.
        build_error: Option<&'static str>,
    }

    impl FakeProvider {
        fn failing(error: &'static str) -> Self {
            Self {
                build_error: Some(error),
                ..Self::default()
            }
        }

        fn open(&self) -> FakeSession {
            FakeSession {
                id: self.sessions.fetch_add(1, SeqCst),
                ranges: None,
            }
        }

        fn run(&self, session: &mut FakeSession, entry: &Path, size: [usize; 2]) -> Result<usize> {
            self.runs.fetch_add(1, SeqCst);
            let (engine, profile) = (entry.join("m_sm80.engine"), entry.join("m_sm80.profile"));
            if session.ranges.is_none() && engine.exists() && profile.exists() {
                if std::fs::read_to_string(&engine)? != "engine" {
                    bail!("TensorRT EP Failed to Build Engine.");
                }
                session.ranges = Some(serde_json::from_slice(&std::fs::read(&profile)?)?);
            }
            let known = session.ranges.unwrap_or(size.map(|size| (size, size)));
            let wanted = [0, 1].map(|axis| {
                let (min, max) = known[axis];
                (min.min(size[axis]), max.max(size[axis]))
            });
            if session.ranges != Some(wanted) {
                let lock = std::fs::File::open(trt_cache_sibling(entry, "lock"))?;
                assert!(
                    matches!(lock.try_lock(), Err(std::fs::TryLockError::WouldBlock)),
                    "a build must hold the lock"
                );
                self.builds.fetch_add(1, SeqCst);
                std::fs::write(&profile, serde_json::to_vec(&wanted)?)?;
                if let Some(error) = self.build_error {
                    std::fs::write(&engine, "eng")?;
                    bail!("{error}");
                }
                std::fs::write(&engine, "engine")?;
                session.ranges = Some(wanted);
            }
            Ok(session.id)
        }

        fn run_cached(
            &self,
            cached: &mut TrtCachedSession<FakeSession>,
            entry: &Path,
            size: [usize; 2],
        ) -> Result<usize> {
            cached.run(
                entry,
                &[&[1, 3, size[0], size[1]]],
                |_| Ok(self.open()),
                |session| self.run(session, entry, size),
            )
        }

        fn counts(&self) -> (usize, usize, usize) {
            (
                self.sessions.load(SeqCst),
                self.runs.load(SeqCst),
                self.builds.load(SeqCst),
            )
        }
    }

    /// An entry in a temporary directory holding `engine` and its profile.
    fn cached_entry(temp: &tempfile::TempDir, engine: &str, size: usize) -> PathBuf {
        let entry = temp.path().join("key");
        std::fs::create_dir_all(&entry).unwrap();
        std::fs::write(entry.join("m_sm80.engine"), engine).unwrap();
        let ranges = serde_json::to_vec(&[(size, size), (size, size)]).unwrap();
        std::fs::write(entry.join("m_sm80.profile"), ranges).unwrap();
        entry
    }

    #[test]
    fn concurrent_first_runs_build_the_engine_once() {
        let temp = tempfile::tempdir().unwrap();
        let entry = temp.path().join("key");
        let provider = FakeProvider::default();
        let start = std::sync::Barrier::new(2);

        thread::scope(|scope| {
            for _ in 0..2 {
                scope.spawn(|| {
                    let mut cached = TrtCachedSession::new(provider.open());
                    start.wait();
                    cached
                        .run(
                            &entry,
                            &[&[1, 3, 64, 64]],
                            |_| Ok(provider.open()),
                            |session| {
                                // Let the other session reach the lock.
                                thread::sleep(Duration::from_millis(200));
                                provider.run(session, &entry, [64, 64])
                            },
                        )
                        .unwrap();
                });
            }
        });

        assert_eq!(provider.counts(), (2, 2, 1));
        assert_eq!(siblings(&entry), vec!["key", "key.lock"]);
    }

    #[test]
    fn build_interrupted_by_a_crash_is_discarded_at_the_next_run() {
        let temp = tempfile::tempdir().unwrap();
        let entry = temp.path().join("key");
        let provider = FakeProvider::default();
        // The session was open before the crash of the other one.
        let mut survivor = TrtCachedSession::new(provider.open());

        let mut crashing = TrtCachedSession::new(provider.open());
        let crash = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            crashing.run(
                &entry,
                &[&[1, 3, 64, 64]],
                |_| Ok(provider.open()),
                |_| -> Result<()> {
                    std::fs::write(entry.join("m_sm80.engine"), "eng").unwrap();
                    panic!("killed while writing the engine")
                },
            )
        }));
        assert!(crash.is_err());
        assert_eq!(
            siblings(&entry),
            vec!["key", "key.building", "key.lock"],
            "the marker must survive the crash"
        );

        let session = provider
            .run_cached(&mut survivor, &entry, [64, 64])
            .unwrap();

        assert_eq!(session, 2, "the session must be created again");
        assert_eq!(provider.counts(), (3, 1, 1));
        let names = siblings(&entry);
        assert_eq!(names.len(), 3, "{names:?}");
        assert!(names[1].starts_with("key.broken-"), "{names:?}");
        assert_eq!(
            std::fs::read_to_string(temp.path().join(&names[1]).join("m_sm80.engine")).unwrap(),
            "eng"
        );
        assert_eq!(
            std::fs::read_to_string(entry.join("m_sm80.engine")).unwrap(),
            "engine"
        );
    }

    #[test]
    fn interrupted_build_is_discarded_before_a_session_is_opened() {
        let temp = tempfile::tempdir().unwrap();
        let entry = cached_entry(&temp, "eng", 64);
        mark_trt_build(&entry).unwrap();

        open_trt_cache_entry(&entry, &None, |dir| {
            assert!(dir.is_dir());
            assert!(!has_trt_cache_files(dir), "the partial engine must be gone");
            Ok(())
        })
        .unwrap();

        let names = siblings(&entry);
        assert_eq!(names.len(), 3, "{names:?}");
        assert!(names[1].starts_with("key.broken-"), "{names:?}");
    }

    #[test]
    fn interrupted_build_without_files_leaves_nothing_aside() {
        let temp = tempfile::tempdir().unwrap();
        let entry = temp.path().join("key");
        mark_trt_build(&entry).unwrap();

        open_trt_cache_entry(&entry, &None, |_| Ok(())).unwrap();

        assert_eq!(siblings(&entry), vec!["key", "key.lock"]);
    }

    #[test]
    fn corrupt_engine_at_the_first_run_is_moved_aside_and_rebuilt_once() {
        let temp = tempfile::tempdir().unwrap();
        let entry = cached_entry(&temp, "eng", 64);
        let provider = FakeProvider::default();
        let mut cached = TrtCachedSession::new(provider.open());

        let session = provider.run_cached(&mut cached, &entry, [64, 64]).unwrap();

        assert_eq!(session, 1, "the retry must use a new session");
        assert_eq!(provider.counts(), (2, 2, 1));
        assert_eq!(
            std::fs::read_to_string(entry.join("m_sm80.engine")).unwrap(),
            "engine"
        );
        let names = siblings(&entry);
        assert_eq!(names.len(), 3, "{names:?}");
        assert!(names[1].starts_with("key.broken-"), "{names:?}");
        assert_eq!(names[2], "key.lock");
    }

    #[test]
    fn failed_rebuild_of_a_corrupt_engine_is_not_retried_again() {
        let temp = tempfile::tempdir().unwrap();
        let entry = cached_entry(&temp, "eng", 64);
        let provider = FakeProvider::failing("TensorRT EP Failed to Build Engine.");
        let mut cached = TrtCachedSession::new(provider.open());

        provider
            .run_cached(&mut cached, &entry, [64, 64])
            .expect_err("the second failure must be returned");

        assert_eq!(provider.counts(), (2, 2, 1));
        assert!(!has_trt_cache_files(&entry));
        assert!(!trt_cache_sibling(&entry, "building").exists());
    }

    #[test]
    fn failed_build_on_an_empty_entry_is_not_retried_and_leaves_no_files() {
        for error in [
            "TensorRT EP Failed to Build Engine.",
            "TensorRT EP failed to create engine from network.",
            "CUDA out of memory",
        ] {
            let temp = tempfile::tempdir().unwrap();
            let entry = temp.path().join("key");
            let provider = FakeProvider::failing(error);
            let mut cached = TrtCachedSession::new(provider.open());

            let returned = provider
                .run_cached(&mut cached, &entry, [64, 64])
                .expect_err("the error must be returned");

            assert_eq!(returned.to_string(), error);
            assert_eq!(provider.counts(), (1, 1, 1), "{error}");
            assert!(!has_trt_cache_files(&entry), "{error}");
            assert_eq!(siblings(&entry), vec!["key", "key.lock"], "{error}");
        }
    }

    #[test]
    fn out_of_memory_on_a_warm_entry_keeps_it() {
        let temp = tempfile::tempdir().unwrap();
        let entry = cached_entry(&temp, "engine", 64);
        let provider = FakeProvider::default();
        let mut cached = TrtCachedSession::new(provider.open());

        cached
            .run(
                &entry,
                &[&[1, 3, 64, 64]],
                |_| Ok(provider.open()),
                |_| -> Result<()> { bail!("failed to create context: out of memory") },
            )
            .expect_err("the error must be returned");

        assert_eq!(provider.counts(), (1, 0, 0));
        assert!(has_trt_cache_files(&entry));
        assert_eq!(siblings(&entry), vec!["key", "key.lock"]);
    }

    #[test]
    fn tile_shapes_lock_the_entry_only_while_they_widen_the_range() {
        let temp = tempfile::tempdir().unwrap();
        let entry = temp.path().join("key");
        let provider = FakeProvider::default();
        let mut cached = TrtCachedSession::new(provider.open());
        let lock_path = trt_cache_sibling(&entry, "lock");

        // Interior, right-edge, bottom-edge and corner tiles of two frames.
        let tiles = [[320, 320], [320, 208], [232, 320], [232, 208]];
        let mut locked = Vec::new();
        for size in tiles.into_iter().chain(tiles) {
            provider.run_cached(&mut cached, &entry, size).unwrap();
            // Taking the lock creates the file again.
            locked.push(std::fs::remove_file(&lock_path).is_ok());
        }

        assert_eq!(
            locked,
            [true, true, true, false, false, false, false, false]
        );
        assert_eq!(provider.counts(), (1, 8, 3));
        assert_eq!(siblings(&entry), vec!["key"]);

        // A later session loads the widened engine without building.
        let mut next = TrtCachedSession::new(provider.open());
        for size in tiles {
            provider.run_cached(&mut next, &entry, size).unwrap();
        }
        assert_eq!(provider.counts(), (2, 12, 3));
    }

    #[test]
    fn runs_mark_the_entry_only_when_they_write_it() {
        let temp = tempfile::tempdir().unwrap();
        let entry = cached_entry(&temp, "engine", 64);
        let marker = trt_cache_sibling(&entry, "building");
        let provider = FakeProvider::default();
        let mut cached = TrtCachedSession::new(provider.open());
        let mut marked_during = |size: usize| {
            cached
                .run(
                    &entry,
                    &[&[1, 3, size, size]],
                    |_| Ok(provider.open()),
                    |session| {
                        provider.run(session, &entry, [size, size])?;
                        Ok(marker.exists())
                    },
                )
                .unwrap()
        };

        // An entry from before the marker existed is loaded as it is.
        assert!(!marked_during(64));
        assert!(marked_during(128));
        assert!(!marked_during(96));

        assert_eq!(provider.counts(), (1, 3, 1));
        assert_eq!(siblings(&entry), vec!["key", "key.lock"]);
    }

    #[test]
    fn profile_without_an_engine_is_built_under_the_marker() {
        let temp = tempfile::tempdir().unwrap();
        let entry = temp.path().join("key");
        std::fs::create_dir_all(&entry).unwrap();
        std::fs::write(entry.join("m_sm80.profile"), "[[64,64],[64,64]]").unwrap();
        let marker = trt_cache_sibling(&entry, "building");
        let provider = FakeProvider::default();
        let mut cached = TrtCachedSession::new(provider.open());

        let marked = cached
            .run(
                &entry,
                &[&[1, 3, 64, 64]],
                |_| Ok(provider.open()),
                |session| {
                    provider.run(session, &entry, [64, 64])?;
                    Ok(marker.exists())
                },
            )
            .unwrap();

        assert!(
            marked,
            "a profile alone is no engine: the build must be marked"
        );
        assert_eq!(siblings(&entry), vec!["key", "key.lock"]);
        assert!(entry.join("m_sm80.engine").exists());
    }

    #[test]
    fn failed_first_run_that_changed_the_cache_is_discarded_at_the_next_run() {
        let temp = tempfile::tempdir().unwrap();
        let entry = cached_entry(&temp, "engine", 64);
        let provider = FakeProvider::default();
        let mut cached = TrtCachedSession::new(provider.open());
        let fail_first_run = |cached: &mut TrtCachedSession<FakeSession>, write: bool| {
            cached
                .run(
                    &entry,
                    &[&[1, 3, 64, 64]],
                    |_| Ok(provider.open()),
                    |_| -> Result<()> {
                        if write {
                            std::fs::write(entry.join("m_sm80.engine"), "partial")?;
                        }
                        bail!("CUDA failure 700: an illegal memory access was encountered")
                    },
                )
                .expect_err("the run error must be returned");
        };

        // A failure that wrote nothing keeps the cached engine as it is.
        fail_first_run(&mut cached, false);
        assert_eq!(siblings(&entry), vec!["key", "key.lock"]);

        fail_first_run(&mut cached, true);
        assert_eq!(siblings(&entry), vec!["key", "key.building", "key.lock"]);

        let session = provider.run_cached(&mut cached, &entry, [64, 64]).unwrap();
        assert_eq!(session, 1, "the session must be created again");
        assert_eq!(provider.counts(), (2, 1, 1));
        let names = siblings(&entry);
        assert_eq!(names.len(), 3, "{names:?}");
        assert!(names[1].starts_with("key.broken-"), "{names:?}");
        assert_eq!(
            std::fs::read_to_string(entry.join("m_sm80.engine")).unwrap(),
            "engine"
        );
    }

    #[test]
    fn waiting_for_a_locked_entry_stops_when_cancelled() {
        let temp = tempfile::tempdir().unwrap();
        let entry = temp.path().join("key");
        let holder = lock_trt_cache_entry(&entry, &None).unwrap();
        let (cancel, rx) = watch::channel(false);
        let cancellation = Some(rx);

        let (waited, error) = thread::scope(|scope| {
            let waiter = scope.spawn(|| {
                let started = Instant::now();
                let error = open_trt_cache_entry(&entry, &cancellation, |_| -> Result<()> {
                    panic!("no session may be created after a cancel")
                })
                .expect_err("the wait must stop");
                (started.elapsed(), error)
            });
            thread::sleep(Duration::from_millis(150));
            cancel.send(true).unwrap();
            waiter.join().unwrap()
        });
        assert!(crate::node::is_cancellation(&error), "{error:#}");
        assert!(waited < Duration::from_secs(5), "{waited:?}");

        // Runs of a session stop the same way, before the run starts.
        let provider = FakeProvider::default();
        let mut cached = TrtCachedSession::new(provider.open());
        cached.cancellation = cancellation.clone();
        let error = provider
            .run_cached(&mut cached, &entry, [64, 64])
            .expect_err("a cancelled run must not start");
        assert!(crate::node::is_cancellation(&error), "{error:#}");
        assert_eq!(provider.counts(), (1, 0, 0));
        drop(holder);
    }

    #[test]
    fn model_hash_reads_regular_files_in_chunks() {
        let temp = tempfile::tempdir().unwrap();
        let model = temp.path().join("model.onnx");
        let bytes: Vec<u8> = (0..200_000_u32).map(|i| (i % 251) as u8).collect();
        std::fs::write(&model, &bytes).unwrap();
        assert_eq!(
            hash_model_file(&model, &None).unwrap(),
            hex::encode(Sha256::digest(&bytes))
        );

        let (_cancel, rx) = watch::channel(true);
        let error = hash_model_file(&model, &Some(rx)).expect_err("cancelled");
        assert!(crate::node::is_cancellation(&error), "{error:#}");
    }

    // Unix filesystems keep the file sparse; NTFS would write 4 GiB.
    #[cfg(unix)]
    #[test]
    fn model_hash_rejects_oversized_files_before_reading() {
        let temp = tempfile::tempdir().unwrap();
        let model = temp.path().join("huge.onnx");
        // Sparse: no data is written.
        std::fs::File::create(&model)
            .unwrap()
            .set_len(MAX_HASHED_MODEL_BYTES + 1)
            .unwrap();
        let error = hash_model_file(&model, &None).expect_err("too large");
        assert!(error.to_string().contains("larger than"), "{error:#}");
    }

    #[cfg(unix)]
    #[test]
    fn model_hash_rejects_special_files_without_blocking() {
        let temp = tempfile::tempdir().unwrap();
        let fifo = temp.path().join("model.fifo");
        let fifo_name = std::ffi::CString::new(fifo.as_os_str().as_encoded_bytes()).unwrap();
        // SAFETY: mkfifo only reads the NUL-terminated path.
        assert_eq!(unsafe { libc::mkfifo(fifo_name.as_ptr(), 0o600) }, 0);

        for path in [fifo.as_path(), Path::new("/dev/zero"), temp.path()] {
            let (done, result) = channel();
            let owned = path.to_path_buf();
            // A FIFO without a writer blocks a plain open forever.
            thread::spawn(move || {
                let _ = done.send(hash_model_file(&owned, &None));
            });
            let error = result
                .recv_timeout(Duration::from_secs(5))
                .unwrap_or_else(|_| panic!("hashing {} blocked", path.display()))
                .expect_err("a special file must be rejected");
            assert!(
                error.to_string().contains("not a regular file"),
                "{}: {error:#}",
                path.display()
            );
        }
    }

    #[test]
    fn session_is_dropped_before_its_replacement_is_created() {
        struct Tracked<'a>(&'a AtomicUsize);
        impl Drop for Tracked<'_> {
            fn drop(&mut self) {
                self.0.fetch_sub(1, SeqCst);
            }
        }
        let temp = tempfile::tempdir().unwrap();
        let entry = cached_entry(&temp, "eng", 64);
        let alive = AtomicUsize::new(1);
        let mut cached = TrtCachedSession::new(Tracked(&alive));

        cached
            .run(
                &entry,
                &[&[1, 3, 64, 64]],
                |_| {
                    assert_eq!(alive.fetch_add(1, SeqCst), 0);
                    Ok(Tracked(&alive))
                },
                |_| {
                    if has_trt_cache_files(&entry) {
                        bail!("TensorRT EP Failed to Build Engine.");
                    }
                    Ok(())
                },
            )
            .unwrap();
    }

    #[test]
    fn failed_widening_that_wrote_nothing_keeps_the_cache() {
        let temp = tempfile::tempdir().unwrap();
        let entry = cached_entry(&temp, "engine", 64);
        let provider = FakeProvider::default();
        let mut cached = TrtCachedSession::new(provider.open());
        provider.run_cached(&mut cached, &entry, [64, 64]).unwrap();

        // The session has used the cache, so even a repeated failure with a
        // message of a corrupt engine is not the fault of the cache.
        for _ in 0..2 {
            let mut runs = 0;
            cached
                .run(
                    &entry,
                    &[&[1, 3, 128, 128]],
                    |_| Ok(provider.open()),
                    |_| -> Result<()> {
                        runs += 1;
                        bail!("TensorRT EP failed to deserialize engine.")
                    },
                )
                .expect_err("the build error must be returned");
            assert_eq!(runs, 1, "a failed build must not be retried");
            assert_eq!(siblings(&entry), vec!["key", "key.lock"]);
            assert_eq!(
                std::fs::read_to_string(entry.join("m_sm80.engine")).unwrap(),
                "engine"
            );
        }

        // The provider may read the cache again after a failed build, so this
        // run takes the lock although its size is known.
        std::fs::remove_file(trt_cache_sibling(&entry, "lock")).unwrap();
        provider.run_cached(&mut cached, &entry, [64, 64]).unwrap();
        assert_eq!(siblings(&entry), vec!["key", "key.lock"]);
        assert_eq!(provider.counts(), (1, 2, 0));
    }

    #[test]
    fn failed_widening_that_wrote_the_cache_is_discarded_at_the_next_run() {
        for file in ["m_sm80.engine", "m_sm80.profile"] {
            let temp = tempfile::tempdir().unwrap();
            let entry = cached_entry(&temp, "engine", 64);
            let provider = FakeProvider::default();
            let mut cached = TrtCachedSession::new(provider.open());
            provider.run_cached(&mut cached, &entry, [64, 64]).unwrap();

            cached
                .run(
                    &entry,
                    &[&[1, 3, 128, 128]],
                    |_| Ok(provider.open()),
                    |_| -> Result<()> {
                        std::fs::write(entry.join(file), "partial")?;
                        bail!("TensorRT EP failed to create context.")
                    },
                )
                .expect_err("the build error must be returned");
            assert_eq!(
                siblings(&entry),
                vec!["key", "key.building", "key.lock"],
                "{file}"
            );
            assert_eq!(provider.counts(), (1, 1, 0), "{file}");

            let session = provider
                .run_cached(&mut cached, &entry, [128, 128])
                .unwrap();

            assert_eq!(session, 1, "the session must be created again");
            assert_eq!(provider.counts(), (2, 2, 1), "{file}");
            let names = siblings(&entry);
            assert_eq!(names.len(), 3, "{names:?}");
            assert!(names[1].starts_with("key.broken-"), "{names:?}");
            assert_eq!(
                std::fs::read_to_string(entry.join("m_sm80.engine")).unwrap(),
                "engine"
            );
        }
    }

    /// Records whether the entry was still in place when it was dropped.
    struct DropProbe<'a> {
        engine: PathBuf,
        dropped_in_place: &'a AtomicUsize,
    }

    impl Drop for DropProbe<'_> {
        fn drop(&mut self) {
            if self.engine.exists() {
                self.dropped_in_place.fetch_add(1, SeqCst);
            }
        }
    }

    #[test]
    fn session_is_dropped_before_its_entry_is_moved_aside() {
        for interrupted in [false, true] {
            let temp = tempfile::tempdir().unwrap();
            let entry = cached_entry(&temp, "eng", 64);
            if interrupted {
                mark_trt_build(&entry).unwrap();
            }
            let dropped_in_place = AtomicUsize::new(0);
            let mut cached = TrtCachedSession::new(DropProbe {
                engine: entry.join("m_sm80.engine"),
                dropped_in_place: &dropped_in_place,
            });

            cached
                .run(
                    &entry,
                    &[&[1, 3, 64, 64]],
                    |_| bail!("no session"),
                    |_| -> Result<()> { bail!("TensorRT EP Failed to Build Engine.") },
                )
                .expect_err("the session error must be returned");

            assert_eq!(dropped_in_place.load(SeqCst), 1, "{interrupted}");
            assert!(!has_trt_cache_files(&entry), "{interrupted}");
            assert!(cached.session.is_none(), "{interrupted}");
            assert!(cached.warmed_bounds.is_none(), "{interrupted}");
        }
    }

    #[test]
    fn session_is_not_reused_when_its_entry_cannot_be_moved_aside() {
        let temp = tempfile::tempdir().unwrap();
        let entry = cached_entry(&temp, "eng", 64);
        let provider = FakeProvider::default();
        let mut cached = TrtCachedSession::new(provider.open());

        cached
            .run(
                &entry,
                &[&[1, 3, 64, 64]],
                |_| Ok(provider.open()),
                |_| -> Result<()> {
                    std::fs::remove_dir_all(&entry)?;
                    bail!("TensorRT EP Failed to Build Engine.")
                },
            )
            .expect_err("the rename error must be returned");

        assert!(cached.session.is_none());
        assert_eq!(
            provider.run_cached(&mut cached, &entry, [64, 64]).unwrap(),
            1
        );
    }

    #[test]
    fn bounds_of_a_different_structure_are_replaced() {
        let mut bounds = None;
        widen_bounds(&mut bounds, &[&[1, 64]]);
        widen_bounds(&mut bounds, &[&[1, 32]]);
        assert_eq!(bounds, Some(vec![vec![(1, 1), (32, 64)]]));

        // Another rank, then another number of inputs.
        widen_bounds(&mut bounds, &[&[1, 3, 64]]);
        assert_eq!(bounds, Some(vec![vec![(1, 1), (3, 3), (64, 64)]]));
        widen_bounds(&mut bounds, &[&[1, 3, 32], &[1]]);
        assert_eq!(
            bounds,
            Some(vec![vec![(1, 1), (3, 3), (32, 32)], vec![(1, 1)]])
        );
    }

    #[test]
    fn entries_moved_aside_in_the_same_millisecond_are_all_kept() {
        let temp = tempfile::tempdir().unwrap();
        for _ in 0..50 {
            let entry = cached_entry(&temp, "eng", 64);
            set_aside_trt_cache_entry(&entry).unwrap();
        }
        assert_eq!(std::fs::read_dir(temp.path()).unwrap().count(), 50);
    }

    #[test]
    fn session_that_could_not_be_created_again_is_created_at_the_next_run() {
        let temp = tempfile::tempdir().unwrap();
        let entry = cached_entry(&temp, "eng", 64);
        let provider = FakeProvider::default();
        let mut cached = TrtCachedSession::new(provider.open());

        cached
            .run(
                &entry,
                &[&[1, 3, 64, 64]],
                |_| bail!("no session"),
                |session| provider.run(session, &entry, [64, 64]),
            )
            .expect_err("the session error must be returned");
        assert!(!trt_cache_sibling(&entry, "building").exists());

        provider.run_cached(&mut cached, &entry, [64, 64]).unwrap();
        assert_eq!(provider.counts(), (2, 2, 1));
    }

    #[test]
    fn run_cache_errors_are_the_ones_of_an_unusable_engine() {
        let is_cache_error = |message: &str| is_trt_run_cache_error(&anyhow!("{message}"));

        for message in [
            "TensorRT EP Failed to Build Engine.",
            "TensorRT EP could not deserialize engine from cache: key.engine",
            "TensorRT EP could not build execution context for fused node: n",
            "TensorRT EP failed to create context.",
            "DeserializeProfileV2 failed",
        ] {
            assert!(is_cache_error(message), "{message}");
        }
        for message in [
            "TensorRT EP failed to create engine from network.",
            "TensorRT EP execution context enqueue failed.",
            "TensorRT EP failed to create context: CUDA Out Of Memory",
        ] {
            assert!(!is_cache_error(message), "{message}");
        }
    }

    #[test]
    fn session_without_a_cache_entry_does_not_use_the_cache_root() {
        // Recovery moves the whole entry aside, and the root holds the
        // entries of all models.
        let config = SessionConfig {
            model_path: Path::new("model.onnx"),
            backend: &InferenceBackend::Tensorrt,
            trt_cache_dir: None,
            device_id: 0,
            cancellation: None,
        };
        assert_eq!(config.trt_cache_entry(), Path::new("trt_cache/unkeyed"));
    }

    #[test]
    #[ignore = "needs a GPU with TensorRT and the RIFE model"]
    fn truncated_engine_is_rebuilt_by_the_tensorrt_provider() {
        let temp = tempfile::tempdir().unwrap();
        let entry = temp.path().join("key");
        let model_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../models/rife_v4.26.onnx");
        let config = SessionConfig {
            model_path: &model_path,
            backend: &InferenceBackend::Tensorrt,
            trt_cache_dir: Some(&entry),
            device_id: 0,
            cancellation: None,
        };
        let shape = [1_usize, 7, 64, 64];
        let infer = |session: &mut ManagedSession| {
            session.run_with_input(&[&shape], |session, input| {
                // Pinned memory of the session, as the interpolation stage
                // uses, so replacing the session has to release it.
                if input.is_none() {
                    let allocator =
                        pinned_input_allocator(session).context("no pinned allocator")?;
                    *input = Some(SessionInput {
                        tensor: Tensor::new(&allocator, shape)?,
                        _allocator: Some(allocator),
                    });
                }
                let tensor = &mut input.as_mut().context("no input")?.tensor;
                tensor.try_extract_tensor_mut::<f32>()?.1.fill(0.5);
                let outputs = session.run(ort::inputs!["input" => &*tensor])?;
                Ok(outputs["output"].try_extract_tensor::<f32>()?.1.to_vec())
            })
        };
        let open = || ManagedSession::new(build_session(&config).unwrap(), &config);

        let built = infer(&mut open()).unwrap();
        let engine = trt_cache_files(&entry)
            .unwrap()
            .into_iter()
            .find(|path| path.extension().is_some_and(|ext| ext == "engine"))
            .expect("the first run must write an engine");
        let size = std::fs::metadata(&engine).unwrap().len();
        let file = std::fs::File::options().write(true).open(&engine).unwrap();
        file.set_len(size / 2).unwrap();

        let rebuilt = infer(&mut open()).unwrap();

        assert_eq!(built.len(), rebuilt.len());
        assert!(std::fs::metadata(&engine).unwrap().len() > size / 2);
        let names = siblings(&entry);
        assert_eq!(names.len(), 3, "{names:?}");
        assert!(names[1].starts_with("key.broken-"), "{names:?}");
    }

    #[test]
    fn test_resolve_trt_cache_dir_with_key() {
        let base = PathBuf::from("trt_cache");
        let resolved = resolve_trt_cache_dir(&base, Some("8.0_abc_1080x1920"));
        assert_eq!(resolved, PathBuf::from("trt_cache/8.0_abc_1080x1920"));
    }

    #[test]
    fn test_resolve_trt_cache_dir_without_key() {
        let base = PathBuf::from("trt_cache");
        let resolved = resolve_trt_cache_dir(&base, None);
        assert_eq!(resolved, PathBuf::from("trt_cache"));
    }

    #[test]
    fn trt_cache_namespace_when_model_device_or_shape_changes_is_isolated() {
        // Given: two model files and one TensorRT cache root.
        let temp = tempfile::tempdir().expect("create temporary cache fixture");
        let model_a = temp.path().join("model-a.onnx");
        let model_b = temp.path().join("model-b.onnx");
        std::fs::write(&model_a, b"model-a").expect("write first model fixture");
        std::fs::write(&model_b, b"model-b").expect("write second model fixture");

        // When: cache namespaces are resolved for different models, devices, and shapes.
        let base = temp.path().join("trt-cache");
        let baseline_identity = TrtCacheIdentity {
            device_id: 0,
            input_h: 1088,
            input_w: 1920,
            tile: None,
        };
        let runtime = runtime("100900", "a83fc4d58c");
        let baseline = model_trt_cache_dir(&base, &model_a, baseline_identity, &runtime, &None)
            .expect("resolve baseline namespace");
        let same = model_trt_cache_dir(&base, &model_a, baseline_identity, &runtime, &None)
            .expect("resolve matching namespace");
        let other_model = model_trt_cache_dir(&base, &model_b, baseline_identity, &runtime, &None)
            .expect("resolve model namespace");
        let other_device = model_trt_cache_dir(
            &base,
            &model_a,
            TrtCacheIdentity {
                device_id: 1,
                ..baseline_identity
            },
            &runtime,
            &None,
        )
        .expect("resolve device namespace");
        let other_shape = model_trt_cache_dir(
            &base,
            &model_a,
            TrtCacheIdentity {
                input_h: 2176,
                input_w: 3840,
                ..baseline_identity
            },
            &runtime,
            &None,
        )
        .expect("resolve shape namespace");

        // Then: identical sessions reuse one directory and incompatible sessions do not.
        assert_eq!(baseline, same);
        assert_ne!(baseline, other_model);
        assert_ne!(baseline, other_device);
        assert_ne!(baseline, other_shape);
        assert_eq!(baseline.parent(), Some(base.as_path()));
    }

    #[test]
    fn read_device_id_defaults_to_zero_and_rejects_invalid_ids() {
        let device = |value: PortData| HashMap::from([("device_id".to_string(), value)]);

        assert_eq!(read_device_id(&HashMap::new()).unwrap(), 0);
        assert_eq!(read_device_id(&device(PortData::Int(1))).unwrap(), 1);
        for invalid in [
            PortData::Int(-1),
            PortData::Int(i64::from(i32::MAX) + 1),
            PortData::Str("1".to_string()),
        ] {
            read_device_id(&device(invalid)).expect_err("invalid device_id must be rejected");
        }
    }

    #[test]
    fn test_session_config_tensorrt() {
        let trt_cache_dir = std::env::temp_dir().join("trt_cache");
        let config = SessionConfig {
            model_path: Path::new("model.onnx"),
            backend: &InferenceBackend::Tensorrt,
            trt_cache_dir: Some(trt_cache_dir.as_path()),
            device_id: 0,
            cancellation: None,
        };
        assert_eq!(config.backend, &InferenceBackend::Tensorrt);
        assert_eq!(config.trt_cache_dir.unwrap(), trt_cache_dir.as_path());
    }
}
