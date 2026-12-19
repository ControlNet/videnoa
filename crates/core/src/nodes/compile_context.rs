use std::cell::{Cell, OnceCell, RefCell};
use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use anyhow::{anyhow, bail, Context, Result};
use petgraph::stable_graph::NodeIndex;

use crate::compile::{resolve_video_topology, CompileContext, DecoderResult};
use crate::frame_pool::FramePool;
use crate::graph::PipelineGraph;
use crate::node::{ExecutionContext, FrameProcessor, Node, PortDefinition, StagedOutputHook};
use crate::registry::NodeRegistry;
use crate::streaming_executor::{FrameInterpolator, FrameSink, PipelineStage};
use crate::types::{Frame, PortData, PortType};

use crate::nodes::backend::{
    model_trt_cache_dir, read_device_id, InferenceBackend, TrtCacheIdentity, TrtRuntimeIdentity,
    TrtTileIdentity,
};
use crate::nodes::frame_interpolation::{
    read_multiplier, FrameInterpolationNode, FrameInterpolationPostprocess, ModelFormat,
};
use crate::nodes::rescale::rescaled_dimensions;
use crate::nodes::resize::{read_dimension as read_resize_dimension, ResizeAlgorithm};
use crate::nodes::super_res::{SuperResNode, SuperResOutputMode, SuperResPostprocess};
use crate::nodes::video_input::{
    ensure_regular_file, extract_metadata, fps_to_rational, run_ffprobe_unless_cancelled,
    VideoDecoder, JOB_PROBE_TIMEOUT,
};
use crate::nodes::video_output::{
    compatible_pixel_format, default_pixel_format_for_codec, optional_positive_dimension,
    EncoderConfig, OutputScale, VideoEncoder,
};

/// Processing node types the video job pipeline can compile.
const SUPPORTED_VIDEO_PROCESSING_NODES: [&str; 4] =
    ["SuperResolution", "FrameInterpolation", "Resize", "Rescale"];

fn is_output_scale_node(node_type: &str) -> bool {
    matches!(node_type, "Resize" | "Rescale")
}

/// Check the processing nodes between VideoInput and VideoOutput, in order.
///
/// Resize/Rescale are compiled into the encoder's FFmpeg scale filter, so they
/// can only appear after every frame-processing stage.
pub fn validate_video_processing_chain(node_types: &[&str]) -> Result<()> {
    let mut output_scale_node: Option<&str> = None;
    for &node_type in node_types {
        if !SUPPORTED_VIDEO_PROCESSING_NODES.contains(&node_type) {
            bail!(
                "processing node '{node_type}' is not supported in video jobs; \
                 use SuperResolution, FrameInterpolation, Resize or Rescale"
            );
        }
        if is_output_scale_node(node_type) {
            output_scale_node = Some(node_type);
        } else if let Some(scale_node) = output_scale_node {
            bail!(
                "'{node_type}' cannot follow '{scale_node}': Resize/Rescale must be the last \
                 processing nodes before VideoOutput"
            );
        }
    }
    Ok(())
}

/// The input files and claimed outputs of one batch of jobs, shared by its
/// jobs. Each job of a batch runs the same workflow on a different input, so
/// an output path that does not depend on the input (or that a computed path
/// happens to repeat) would make one job write over a file another job of the
/// batch reads or writes.
#[derive(Debug, Default)]
pub struct BatchOutputClaims {
    /// Each input as given and as [`path_identity`].
    inputs: Vec<(PathBuf, PathBuf)>,
    /// The [`path_identity`] of each claimed output, and the job that claimed it.
    outputs: std::sync::Mutex<HashMap<PathBuf, String>>,
}

impl BatchOutputClaims {
    pub fn new(inputs: impl IntoIterator<Item = PathBuf>) -> Self {
        Self {
            inputs: inputs
                .into_iter()
                .map(|path| {
                    let identity = path_identity(&path);
                    (path, identity)
                })
                .collect(),
            outputs: std::sync::Mutex::default(),
        }
    }

    /// Records that job `owner` writes `output`. Fails when `output` is an
    /// input of the batch or the output of another job in it; claiming the
    /// same output again for the same job succeeds.
    pub fn claim(&self, owner: &str, output: &Path) -> Result<()> {
        let identity = path_identity(output);
        if self.inputs.iter().any(|(input, input_identity)| {
            *input_identity == identity || same_file::is_same_file(input, output).unwrap_or(false)
        }) {
            bail!(
                "output {} is an input of the same batch; choose a different output path",
                output.display()
            );
        }
        let mut outputs = self
            .outputs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match outputs.get(&identity) {
            Some(claimed_by) if claimed_by != owner => bail!(
                "output {} is also the output of another job in the same batch; \
                 make the output path depend on the input",
                output.display()
            ),
            Some(_) => {}
            None => {
                outputs.insert(identity, owner.to_owned());
            }
        }
        Ok(())
    }
}

/// What two paths of a batch are compared by: absolute (a relative path is
/// taken from the working directory, as a job opens it), with the symlinks and
/// short names of its deepest existing ancestor resolved, and case-folded on
/// Windows and macOS, whose file systems usually ignore case.
fn path_identity(path: &Path) -> PathBuf {
    let absolute = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    let resolved = canonicalize_existing_ancestor(&absolute);
    // `canonicalize` gives `\\?\C:\...` on Windows, `absolute` gives `C:\...`.
    let resolved = dunce::simplified(&resolved).to_path_buf();
    if cfg!(any(windows, target_os = "macos")) {
        PathBuf::from(resolved.to_string_lossy().to_lowercase())
    } else {
        resolved
    }
}

/// Canonicalizes the deepest existing ancestor of `path` and re-appends the
/// non-existent tail components in order, so Windows 8.3 short names and
/// symlinked ancestors resolve identically before and after subdirectories are
/// created.
fn canonicalize_existing_ancestor(path: &Path) -> PathBuf {
    let mut missing = Vec::new();
    let mut cursor = path;
    loop {
        if let Ok(mut resolved) = cursor.canonicalize() {
            for component in missing.into_iter().rev() {
                resolved.push(component);
            }
            return resolved;
        }
        let mut components = cursor.components();
        let Some(tail) = components.next_back() else {
            return path.to_path_buf();
        };
        let parent = components.as_path();
        if parent.as_os_str().is_empty() {
            return path.to_path_buf();
        }
        match tail {
            Component::Normal(part) => missing.push(part),
            Component::ParentDir => missing.push(tail.as_os_str()),
            _ => return path.to_path_buf(),
        }
        cursor = parent;
    }
}

/// Node types `create_decoder` accepts as the VideoFrames source.
const SUPPORTED_VIDEO_SOURCE_NODES: [&str; 1] = ["VideoInput"];
/// Node types `create_encoder` accepts as the VideoFrames sink.
const SUPPORTED_VIDEO_SINK_NODES: [&str; 1] = ["VideoOutput"];

/// Reject video job graphs that `compile_graph` with a `VideoCompileContext`
/// would reject, before any job is queued: a non-linear frame chain, several
/// sources or sinks, endpoints that cannot produce or consume frames,
/// frame-chain nodes missing required params, and unsupported processing nodes.
pub fn validate_video_workflow(graph: &PipelineGraph, registry: &NodeRegistry) -> Result<()> {
    if !graph.has_video_frames_edges() {
        return Ok(());
    }

    let execution_order = graph.execution_order()?;
    let topology = resolve_video_topology(graph, &execution_order)?;
    validate_video_endpoint(graph, registry, topology.source, VideoEndpoint::Source)?;
    validate_video_endpoint(graph, registry, topology.sink, VideoEndpoint::Sink)?;
    graph.validate_frame_chain_inputs(registry)?;

    let node_types: Vec<&str> = topology
        .processing
        .iter()
        .map(|&node_idx| graph.node(node_idx).node_type.as_str())
        .collect();
    validate_video_processing_chain(&node_types)
}

#[derive(Clone, Copy)]
enum VideoEndpoint {
    Source,
    Sink,
}

/// The chain must start at a node that decodes frames and end at one that
/// encodes them. Besides the built-in types, a node whose own port definitions
/// declare a VideoFrames port in that direction (custom registries) qualifies.
fn validate_video_endpoint(
    graph: &PipelineGraph,
    registry: &NodeRegistry,
    node_idx: NodeIndex,
    endpoint: VideoEndpoint,
) -> Result<()> {
    let instance = graph.node(node_idx);
    let node_type = instance.node_type.as_str();
    let (supported, role, verb, expected) = match endpoint {
        VideoEndpoint::Source => (
            SUPPORTED_VIDEO_SOURCE_NODES.as_slice(),
            "source",
            "produces",
            "start the frame chain at a VideoInput node",
        ),
        VideoEndpoint::Sink => (
            SUPPORTED_VIDEO_SINK_NODES.as_slice(),
            "sink",
            "consumes",
            "end the frame chain at a VideoOutput node",
        ),
    };
    if supported.contains(&node_type) {
        return Ok(());
    }

    let node = registry
        .create(node_type, instance.params.clone())
        .with_context(|| {
            format!(
                "failed to instantiate node '{}' of type '{}'",
                instance.id, node_type
            )
        })?;
    let ports = match endpoint {
        VideoEndpoint::Source => node.output_ports(),
        VideoEndpoint::Sink => node.input_ports(),
    };
    if ports
        .iter()
        .any(|port| port.port_type == PortType::VideoFrames)
    {
        return Ok(());
    }

    bail!(
        "node '{}' of type '{node_type}' cannot be the VideoFrames {role}: it {verb} no frames; {expected}",
        instance.id
    )
}

/// Raw pipe bit depth for frames decoded from a source of `source_bit_depth`.
fn pipe_bit_depth_for_source(source_bit_depth: u8) -> u8 {
    if source_bit_depth > 8 {
        16
    } else {
        8
    }
}

fn is_420_pixel_format(pixel_format: &str) -> bool {
    pixel_format.contains("420") || matches!(pixel_format, "p010le" | "nv12")
}

#[cfg(all(test, target_os = "linux", target_env = "gnu"))]
#[path = "compile_context_memory_tests.rs"]
mod memory_tests;

pub struct VideoCompileContext {
    output_width: Cell<u32>,
    output_height: Cell<u32>,
    output_fps_num: Cell<u32>,
    output_fps_den: Cell<u32>,
    total_output_frames: Cell<Option<u64>>,
    previous_node_type: RefCell<Option<String>>,
    accumulated_stages: RefCell<Vec<PipelineStage>>,
    source_path: RefCell<Option<PathBuf>>,
    source_start_time: Cell<Option<f64>>,
    pending_superres_emit_tensor: RefCell<Option<Arc<AtomicBool>>>,
    pending_superres_direct_rgb: RefCell<Option<Arc<AtomicBool>>>,
    previous_superres_fp16: Cell<bool>,
    previous_superres_tile_size: Cell<u32>,
    pending_fi_emit_tensor: RefCell<Option<Arc<AtomicBool>>>,
    /// Trailing Resize/Rescale nodes, applied by the encoder after `output_width/height`.
    output_scales: RefCell<Vec<OutputScale>>,
    /// The job whose staged output files encoders create; see
    /// [`EncoderConfig::staging_owner`].
    staging_owner: Option<String>,
    /// Hook invoked before/as staged output files are created.
    staged_output_hook: RefCell<Option<StagedOutputHook>>,
    /// The batch this context's job belongs to, whose outputs it claims.
    batch_outputs: Option<Arc<BatchOutputClaims>>,
    /// Bit depth of the frames reaching the encoder (8 or 16).
    pipe_bit_depth: Cell<u8>,
    trt_cache_dir: PathBuf,
    /// Frame buffers shared by the decoder, pooled stages and encoder of a job.
    frame_pool: Arc<FramePool>,
    /// Cancellation of the execution being compiled, checked before each
    /// model load (every inference lane loads its own session).
    cancellation: RefCell<Option<tokio::sync::watch::Receiver<bool>>>,
    /// Runtime part of the TensorRT cache key, detected on first use.
    trt_runtime: OnceCell<TrtRuntimeIdentity>,
}

impl Drop for VideoCompileContext {
    fn drop(&mut self) {
        // Compilation can fail while the context still owns initialized stages.
        // Drop their sessions and buffers before asking the allocator to reclaim pages.
        self.accumulated_stages.get_mut().clear();
        self.frame_pool.clear();

        // Repeated inference jobs leave GiB of freed buffers in glibc's thread
        // arenas. Return those pages at the job boundary, outside the frame loop.
        #[cfg(all(target_os = "linux", target_env = "gnu"))]
        // SAFETY: malloc_trim is thread-safe and only releases unused allocator pages.
        unsafe {
            libc::malloc_trim(0);
        }
    }
}

/// Largest output width or height a SuperResolution stage may produce at
/// compile time, matching `MAX_RESCALED_SIDE` in `nodes/rescale.rs`.
const MAX_SUPERRES_OUTPUT_SIDE: u32 = 16384;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SuperResDimensions {
    input_width: u32,
    input_height: u32,
    output_width: u32,
    output_height: u32,
}

impl SuperResDimensions {
    fn new(input_width: u32, input_height: u32, scale: u32) -> Result<Self> {
        if input_width == 0 || input_height == 0 {
            bail!("output resolution is not initialized");
        }
        if scale == 0 {
            bail!("scale must be positive, got 0");
        }
        let output_width = u64::from(input_width) * u64::from(scale);
        let output_height = u64::from(input_height) * u64::from(scale);
        if output_width > u64::from(MAX_SUPERRES_OUTPUT_SIDE)
            || output_height > u64::from(MAX_SUPERRES_OUTPUT_SIDE)
        {
            bail!(
                "SuperResolution output dimensions {output_width}x{output_height} \
                 from {input_width}x{input_height} at scale {scale} exceed \
                 {MAX_SUPERRES_OUTPUT_SIDE} pixels per side"
            );
        }
        Ok(Self {
            input_width,
            input_height,
            output_width: output_width as u32,
            output_height: output_height as u32,
        })
    }
}

impl VideoCompileContext {
    fn encoder_config(
        &self,
        inputs: &HashMap<String, PortData>,
        outputs: &HashMap<String, PortData>,
    ) -> Result<EncoderConfig> {
        let decoder_source_path = self.source_path.borrow().clone();
        let source_path = match inputs.get("source_path") {
            Some(PortData::Path(path)) => path.clone(),
            Some(_) => bail!("VideoOutput input 'source_path' must be Path"),
            None => decoder_source_path
                .clone()
                .ok_or_else(|| anyhow!("source path is unavailable in compile context"))?,
        };
        let source_start_time = if decoder_source_path.as_ref() == Some(&source_path) {
            self.source_start_time.get()
        } else {
            None
        };

        let output_path = match outputs.get("output_path") {
            Some(PortData::Path(path)) => path.clone(),
            Some(_) => bail!("VideoOutput output 'output_path' must be Path"),
            None => bail!("VideoOutput output 'output_path' is missing"),
        };
        if same_file::is_same_file(&source_path, &output_path).unwrap_or(false)
            || decoder_source_path.as_ref().is_some_and(|decoder_source| {
                same_file::is_same_file(decoder_source, &output_path).unwrap_or(false)
            })
        {
            bail!(
                "output {} is a source file; choose a different output path",
                output_path.display()
            );
        }
        if let Some(claims) = &self.batch_outputs {
            claims.claim(
                self.staging_owner.as_deref().unwrap_or_default(),
                &output_path,
            )?;
        }

        let codec = match inputs.get("codec") {
            Some(PortData::Str(value)) => value.clone(),
            _ => "libx265".to_string(),
        };
        let crf = match inputs.get("crf") {
            Some(PortData::Int(value)) => *value,
            _ => 18,
        };
        let requested_pixel_format = match inputs.get("pixel_format") {
            Some(PortData::Str(value)) => value.as_str(),
            _ => default_pixel_format_for_codec(&codec),
        };
        let pixel_format = compatible_pixel_format(&codec, requested_pixel_format).to_string();
        let cq_value = match inputs.get("cq_value") {
            Some(PortData::Int(value)) => Some(*value),
            _ => None,
        };
        let nvenc_preset = match inputs.get("nvenc_preset") {
            Some(PortData::Str(value)) => Some(value.clone()),
            _ => None,
        };
        let x265_preset = match inputs.get("x265_preset") {
            Some(PortData::Str(value)) => Some(value.clone()),
            _ => None,
        };

        let width = self.output_width.get();
        let height = self.output_height.get();
        if width == 0 || height == 0 {
            bail!("output resolution is not initialized");
        }

        let mut output_scales = self.output_scales.borrow().clone();
        match (
            optional_positive_dimension(inputs, "width")?,
            optional_positive_dimension(inputs, "height")?,
        ) {
            (Some(output_width), Some(output_height)) => {
                if (output_width, output_height) != self.scaled_output_dimensions() {
                    output_scales.push(OutputScale {
                        width: output_width,
                        height: output_height,
                        algorithm: ResizeAlgorithm::Lanczos,
                    });
                }
            }
            (None, None) => {}
            _ => bail!("VideoOutput: set both width and height, or neither"),
        }
        let (final_width, final_height) = output_scales
            .last()
            .map_or((width, height), |scale| (scale.width, scale.height));
        if is_420_pixel_format(&pixel_format) && (final_width % 2 != 0 || final_height % 2 != 0) {
            bail!(
                "output size {final_width}x{final_height} must have even width and height for \
                 pixel format {pixel_format}"
            );
        }

        Ok(EncoderConfig {
            source_path,
            output_path,
            codec,
            crf,
            pixel_format,
            width,
            height,
            fps: self.output_fps_string(),
            bit_depth: self.pipe_bit_depth.get(),
            cq_value,
            nvenc_preset,
            x265_preset,
            output_scales,
            staging_owner: self.staging_owner.clone(),
            staged_output_hook: self.staged_output_hook.borrow().clone(),
            source_start_time,
        })
    }

    pub fn new(trt_cache_dir: PathBuf) -> Self {
        Self {
            output_width: Cell::new(0),
            output_height: Cell::new(0),
            output_fps_num: Cell::new(24000),
            output_fps_den: Cell::new(1001),
            total_output_frames: Cell::new(None),
            previous_node_type: RefCell::new(None),
            accumulated_stages: RefCell::new(Vec::new()),
            source_path: RefCell::new(None),
            source_start_time: Cell::new(None),
            pending_superres_emit_tensor: RefCell::new(None),
            pending_superres_direct_rgb: RefCell::new(None),
            previous_superres_fp16: Cell::new(false),
            previous_superres_tile_size: Cell::new(0),
            pending_fi_emit_tensor: RefCell::new(None),
            output_scales: RefCell::new(Vec::new()),
            staging_owner: None,
            staged_output_hook: RefCell::new(None),
            batch_outputs: None,
            pipe_bit_depth: Cell::new(8),
            trt_cache_dir,
            frame_pool: FramePool::shared(),
            cancellation: RefCell::new(None),
            trt_runtime: OnceCell::new(),
        }
    }

    /// Names the job whose output files this context's encoders stage.
    pub fn with_staging_owner(mut self, owner: impl Into<String>) -> Self {
        self.staging_owner = Some(owner.into());
        self
    }

    /// Makes encoders claim their output in `claims`, the batch of the job
    /// named by [`Self::with_staging_owner`], before writing anything.
    pub fn with_batch_outputs(mut self, claims: Arc<BatchOutputClaims>) -> Self {
        self.batch_outputs = Some(claims);
        self
    }

    /// Registers a callback invoked before/as encoders create staged files.
    pub fn with_staged_output_hook(self, hook: StagedOutputHook) -> Self {
        self.staged_output_hook.replace(Some(hook));
        self
    }

    /// The context nodes initialised by this compile context execute under.
    fn node_execution_context(&self) -> ExecutionContext {
        ExecutionContext {
            cancellation: self.cancellation.borrow().clone(),
            staged_output_hook: self.staged_output_hook.borrow().clone(),
            ..ExecutionContext::default()
        }
    }

    /// Directory where TensorRT engines are cached for this context.
    pub fn trt_cache_dir(&self) -> &Path {
        &self.trt_cache_dir
    }

    /// Resolution after the trailing Resize/Rescale nodes compiled so far.
    fn scaled_output_dimensions(&self) -> (u32, u32) {
        self.output_scales.borrow().last().map_or(
            (self.output_width.get(), self.output_height.get()),
            |scale| (scale.width, scale.height),
        )
    }

    fn push_output_scale(&self, node_type: &str, inputs: &HashMap<String, PortData>) -> Result<()> {
        let (current_width, current_height) = self.scaled_output_dimensions();
        if current_width == 0 || current_height == 0 {
            bail!("output resolution is not initialized");
        }

        let (width, height) = if node_type == "Resize" {
            (
                read_resize_dimension(inputs, "width")?,
                read_resize_dimension(inputs, "height")?,
            )
        } else {
            let scale_factor = match inputs.get("scale_factor") {
                Some(PortData::Float(value)) if *value > 0.0 => *value,
                Some(PortData::Float(value)) => {
                    bail!("scale_factor must be positive, got {value}")
                }
                Some(_) => bail!("scale_factor must be a Float"),
                None => bail!("scale_factor is required"),
            };
            rescaled_dimensions(current_width, current_height, scale_factor)?
        };
        let algorithm = match inputs.get("algorithm") {
            Some(PortData::Str(value)) => ResizeAlgorithm::from_str_lossy(value),
            _ => ResizeAlgorithm::Lanczos,
        };

        self.output_scales.borrow_mut().push(OutputScale {
            width,
            height,
            algorithm,
        });
        Ok(())
    }

    pub(crate) fn create_preview_superres(
        &self,
        inputs: &HashMap<String, PortData>,
        width: u32,
        height: u32,
    ) -> Result<SuperResNode> {
        let scale = read_positive_u32(inputs, "scale", 4)?;
        let dimensions = SuperResDimensions::new(width, height, scale)?;
        self.create_superres_node(inputs, dimensions)
    }

    fn create_superres_node(
        &self,
        inputs: &HashMap<String, PortData>,
        dimensions: SuperResDimensions,
    ) -> Result<SuperResNode> {
        let mut node = SuperResNode::new();
        if let Some(cache_dir) = self.resolve_trt_cache_dir_for_dimensions(
            inputs,
            4,
            dimensions.input_width,
            dimensions.input_height,
        )? {
            node.set_trt_cache_dir(cache_dir);
        }
        let exec_ctx = self.node_execution_context();
        exec_ctx.check_cancelled()?;
        node.execute(inputs, &exec_ctx)
            .context("failed to initialize SuperResolution node")?;
        exec_ctx.check_cancelled()?;
        Ok(node)
    }

    fn create_fi_node(&self, inputs: &HashMap<String, PortData>) -> Result<FrameInterpolationNode> {
        let mut node = FrameInterpolationNode::new();
        if let Some(cache_dir) = self.resolve_trt_cache_dir(inputs, 32)? {
            node.set_trt_cache_dir(cache_dir);
        }
        let exec_ctx = self.node_execution_context();
        exec_ctx.check_cancelled()?;
        node.execute(inputs, &exec_ctx)
            .context("failed to initialize FrameInterpolation node")?;
        exec_ctx.check_cancelled()?;
        Ok(node)
    }

    fn resolve_trt_cache_dir(
        &self,
        inputs: &HashMap<String, PortData>,
        alignment: usize,
    ) -> Result<Option<PathBuf>> {
        self.resolve_trt_cache_dir_for_dimensions(
            inputs,
            alignment,
            self.output_width.get(),
            self.output_height.get(),
        )
    }

    fn resolve_trt_cache_dir_for_dimensions(
        &self,
        inputs: &HashMap<String, PortData>,
        alignment: usize,
        input_width: u32,
        input_height: u32,
    ) -> Result<Option<PathBuf>> {
        let backend = match inputs.get("backend") {
            Some(PortData::Str(value)) => InferenceBackend::from_str_lossy(value),
            _ => InferenceBackend::Cuda,
        };
        if backend != InferenceBackend::Tensorrt {
            return Ok(None);
        }

        let model_path = match inputs.get("model_path") {
            Some(PortData::Path(path)) => path,
            Some(_) => bail!("model_path must be a Path"),
            None => bail!("model_path is required"),
        };
        let original_h = usize::try_from(input_height).context("video height exceeds usize")?;
        let original_w = usize::try_from(input_width).context("video width exceeds usize")?;
        let input_h = aligned_dimension(input_height, alignment)?;
        let input_w = aligned_dimension(input_width, alignment)?;
        let tile = match inputs.get("tile_size") {
            Some(PortData::Int(value)) => {
                let value = usize::try_from(*value).context("tile_size must be non-negative")?;
                (value > 0).then_some(TrtTileIdentity {
                    tile_size: value,
                    original_h,
                    original_w,
                })
            }
            Some(_) => bail!("tile_size must be an Int"),
            None => None,
        };
        let identity = TrtCacheIdentity {
            device_id: usize::try_from(read_device_id(inputs)?)
                .context("device_id exceeds usize")?,
            input_h,
            input_w,
            tile,
        };
        let runtime = self
            .trt_runtime
            .get_or_init(|| TrtRuntimeIdentity::current().clone());
        // Hashing reads the whole model, which can be slow on network storage.
        let cancellation = self.cancellation.borrow().clone();
        crate::node::check_cancelled_rx(&cancellation)?;
        model_trt_cache_dir(
            &self.trt_cache_dir,
            model_path,
            identity,
            runtime,
            &cancellation,
        )
        .map(Some)
    }

    fn create_superres_stages(
        &self,
        inputs: &HashMap<String, PortData>,
    ) -> Result<Vec<PipelineStage>> {
        let scale = read_positive_u32(inputs, "scale", 4)?;
        let dimensions =
            SuperResDimensions::new(self.output_width.get(), self.output_height.get(), scale)?;
        let node = self.create_superres_node(inputs, dimensions)?;
        let num_workers = node.num_workers();
        let is_fp16_model = node.is_fp16();
        let tile_size = node.tile_size();

        let fi_to_sr =
            should_enable_fi_to_sr_passthrough(self.previous_node_type.borrow().as_deref());
        if fi_to_sr {
            if let Some(emit_tensor) = self.pending_fi_emit_tensor.borrow().as_ref() {
                emit_tensor.store(true, Ordering::Relaxed);
            }
        }

        let emit_tensor = Arc::new(AtomicBool::new(false));
        let direct_rgb = Arc::new(AtomicBool::new(false));
        self.pending_superres_emit_tensor
            .replace(Some(Arc::clone(&emit_tensor)));
        self.pending_superres_direct_rgb
            .replace(Some(Arc::clone(&direct_rgb)));
        self.previous_superres_fp16.set(is_fp16_model);
        self.previous_superres_tile_size.set(tile_size);
        self.pending_fi_emit_tensor.replace(None);

        if should_use_superres_micro_stages(is_fp16_model, tile_size) {
            let mut micro = node
                .into_micro_stages()
                .ok_or_else(|| anyhow!("failed to build SuperResolution micro-stages"))?;
            micro.set_frame_pool(&self.frame_pool);
            let mut inference_lanes: Vec<Box<dyn FrameProcessor>> = Vec::new();
            inference_lanes
                .try_reserve_exact(num_workers)
                .context("failed to reserve SuperResolution inference lanes")?;
            micro.inference.set_direct_rgb_flag(Arc::clone(&direct_rgb));
            inference_lanes.push(Box::new(micro.inference));
            for lane_index in 1..num_workers {
                let worker = self
                    .create_superres_node(inputs, dimensions)
                    .with_context(|| {
                        format!(
                            "failed to initialize SuperResolution inference lane {}",
                            lane_index + 1
                        )
                    })?;
                if worker.is_fp16() != is_fp16_model || worker.tile_size() != tile_size {
                    bail!(
                        "SuperResolution inference lane {} detected incompatible model settings",
                        lane_index + 1
                    );
                }
                let mut worker_micro = worker.into_micro_stages().ok_or_else(|| {
                    anyhow!(
                        "failed to build SuperResolution inference lane {}",
                        lane_index + 1
                    )
                })?;
                worker_micro
                    .inference
                    .set_direct_rgb_flag(Arc::clone(&direct_rgb));
                worker_micro
                    .inference
                    .set_frame_pool(Arc::clone(&self.frame_pool));
                inference_lanes.push(Box::new(worker_micro.inference));
            }
            self.accumulated_stages
                .borrow_mut()
                .push(PipelineStage::Processor(Box::new(micro.preprocess)));
            self.accumulated_stages
                .borrow_mut()
                .push(ordered_processor_stage(inference_lanes)?);
            self.accumulated_stages
                .borrow_mut()
                .push(PipelineStage::Processor(Box::new(
                    SuperResPostprocessStage {
                        inner: micro.postprocess,
                        emit_tensor,
                    },
                )));
        } else {
            let mut worker_lanes: Vec<Box<dyn FrameProcessor>> = Vec::new();
            worker_lanes
                .try_reserve_exact(num_workers)
                .context("failed to reserve SuperResolution worker lanes")?;
            worker_lanes.push(Box::new(SuperResSingleStage {
                inner: node,
                emit_tensor: Arc::clone(&emit_tensor),
            }));
            for lane_index in 1..num_workers {
                let worker = self
                    .create_superres_node(inputs, dimensions)
                    .with_context(|| {
                        format!(
                            "failed to initialize SuperResolution worker lane {}",
                            lane_index + 1
                        )
                    })?;
                if worker.is_fp16() != is_fp16_model || worker.tile_size() != tile_size {
                    bail!(
                        "SuperResolution worker lane {} detected incompatible model settings",
                        lane_index + 1
                    );
                }
                worker_lanes.push(Box::new(SuperResSingleStage {
                    inner: worker,
                    emit_tensor: Arc::clone(&emit_tensor),
                }));
            }
            self.accumulated_stages
                .borrow_mut()
                .push(ordered_processor_stage(worker_lanes)?);
        }

        self.output_width.set(dimensions.output_width);
        self.output_height.set(dimensions.output_height);
        self.pipe_bit_depth.set(8);

        self.previous_node_type
            .replace(Some("SuperResolution".to_string()));
        Ok(take_stages(&self.accumulated_stages))
    }

    fn create_fi_stages(&self, inputs: &HashMap<String, PortData>) -> Result<Vec<PipelineStage>> {
        // Checked before the model loads, which can mean a TensorRT build.
        let multiplier = read_multiplier(inputs)?;
        let node = self.create_fi_node(inputs)?;
        let model_format = node.model_format();
        let num_workers = node.num_workers();
        let use_parallel_inference = should_use_parallel_fi(num_workers, model_format);

        self.output_fps_num
            .set(self.output_fps_num.get().saturating_mul(multiplier));
        if let Some(total) = self.total_output_frames.get() {
            self.total_output_frames
                .set(Some(interpolated_frame_count(total, multiplier)));
        }

        let sr_to_fi = should_enable_sr_to_fi_passthrough(
            self.previous_node_type.borrow().as_deref(),
            self.previous_superres_fp16.get(),
        );

        match superres_output_mode(
            self.previous_superres_fp16.get(),
            self.previous_superres_tile_size.get(),
            sr_to_fi,
        ) {
            SuperResOutputMode::TensorF16 => {
                if let Some(emit_tensor) = self.pending_superres_emit_tensor.borrow().as_ref() {
                    emit_tensor.store(true, Ordering::Relaxed);
                }
            }
            SuperResOutputMode::PostprocessRgb | SuperResOutputMode::DirectRgb => {}
        }

        let fi_emit_tensor = Arc::new(AtomicBool::new(false));
        self.pending_fi_emit_tensor
            .replace(Some(Arc::clone(&fi_emit_tensor)));

        if should_use_fi_micro_stages(model_format, sr_to_fi) {
            let mut micro = node
                .into_micro_stages()
                .ok_or_else(|| anyhow!("failed to build FrameInterpolation micro-stages"))?;
            micro.set_frame_pool(&self.frame_pool);
            self.accumulated_stages
                .borrow_mut()
                .push(PipelineStage::Processor(Box::new(micro.preprocess)));
            let mut inference_lanes: Vec<Box<dyn FrameInterpolator>> = Vec::new();
            inference_lanes
                .try_reserve_exact(num_workers)
                .context("failed to reserve FrameInterpolation inference lanes")?;
            inference_lanes.push(Box::new(micro.inference));
            for lane_index in 1..num_workers {
                let worker = self.create_fi_node(inputs).with_context(|| {
                    format!(
                        "failed to initialize FrameInterpolation inference lane {}",
                        lane_index + 1
                    )
                })?;
                if worker.model_format() != model_format {
                    bail!(
                        "FrameInterpolation inference lane {} detected a different model format",
                        lane_index + 1
                    );
                }
                let mut worker_micro = worker.into_micro_stages().ok_or_else(|| {
                    anyhow!(
                        "failed to build FrameInterpolation inference lane {}",
                        lane_index + 1
                    )
                })?;
                worker_micro
                    .inference
                    .set_frame_pool(Arc::clone(&self.frame_pool));
                inference_lanes.push(Box::new(worker_micro.inference));
            }
            self.accumulated_stages
                .borrow_mut()
                .push(ordered_interpolator_stage(inference_lanes)?);
            micro.postprocess.emit_tensor = fi_emit_tensor.load(Ordering::Relaxed);
            self.accumulated_stages
                .borrow_mut()
                .push(PipelineStage::Processor(Box::new(FIPostprocessStage {
                    inner: micro.postprocess,
                    emit_tensor: fi_emit_tensor,
                })));
        } else {
            let mut worker_lanes: Vec<Box<dyn FrameInterpolator>> = Vec::new();
            worker_lanes
                .try_reserve_exact(num_workers)
                .context("failed to reserve FrameInterpolation worker lanes")?;
            let mut primary = node;
            if use_parallel_inference {
                primary.disable_pair_cache();
            }
            worker_lanes.push(Box::new(FISingleStage {
                inner: primary,
                emit_tensor: Arc::clone(&fi_emit_tensor),
            }));
            for lane_index in 1..num_workers {
                let mut worker = self.create_fi_node(inputs).with_context(|| {
                    format!(
                        "failed to initialize FrameInterpolation worker lane {}",
                        lane_index + 1
                    )
                })?;
                if worker.model_format() != model_format {
                    bail!(
                        "FrameInterpolation worker lane {} detected a different model format",
                        lane_index + 1
                    );
                }
                worker.disable_pair_cache();
                worker_lanes.push(Box::new(FISingleStage {
                    inner: worker,
                    emit_tensor: Arc::clone(&fi_emit_tensor),
                }));
            }
            self.accumulated_stages
                .borrow_mut()
                .push(ordered_interpolator_stage(worker_lanes)?);
        }

        self.pending_superres_emit_tensor.replace(None);
        self.pending_superres_direct_rgb.replace(None);
        self.previous_superres_fp16.set(false);
        self.previous_superres_tile_size.set(0);
        self.pipe_bit_depth.set(8);
        self.previous_node_type
            .replace(Some("FrameInterpolation".to_string()));
        Ok(take_stages(&self.accumulated_stages))
    }

    fn output_fps_string(&self) -> String {
        let num = self.output_fps_num.get().max(1);
        let den = self.output_fps_den.get().max(1);
        format!("{num}/{den}")
    }
}

impl Default for VideoCompileContext {
    fn default() -> Self {
        Self::new(PathBuf::from("trt_cache"))
    }
}

impl CompileContext for VideoCompileContext {
    fn create_decoder(
        &self,
        node: &mut dyn Node,
        outputs: &HashMap<String, PortData>,
    ) -> DecoderResult {
        if node.node_type() != "video_input" && node.node_type() != "VideoInput" {
            bail!(
                "expected VideoInput source node, got '{}'",
                node.node_type()
            );
        }

        let source_path = match outputs.get("source_path") {
            Some(PortData::Path(path)) => path.clone(),
            Some(_) => bail!("VideoInput output 'source_path' must be Path"),
            None => bail!("VideoInput output 'source_path' is missing"),
        };

        ensure_regular_file(&source_path)?;
        let cancellation = self.cancellation.borrow().clone();
        let probe = run_ffprobe_unless_cancelled(&source_path, JOB_PROBE_TIMEOUT, &cancellation)
            .context("failed to probe input video")?;
        let (video_info, _metadata) =
            extract_metadata(&probe, &source_path).context("failed to parse input metadata")?;

        let (fps_num, fps_den) = fps_to_rational(video_info.fps);
        let total_frames = estimate_total_frames(
            &source_path,
            video_info.stream_index,
            video_info.fps,
            &cancellation,
        )?;

        let mut decoder = VideoDecoder::new(&source_path, &video_info, Some("none"))
            .context("failed to create video decoder")?;
        decoder.set_frame_pool(Arc::clone(&self.frame_pool));

        self.source_path.replace(Some(source_path));
        self.source_start_time.set(video_info.format_start_time);
        self.output_width.set(video_info.width);
        self.output_height.set(video_info.height);
        self.output_fps_num.set(fps_num);
        self.output_fps_den.set(fps_den);
        self.total_output_frames.set(total_frames);
        self.previous_node_type.replace(None);
        self.pending_superres_emit_tensor.replace(None);
        self.pending_superres_direct_rgb.replace(None);
        self.previous_superres_fp16.set(false);
        self.previous_superres_tile_size.set(0);
        self.pending_fi_emit_tensor.replace(None);
        self.output_scales.borrow_mut().clear();
        self.pipe_bit_depth
            .set(pipe_bit_depth_for_source(video_info.bit_depth));

        Ok((Box::new(decoder), total_frames))
    }

    fn create_encoder(
        &self,
        node: &mut dyn Node,
        inputs: &HashMap<String, PortData>,
        outputs: &HashMap<String, PortData>,
    ) -> Result<Box<dyn FrameSink>> {
        if node.node_type() != "video_output" && node.node_type() != "VideoOutput" {
            bail!("expected VideoOutput sink node, got '{}'", node.node_type());
        }

        match superres_output_mode(
            self.previous_superres_fp16.get(),
            self.previous_superres_tile_size.get(),
            false,
        ) {
            SuperResOutputMode::DirectRgb => {
                if let Some(direct_rgb) = self.pending_superres_direct_rgb.borrow().as_ref() {
                    direct_rgb.store(true, Ordering::Relaxed);
                }
            }
            SuperResOutputMode::PostprocessRgb | SuperResOutputMode::TensorF16 => {}
        }

        let config = self.encoder_config(inputs, outputs)?;

        let mut encoder = VideoEncoder::new(&config).context("failed to create video encoder")?;
        encoder.set_frame_pool(Arc::clone(&self.frame_pool));
        Ok(Box::new(encoder))
    }

    fn create_processor(
        &self,
        node: Box<dyn Node>,
        inputs: &HashMap<String, PortData>,
    ) -> Result<Box<dyn FrameProcessor>> {
        if node.node_type() != "SuperResolution" {
            bail!(
                "unsupported processor node '{}' in VideoCompileContext",
                node.node_type()
            );
        }

        let scale = read_positive_u32(inputs, "scale", 4)?;
        let dimensions =
            SuperResDimensions::new(self.output_width.get(), self.output_height.get(), scale)?;
        let node = self.create_superres_node(inputs, dimensions)?;
        self.output_width.set(dimensions.output_width);
        self.output_height.set(dimensions.output_height);
        self.pipe_bit_depth.set(8);

        let fi_to_sr =
            should_enable_fi_to_sr_passthrough(self.previous_node_type.borrow().as_deref());
        if fi_to_sr {
            if let Some(emit_tensor) = self.pending_fi_emit_tensor.borrow().as_ref() {
                emit_tensor.store(true, Ordering::Relaxed);
            }
        }

        let emit_tensor = Arc::new(AtomicBool::new(false));
        self.pending_superres_emit_tensor
            .replace(Some(Arc::clone(&emit_tensor)));
        self.previous_superres_fp16.set(node.is_fp16());
        self.previous_superres_tile_size.set(node.tile_size());
        self.pending_fi_emit_tensor.replace(None);
        self.previous_node_type
            .replace(Some("SuperResolution".to_string()));

        Ok(Box::new(SuperResSingleStage {
            inner: node,
            emit_tensor,
        }))
    }

    fn create_interpolator(
        &self,
        node: Box<dyn Node>,
        inputs: &HashMap<String, PortData>,
    ) -> Result<Box<dyn FrameInterpolator>> {
        if !self.is_interpolator_type(node.node_type()) {
            bail!(
                "unsupported interpolator node '{}' in VideoCompileContext",
                node.node_type()
            );
        }

        // Checked before the model loads, which can mean a TensorRT build.
        let multiplier = read_multiplier(inputs)?;
        self.output_fps_num
            .set(self.output_fps_num.get().saturating_mul(multiplier));
        if let Some(total) = self.total_output_frames.get() {
            self.total_output_frames
                .set(Some(interpolated_frame_count(total, multiplier)));
        }
        self.pipe_bit_depth.set(8);

        let sr_to_fi = should_enable_sr_to_fi_passthrough(
            self.previous_node_type.borrow().as_deref(),
            self.previous_superres_fp16.get(),
        );
        if sr_to_fi {
            if let Some(emit_tensor) = self.pending_superres_emit_tensor.borrow().as_ref() {
                emit_tensor.store(true, Ordering::Relaxed);
            }
        }

        let fi_node = self.create_fi_node(inputs)?;

        let fi_emit_tensor = Arc::new(AtomicBool::new(false));
        self.pending_fi_emit_tensor
            .replace(Some(Arc::clone(&fi_emit_tensor)));

        self.pending_superres_emit_tensor.replace(None);
        self.pending_superres_direct_rgb.replace(None);
        self.previous_superres_fp16.set(false);
        self.previous_superres_tile_size.set(0);
        self.previous_node_type
            .replace(Some("FrameInterpolation".to_string()));

        Ok(Box::new(FISingleStage {
            inner: fi_node,
            emit_tensor: fi_emit_tensor,
        }))
    }

    fn is_interpolator_type(&self, node_type: &str) -> bool {
        node_type == "FrameInterpolation"
    }

    fn execute_processing_node(&self, node_type: &str) -> bool {
        node_type != "SuperResolution" && node_type != "FrameInterpolation"
    }

    fn total_output_frames(&self) -> Option<u64> {
        self.total_output_frames.get()
    }

    fn bind_execution_context(&self, exec_ctx: &ExecutionContext) {
        self.cancellation.replace(exec_ctx.cancellation.clone());
        if exec_ctx.staged_output_hook.is_some() {
            self.staged_output_hook
                .replace(exec_ctx.staged_output_hook.clone());
        }
    }

    fn create_stages(
        &self,
        node: Box<dyn Node>,
        inputs: &HashMap<String, PortData>,
        is_interpolator: bool,
    ) -> Result<Vec<PipelineStage>> {
        self.accumulated_stages.borrow_mut().clear();

        let node_type = node.node_type();
        if is_output_scale_node(node_type) {
            self.push_output_scale(node_type, inputs)?;
            return Ok(Vec::new());
        }
        if !self.output_scales.borrow().is_empty() {
            bail!(
                "'{node_type}' cannot follow Resize/Rescale: Resize/Rescale must be the last \
                 processing nodes before VideoOutput"
            );
        }

        if is_interpolator {
            if self.is_interpolator_type(node.node_type()) {
                return self.create_fi_stages(inputs);
            }
            return Ok(vec![PipelineStage::Interpolator(
                self.create_interpolator(node, inputs)?,
            )]);
        }

        if node.node_type() == "SuperResolution" {
            return self.create_superres_stages(inputs);
        }

        Ok(vec![PipelineStage::Processor(
            self.create_processor(node, inputs)?,
        )])
    }
}

struct SuperResSingleStage {
    inner: SuperResNode,
    emit_tensor: Arc<AtomicBool>,
}

impl Node for SuperResSingleStage {
    fn node_type(&self) -> &str {
        "SuperResolution"
    }

    fn input_ports(&self) -> Vec<PortDefinition> {
        vec![]
    }

    fn output_ports(&self) -> Vec<PortDefinition> {
        vec![]
    }

    fn execute(
        &mut self,
        _inputs: &HashMap<String, PortData>,
        _ctx: &ExecutionContext,
    ) -> Result<HashMap<String, PortData>> {
        Ok(HashMap::new())
    }
}

impl FrameProcessor for SuperResSingleStage {
    fn process_frame(&mut self, frame: Frame, ctx: &ExecutionContext) -> Result<Frame> {
        self.inner
            .set_emit_tensor(self.emit_tensor.load(Ordering::Relaxed));
        self.inner.process_frame(frame, ctx)
    }
}

struct SuperResPostprocessStage {
    inner: SuperResPostprocess,
    emit_tensor: Arc<AtomicBool>,
}

impl Node for SuperResPostprocessStage {
    fn node_type(&self) -> &str {
        "SuperResPostprocess"
    }

    fn input_ports(&self) -> Vec<PortDefinition> {
        vec![]
    }

    fn output_ports(&self) -> Vec<PortDefinition> {
        vec![]
    }

    fn execute(
        &mut self,
        _inputs: &HashMap<String, PortData>,
        _ctx: &ExecutionContext,
    ) -> Result<HashMap<String, PortData>> {
        Ok(HashMap::new())
    }
}

impl FrameProcessor for SuperResPostprocessStage {
    fn process_frame(&mut self, frame: Frame, ctx: &ExecutionContext) -> Result<Frame> {
        if matches!(frame, Frame::CpuRgb { .. }) {
            return Ok(frame);
        }
        if self.emit_tensor.load(Ordering::Relaxed) && matches!(frame, Frame::NchwF16 { .. }) {
            return Ok(frame);
        }
        self.inner.process_frame(frame, ctx)
    }
}

struct FISingleStage {
    inner: FrameInterpolationNode,
    emit_tensor: Arc<AtomicBool>,
}

impl Node for FISingleStage {
    fn node_type(&self) -> &str {
        "FrameInterpolation"
    }

    fn input_ports(&self) -> Vec<PortDefinition> {
        vec![]
    }

    fn output_ports(&self) -> Vec<PortDefinition> {
        vec![]
    }

    fn execute(
        &mut self,
        _inputs: &HashMap<String, PortData>,
        _ctx: &ExecutionContext,
    ) -> Result<HashMap<String, PortData>> {
        Ok(HashMap::new())
    }
}

impl FrameInterpolator for FISingleStage {
    fn stage_name(&self) -> &str {
        "FrameInterpolation"
    }

    fn interpolate(
        &mut self,
        previous: &Frame,
        current: &Frame,
        is_scene_change: bool,
        ctx: &ExecutionContext,
    ) -> Result<Vec<Frame>> {
        self.inner
            .set_emit_tensor(self.emit_tensor.load(Ordering::Relaxed));
        self.inner
            .interpolate(previous, current, is_scene_change, ctx)
    }
}

struct FIPostprocessStage {
    inner: FrameInterpolationPostprocess,
    emit_tensor: Arc<AtomicBool>,
}

impl Node for FIPostprocessStage {
    fn node_type(&self) -> &str {
        "FrameInterpolationPostprocess"
    }

    fn input_ports(&self) -> Vec<PortDefinition> {
        vec![]
    }

    fn output_ports(&self) -> Vec<PortDefinition> {
        vec![]
    }

    fn execute(
        &mut self,
        _inputs: &HashMap<String, PortData>,
        _ctx: &ExecutionContext,
    ) -> Result<HashMap<String, PortData>> {
        Ok(HashMap::new())
    }
}

impl FrameProcessor for FIPostprocessStage {
    fn process_frame(&mut self, frame: Frame, ctx: &ExecutionContext) -> Result<Frame> {
        self.inner.emit_tensor = self.emit_tensor.load(Ordering::Relaxed);
        self.inner.process_frame(frame, ctx)
    }
}

fn ordered_processor_stage(mut workers: Vec<Box<dyn FrameProcessor>>) -> Result<PipelineStage> {
    match workers.len() {
        0 => bail!("ordered processor stage requires at least one worker"),
        1 => Ok(PipelineStage::Processor(
            workers
                .pop()
                .context("ordered processor stage lost its only worker")?,
        )),
        _ => Ok(PipelineStage::ParallelProcessor(workers)),
    }
}

fn ordered_interpolator_stage(
    mut workers: Vec<Box<dyn FrameInterpolator>>,
) -> Result<PipelineStage> {
    match workers.len() {
        0 => bail!("ordered interpolator stage requires at least one worker"),
        1 => {
            Ok(PipelineStage::Interpolator(workers.pop().context(
                "ordered interpolator stage lost its only worker",
            )?))
        }
        _ => Ok(PipelineStage::ParallelInterpolator(workers)),
    }
}

/// Frames an interpolator emits for `total` input frames: every pair adds
/// `multiplier - 1` frames between its two, and the last frame is kept, so
/// `(total - 1) * multiplier + 1`.
fn interpolated_frame_count(total: u64, multiplier: u32) -> u64 {
    if total == 0 {
        0
    } else {
        (total - 1)
            .saturating_mul(u64::from(multiplier))
            .saturating_add(1)
    }
}

fn read_positive_u32(inputs: &HashMap<String, PortData>, key: &str, default: u32) -> Result<u32> {
    match inputs.get(key) {
        Some(PortData::Int(value)) => {
            if *value <= 0 {
                bail!("{key} must be positive, got {value}");
            }
            u32::try_from(*value).with_context(|| format!("{key} is too large: {value}"))
        }
        Some(_) => bail!("{key} must be Int"),
        None => Ok(default),
    }
}

fn should_use_superres_micro_stages(is_fp16_model: bool, tile_size: u32) -> bool {
    is_fp16_model && tile_size == 0
}

fn superres_output_mode(
    is_fp16_model: bool,
    tile_size: u32,
    has_frame_interpolation_downstream: bool,
) -> SuperResOutputMode {
    if !should_use_superres_micro_stages(is_fp16_model, tile_size) {
        return SuperResOutputMode::PostprocessRgb;
    }
    if has_frame_interpolation_downstream {
        SuperResOutputMode::TensorF16
    } else {
        SuperResOutputMode::DirectRgb
    }
}

fn should_enable_sr_to_fi_passthrough(
    previous_node_type: Option<&str>,
    previous_superres_fp16: bool,
) -> bool {
    previous_node_type == Some("SuperResolution") && previous_superres_fp16
}

fn should_enable_fi_to_sr_passthrough(previous_node_type: Option<&str>) -> bool {
    previous_node_type == Some("FrameInterpolation")
}

fn should_use_fi_micro_stages(model_format: ModelFormat, _tensor_passthrough: bool) -> bool {
    model_format == ModelFormat::Concatenated
}

const fn should_use_parallel_fi(num_workers: usize, _model_format: ModelFormat) -> bool {
    num_workers > 1
}

/// FFprobe arguments that read the frame count of the decoded video stream,
/// by its absolute index: `v:0` can be cover art.
fn total_frames_probe_args(stream_index: usize) -> Vec<String> {
    [
        "-v",
        "quiet",
        "-select_streams",
        &stream_index.to_string(),
        "-show_entries",
        "stream=nb_frames,duration",
        "-show_entries",
        "format=duration",
        "-print_format",
        "json",
    ]
    .map(String::from)
    .to_vec()
}

/// The frame count FFprobe reports for the stream, `None` when it reports
/// none or fails. Only a cancel is an error: the job then stops here instead
/// of starting the decoder.
fn estimate_total_frames(
    input: &Path,
    stream_index: usize,
    fps: f64,
    cancellation: &Option<tokio::sync::watch::Receiver<bool>>,
) -> Result<Option<u64>> {
    crate::node::check_cancelled_rx(cancellation)?;
    let mut command = crate::runtime::command_for("ffprobe");
    command
        .args(total_frames_probe_args(stream_index))
        .arg(&*crate::subprocess::positional_path(input));
    let output = crate::subprocess::child_output_with_timeout_unless(
        command,
        None,
        JOB_PROBE_TIMEOUT,
        &|| crate::node::check_cancelled_rx(cancellation).is_err(),
    );
    crate::node::check_cancelled_rx(cancellation)?;
    Ok(output
        .ok()
        .filter(|output| output.status.is_some())
        .and_then(|output| frame_count_from_probe(&output.stdout, fps)))
}

fn frame_count_from_probe(stdout: &[u8], fps: f64) -> Option<u64> {
    let json: serde_json::Value = serde_json::from_slice(stdout).ok()?;

    // Try stream-level nb_frames first (MP4/AVI usually have this).
    if let Some(stream) = json
        .get("streams")
        .and_then(|s| s.as_array())
        .and_then(|a| a.first())
    {
        if let Some(nb_frames) = stream.get("nb_frames").and_then(|v| v.as_str()) {
            if let Ok(value) = nb_frames.parse::<u64>() {
                if value > 0 {
                    return Some(value);
                }
            }
        }

        // Try stream-level duration × fps.
        if let Some(duration) = stream.get("duration").and_then(|v| v.as_str()) {
            if let Ok(seconds) = duration.parse::<f64>() {
                if seconds > 0.0 && fps > 0.0 {
                    return Some((seconds * fps).round() as u64);
                }
            }
        }
    }

    // Fallback: format-level duration × fps (MKV stores duration at format level).
    if let Some(duration) = json
        .get("format")
        .and_then(|f| f.get("duration"))
        .and_then(|v| v.as_str())
    {
        if let Ok(seconds) = duration.parse::<f64>() {
            if seconds > 0.0 && fps > 0.0 {
                return Some((seconds * fps).round() as u64);
            }
        }
    }

    None
}

fn take_stages(stages: &RefCell<Vec<PipelineStage>>) -> Vec<PipelineStage> {
    std::mem::take(&mut *stages.borrow_mut())
}

fn aligned_dimension(value: u32, alignment: usize) -> Result<usize> {
    let value = usize::try_from(value).context("video dimension exceeds usize")?;
    if value == 0 {
        bail!("video resolution is not initialized");
    }
    Ok(value.div_ceil(alignment) * alignment)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::nodes::rescale::RescaleNode;
    use crate::nodes::resize::{ResizeAlgorithm, ResizeNode};

    fn superres_stage_count(is_fp16_model: bool, tile_size: u32) -> usize {
        if should_use_superres_micro_stages(is_fp16_model, tile_size) {
            3
        } else {
            1
        }
    }

    fn fi_stage_count(model_format: ModelFormat, tensor_passthrough: bool) -> usize {
        if should_use_fi_micro_stages(model_format, tensor_passthrough) {
            3
        } else {
            1
        }
    }

    #[test]
    fn test_video_compile_context_sr_only() {
        assert_eq!(superres_stage_count(false, 0), 1);
        assert_eq!(superres_stage_count(true, 64), 1);
        assert_eq!(superres_stage_count(true, 0), 3);
    }

    #[test]
    fn terminal_fp16_superres_selects_direct_rgb_output() {
        assert_eq!(
            superres_output_mode(true, 0, false),
            SuperResOutputMode::DirectRgb
        );
    }

    #[test]
    fn fp16_superres_before_frame_interpolation_selects_tensor_output() {
        assert_eq!(
            superres_output_mode(true, 0, true),
            SuperResOutputMode::TensorF16
        );
    }

    #[test]
    fn tiled_or_fp32_superres_keeps_postprocess_output() {
        assert_eq!(
            superres_output_mode(true, 64, false),
            SuperResOutputMode::PostprocessRgb
        );
        assert_eq!(
            superres_output_mode(false, 0, false),
            SuperResOutputMode::PostprocessRgb
        );
    }

    #[test]
    fn test_video_compile_context_fi_only() {
        assert_eq!(fi_stage_count(ModelFormat::ThreeInput, false), 1);
        assert_eq!(fi_stage_count(ModelFormat::Concatenated, false), 3);
    }

    #[test]
    fn positive_u32_inputs_reject_values_that_do_not_fit() {
        let inputs = HashMap::from([("scale".to_string(), PortData::Int(1 << 32))]);
        let err = read_positive_u32(&inputs, "scale", 2).unwrap_err();
        assert!(err.to_string().contains("too large"), "{err}");

        let inputs = HashMap::from([("scale".to_string(), PortData::Int(4))]);
        assert_eq!(read_positive_u32(&inputs, "scale", 2).unwrap(), 4);
    }

    #[test]
    fn total_frame_probe_selects_the_decoded_video_stream() {
        // Cover art can be the first video stream; the decoded one is not.
        let args = total_frames_probe_args(2);
        let select = args
            .iter()
            .position(|arg| arg == "-select_streams")
            .unwrap();
        assert_eq!(args[select + 1], "2");
    }

    #[test]
    fn ntsc_frame_rate_keeps_its_exact_rational() {
        // Given: the floating-point value parsed from 24000/1001.
        let fps = 24_000.0 / 1_001.0;

        // When: the compile context converts it back to an encoder rate.
        let rational = fps_to_rational(fps);

        // Then: frame interpolation can multiply the standard rational exactly.
        assert_eq!(rational, (24_000, 1_001));
    }

    #[test]
    fn video_compile_context_preserves_non_default_encoder_settings() {
        // Given: a compile context and user-selected encoder settings.
        let context = VideoCompileContext::default();
        context
            .source_path
            .replace(Some(PathBuf::from("input.mkv")));
        context.output_width.set(3840);
        context.output_height.set(2160);
        let inputs = HashMap::from([
            ("codec".to_string(), PortData::Str("hevc_nvenc".to_string())),
            ("crf".to_string(), PortData::Int(23)),
            (
                "pixel_format".to_string(),
                PortData::Str("p010le".to_string()),
            ),
            ("cq_value".to_string(), PortData::Int(17)),
            ("nvenc_preset".to_string(), PortData::Str("p6".to_string())),
            ("x265_preset".to_string(), PortData::Str("slow".to_string())),
        ]);
        let outputs = HashMap::from([(
            "output_path".to_string(),
            PortData::Path(PathBuf::from("output.mkv")),
        )]);

        // When: the production compile path assembles its encoder configuration.
        let config = context
            .encoder_config(&inputs, &outputs)
            .expect("encoder settings should produce a configuration");

        // Then: every non-default quality and preset setting reaches the encoder.
        assert_eq!(config.cq_value, Some(17));
        assert_eq!(config.nvenc_preset.as_deref(), Some("p6"));
        assert_eq!(config.x265_preset.as_deref(), Some("slow"));
    }

    #[test]
    fn video_compile_context_uses_codec_compatible_pixel_format() {
        // Given: a workflow that selects HEVC NVENC without overriding pixel format.
        let context = VideoCompileContext::default();
        context
            .source_path
            .replace(Some(PathBuf::from("input.mkv")));
        context.output_width.set(3840);
        context.output_height.set(2160);
        let inputs =
            HashMap::from([("codec".to_string(), PortData::Str("hevc_nvenc".to_string()))]);
        let outputs = HashMap::from([(
            "output_path".to_string(),
            PortData::Path(PathBuf::from("output.mkv")),
        )]);

        // When: the production compile path assembles the encoder configuration.
        let config = context
            .encoder_config(&inputs, &outputs)
            .expect("encoder settings should produce a configuration");

        // Then: the NVENC-compatible 10-bit surface format is selected.
        assert_eq!(config.pixel_format, "p010le");
    }

    #[test]
    fn batch_outputs_must_not_alias_inputs_or_each_other() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("A.mp4");
        let b = dir.path().join("B.mp4");
        std::fs::write(&a, b"a").unwrap();
        std::fs::write(&b, b"b").unwrap();
        let claims = BatchOutputClaims::new([a.clone(), b.clone()]);

        // Another entry's input, also spelled through `.` and a symlink.
        assert!(claims.claim("job-a", &b).is_err());
        assert!(claims
            .claim("job-a", &dir.path().join(".").join("B.mp4"))
            .is_err());
        #[cfg(unix)]
        {
            let link = dir.path().join("link");
            std::os::unix::fs::symlink(dir.path(), &link).unwrap();
            assert!(claims.claim("job-a", &link.join("B.mp4")).is_err());
        }

        // A new output is claimed once; its job may claim it again, another
        // job of the batch may not.
        let out = dir.path().join("out.mkv");
        claims.claim("job-a", &out).unwrap();
        claims.claim("job-a", &out).unwrap();
        let error = claims
            .claim("job-b", &dir.path().join(".").join("out.mkv"))
            .unwrap_err();
        assert!(error.to_string().contains("another job"), "{error}");
        claims
            .claim("job-b", &dir.path().join("out-b.mkv"))
            .unwrap();
    }

    #[test]
    fn a_claim_keeps_its_identity_once_the_parent_directory_exists() {
        let dir = tempfile::tempdir().unwrap();
        let output = dir.path().join("later").join("out.mkv");
        let claims = BatchOutputClaims::new([]);
        claims.claim("job-a", &output).unwrap();

        // The first claim could not resolve the parent, the second can.
        std::fs::create_dir(dir.path().join("later")).unwrap();
        let error = claims.claim("job-b", &output).unwrap_err();
        assert!(error.to_string().contains("another job"), "{error}");
    }

    #[test]
    fn a_claim_keeps_its_identity_once_nested_directories_exist() {
        let dir = tempfile::tempdir().unwrap();
        let output = dir.path().join("a").join("b").join("out.mkv");
        let claims = BatchOutputClaims::new([]);
        claims.claim("job-a", &output).unwrap();

        // Neither `a` nor `b` existed at the first claim; only `a` exists now.
        std::fs::create_dir(dir.path().join("a")).unwrap();
        let error = claims.claim("job-b", &output).unwrap_err();
        assert!(error.to_string().contains("another job"), "{error}");

        // Now both `a` and `b` exist.
        std::fs::create_dir(dir.path().join("a").join("b")).unwrap();
        let error = claims.claim("job-b", &output).unwrap_err();
        assert!(error.to_string().contains("another job"), "{error}");

        // And once the output file itself exists, the identity still matches.
        std::fs::write(&output, b"out").unwrap();
        let error = claims.claim("job-b", &output).unwrap_err();
        assert!(error.to_string().contains("another job"), "{error}");
    }

    #[cfg(unix)]
    #[test]
    fn a_claim_resolves_an_existing_symlinked_ancestor_above_missing_subdirs() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real");
        let link = dir.path().join("link");
        std::fs::create_dir(&real).unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();

        let via_link = link.join("a").join("b").join("out.mkv");
        let via_real = real.join("a").join("b").join("out.mkv");

        // Before `a/b` exist, claiming through the symlink collides with the real path.
        let claims = BatchOutputClaims::new([]);
        claims.claim("job-a", &via_link).unwrap();
        let error = claims.claim("job-b", &via_real).unwrap_err();
        assert!(error.to_string().contains("another job"), "{error}");

        // After `a/b` are created, both spellings still collide with the initial claim.
        std::fs::create_dir_all(real.join("a").join("b")).unwrap();
        let error = claims.claim("job-b", &via_real).unwrap_err();
        assert!(error.to_string().contains("another job"), "{error}");
        let error = claims.claim("job-b", &via_link).unwrap_err();
        assert!(error.to_string().contains("another job"), "{error}");
    }

    #[test]
    fn a_batch_job_cannot_encode_over_another_batch_members_file() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("A.mp4");
        let b = dir.path().join("B.mp4");
        std::fs::write(&a, b"a").unwrap();
        std::fs::write(&b, b"b").unwrap();
        let claims = Arc::new(BatchOutputClaims::new([a.clone(), b.clone()]));
        let context_for = |job: &str, source: &Path| {
            let context = VideoCompileContext::default()
                .with_staging_owner(job)
                .with_batch_outputs(claims.clone());
            context.source_path.replace(Some(source.to_path_buf()));
            context.output_width.set(1920);
            context.output_height.set(1080);
            context
        };
        let outputs = |path: &Path| {
            HashMap::from([(
                "output_path".to_string(),
                PortData::Path(path.to_path_buf()),
            )])
        };

        // A computed output that names another input of the batch.
        let Err(error) = context_for("job-a", &a).encoder_config(&HashMap::new(), &outputs(&b))
        else {
            panic!("job A must not write B");
        };
        assert!(
            error.to_string().contains("input of the same batch"),
            "{error}"
        );

        // Two jobs whose computed outputs coincide.
        let shared = dir.path().join("shared.mkv");
        context_for("job-a", &a)
            .encoder_config(&HashMap::new(), &outputs(&shared))
            .expect("first claim");
        let Err(error) =
            context_for("job-b", &b).encoder_config(&HashMap::new(), &outputs(&shared))
        else {
            panic!("job B must not write job A's output");
        };
        assert!(error.to_string().contains("another job"), "{error}");
        assert_eq!(std::fs::read(&b).unwrap(), b"b");
    }

    fn context_with_output(width: u32, height: u32) -> VideoCompileContext {
        let context = VideoCompileContext::default();
        context
            .source_path
            .replace(Some(PathBuf::from("input.mkv")));
        context.output_width.set(width);
        context.output_height.set(height);
        context
    }

    fn output_path_outputs() -> HashMap<String, PortData> {
        HashMap::from([(
            "output_path".to_string(),
            PortData::Path(PathBuf::from("output.mkv")),
        )])
    }

    fn rescale_inputs(scale_factor: f64, algorithm: &str) -> HashMap<String, PortData> {
        HashMap::from([
            ("scale_factor".to_string(), PortData::Float(scale_factor)),
            (
                "algorithm".to_string(),
                PortData::Str(algorithm.to_string()),
            ),
        ])
    }

    #[test]
    fn trailing_rescale_becomes_an_encoder_scale() {
        // Given: a 4x super-resolution output of a 720p source.
        let context = context_with_output(5120, 2880);

        // When: a trailing Rescale(0.75) is compiled.
        let stages = context
            .create_stages(
                Box::new(RescaleNode::new()),
                &rescale_inputs(0.75, "lanczos"),
                false,
            )
            .expect("trailing Rescale should compile");
        let config = context
            .encoder_config(&HashMap::new(), &output_path_outputs())
            .expect("encoder config should build");

        // Then: no frame stage is added; FFmpeg scales the piped 5120x2880 frames to 4K.
        assert!(stages.is_empty());
        assert_eq!((config.width, config.height), (5120, 2880));
        assert_eq!(config.output_dimensions(), (3840, 2160));
        assert_eq!(
            config.output_scales,
            vec![OutputScale {
                width: 3840,
                height: 2160,
                algorithm: ResizeAlgorithm::Lanczos,
            }]
        );
    }

    #[test]
    fn interpolated_frame_count_keeps_the_last_frame_once() {
        assert_eq!(interpolated_frame_count(0, 2), 0);
        assert_eq!(interpolated_frame_count(1, 2), 1);
        assert_eq!(interpolated_frame_count(10, 2), 19);
        assert_eq!(interpolated_frame_count(10, 3), 28);
        assert_eq!(interpolated_frame_count(u64::MAX, 16), u64::MAX);
    }

    #[test]
    fn frame_interpolation_multiplier_above_16_is_rejected_before_the_model_loads() {
        let context = context_with_output(64, 64);
        let inputs = HashMap::from([
            (
                "model_path".to_string(),
                PortData::Path(PathBuf::from("missing-model.onnx")),
            ),
            ("multiplier".to_string(), PortData::Int(17)),
        ]);
        let err = context
            .create_stages(Box::new(FrameInterpolationNode::new()), &inputs, true)
            .err()
            .expect("multiplier 17 must be rejected");
        assert!(err.to_string().contains("<= 16"), "{err:#}");
    }

    #[test]
    fn compiled_resize_enforces_the_side_limit_of_the_resize_node() {
        let context = context_with_output(1920, 1080);
        for (width, height) in [(16385, 720), (1280, 1 << 20)] {
            let inputs = HashMap::from([
                ("width".to_string(), PortData::Int(width)),
                ("height".to_string(), PortData::Int(height)),
            ]);
            let err = context
                .create_stages(Box::new(ResizeNode::new()), &inputs, false)
                .err()
                .expect("an oversized Resize must be rejected");
            assert!(
                err.to_string().contains("16384"),
                "{width}x{height}: {err:#}"
            );
        }

        let inputs = HashMap::from([
            ("width".to_string(), PortData::Int(16384)),
            ("height".to_string(), PortData::Int(16384)),
        ]);
        context
            .create_stages(Box::new(ResizeNode::new()), &inputs, false)
            .expect("the side limit itself is allowed");
    }

    #[test]
    fn chained_output_resizes_keep_their_order() {
        let context = context_with_output(1920, 1080);
        let resize_inputs = HashMap::from([
            ("width".to_string(), PortData::Int(1280)),
            ("height".to_string(), PortData::Int(720)),
            (
                "algorithm".to_string(),
                PortData::Str("bilinear".to_string()),
            ),
        ]);

        context
            .create_stages(Box::new(ResizeNode::new()), &resize_inputs, false)
            .expect("Resize should compile");
        context
            .create_stages(
                Box::new(RescaleNode::new()),
                &rescale_inputs(0.5, "nearest"),
                false,
            )
            .expect("Rescale after Resize should compile");
        let config = context
            .encoder_config(&HashMap::new(), &output_path_outputs())
            .unwrap();

        assert_eq!(
            config.output_scales,
            vec![
                OutputScale {
                    width: 1280,
                    height: 720,
                    algorithm: ResizeAlgorithm::Bilinear,
                },
                OutputScale {
                    width: 640,
                    height: 360,
                    algorithm: ResizeAlgorithm::Nearest,
                },
            ]
        );
    }

    #[test]
    fn cancelled_compile_stops_before_loading_a_model() {
        let context = context_with_output(1280, 720);
        let (_cancel_tx, cancel_rx) = tokio::sync::watch::channel(true);
        context.bind_execution_context(&ExecutionContext {
            cancellation: Some(cancel_rx),
            ..ExecutionContext::default()
        });
        let inputs = HashMap::from([(
            "model_path".to_string(),
            PortData::Path(PathBuf::from("missing-model.onnx")),
        )]);

        for (node, is_interpolator) in [
            (Box::new(SuperResNode::new()) as Box<dyn Node>, false),
            (Box::new(FrameInterpolationNode::new()), true),
        ] {
            let error = context
                .create_stages(node, &inputs, is_interpolator)
                .err()
                .expect("a cancelled compile must not load the model");
            assert!(
                crate::node::is_cancellation(&error),
                "expected a cancellation, got: {error:#}"
            );
        }
    }

    #[test]
    fn processing_after_output_resize_is_rejected_before_model_loading() {
        let context = context_with_output(1280, 720);
        context
            .create_stages(
                Box::new(RescaleNode::new()),
                &rescale_inputs(0.5, "lanczos"),
                false,
            )
            .unwrap();

        let error = context
            .create_stages(Box::new(SuperResNode::new()), &HashMap::new(), false)
            .err()
            .expect("SuperResolution after Rescale must be rejected");

        let message = format!("{error:#}");
        assert!(
            message.contains("Resize/Rescale must be the last processing nodes"),
            "{message}"
        );
    }

    #[test]
    fn superres_rejects_output_exceeding_side_cap_before_model_loading() {
        let context = context_with_output(1920, 1080);
        let oversized = HashMap::from([
            (
                "model_path".to_string(),
                PortData::Path(PathBuf::from("missing-model.onnx")),
            ),
            ("scale".to_string(), PortData::Int(40)),
        ]);

        let stage_error = context
            .create_stages(Box::new(SuperResNode::new()), &oversized, false)
            .err()
            .expect("1920x1080 at scale 40 must be rejected at compile time");
        assert!(stage_error.to_string().contains("16384"), "{stage_error:#}");

        let processor_error = context
            .create_processor(Box::new(SuperResNode::new()), &oversized)
            .err()
            .expect("create_processor must also reject oversized SR output");
        assert!(
            processor_error.to_string().contains("16384"),
            "{processor_error:#}"
        );

        let preview_error = context
            .create_preview_superres(&oversized, 1920, 1080)
            .err()
            .expect("preview SuperResolution must reject oversized output");
        assert!(
            preview_error.to_string().contains("16384"),
            "{preview_error:#}"
        );

        // Overflowing u32 multiplication must also fail before model loading.
        let overflowing = HashMap::from([
            (
                "model_path".to_string(),
                PortData::Path(PathBuf::from("missing-model.onnx")),
            ),
            ("scale".to_string(), PortData::Int(i64::from(u32::MAX))),
        ]);
        let overflow_error = context
            .create_stages(Box::new(SuperResNode::new()), &overflowing, false)
            .err()
            .expect("u32-overflowing SR output must be rejected");
        assert!(
            overflow_error.to_string().contains("16384"),
            "{overflow_error:#}"
        );

        // Exact cap (16384) is allowed; one pixel above it is rejected.
        let at_cap = HashMap::from([
            (
                "model_path".to_string(),
                PortData::Path(PathBuf::from("missing-model.onnx")),
            ),
            ("scale".to_string(), PortData::Int(4)),
        ]);
        let just_over = context
            .create_preview_superres(&at_cap, 4097, 2160)
            .err()
            .expect("4097x2160 at scale 4 exceeds 16384");
        assert!(just_over.to_string().contains("16384"), "{just_over:#}");

        // Exact cap passes dimension validation and reaches cancellation before model loading.
        let (_cancel_tx, cancel_rx) = tokio::sync::watch::channel(true);
        context.bind_execution_context(&ExecutionContext {
            cancellation: Some(cancel_rx),
            ..ExecutionContext::default()
        });
        let cap_error = context
            .create_preview_superres(&at_cap, 4096, 2160)
            .err()
            .expect("cancelled preview stops after passing dimension validation");
        assert!(
            crate::node::is_cancellation(&cap_error),
            "4096x2160 at scale 4 should pass the 16384 cap, got: {cap_error:#}"
        );
    }

    #[test]
    fn video_output_dimensions_scale_the_encoded_output() {
        let context = context_with_output(5120, 2880);
        let inputs = HashMap::from([
            ("width".to_string(), PortData::Int(3840)),
            ("height".to_string(), PortData::Int(2160)),
        ]);

        let config = context
            .encoder_config(&inputs, &output_path_outputs())
            .unwrap();

        assert_eq!((config.width, config.height), (5120, 2880));
        assert_eq!(
            config.output_scales,
            vec![OutputScale {
                width: 3840,
                height: 2160,
                algorithm: ResizeAlgorithm::Lanczos,
            }]
        );
    }

    #[test]
    fn video_output_dimensions_matching_the_pipeline_add_no_scale() {
        let context = context_with_output(1280, 720);
        context
            .create_stages(
                Box::new(RescaleNode::new()),
                &rescale_inputs(0.5, "bilinear"),
                false,
            )
            .unwrap();
        let inputs = HashMap::from([
            ("width".to_string(), PortData::Int(640)),
            ("height".to_string(), PortData::Int(360)),
        ]);

        let config = context
            .encoder_config(&inputs, &output_path_outputs())
            .unwrap();

        assert_eq!(config.output_scales.len(), 1);
        assert_eq!(config.output_dimensions(), (640, 360));
    }

    #[test]
    fn video_output_requires_both_dimensions() {
        let context = context_with_output(1920, 1080);
        let inputs = HashMap::from([("width".to_string(), PortData::Int(1280))]);

        let error = context
            .encoder_config(&inputs, &output_path_outputs())
            .unwrap_err();

        assert!(
            error.to_string().contains("set both width and height"),
            "{error}"
        );
    }

    #[test]
    fn odd_output_size_is_rejected_for_420_pixel_formats() {
        let context = context_with_output(1920, 1080);
        let inputs = HashMap::from([
            ("width".to_string(), PortData::Int(1279)),
            ("height".to_string(), PortData::Int(720)),
        ]);

        let error = context
            .encoder_config(&inputs, &output_path_outputs())
            .unwrap_err();

        assert!(error.to_string().contains("even"), "{error}");
    }

    #[test]
    fn odd_pipeline_size_without_resize_is_rejected_for_420_pixel_formats() {
        for ((width, height), inputs) in [
            ((1279, 720), HashMap::new()),
            (
                (1280, 719),
                HashMap::from([("codec".to_string(), PortData::Str("libx264".to_string()))]),
            ),
            (
                (1279, 720),
                HashMap::from([("codec".to_string(), PortData::Str("hevc_nvenc".to_string()))]),
            ),
            (
                (1279, 720),
                HashMap::from([
                    ("width".to_string(), PortData::Int(1279)),
                    ("height".to_string(), PortData::Int(720)),
                ]),
            ),
        ] {
            let context = context_with_output(width, height);
            let error = context
                .encoder_config(&inputs, &output_path_outputs())
                .unwrap_err();
            assert!(
                error.to_string().contains("even"),
                "{width}x{height}: {error}"
            );
        }

        // Non-4:2:0 formats are not restricted to even dimensions.
        let context = context_with_output(1279, 719);
        let non_420 = HashMap::from([
            ("codec".to_string(), PortData::Str("ffv1".to_string())),
            (
                "pixel_format".to_string(),
                PortData::Str("yuv444p".to_string()),
            ),
        ]);
        let config = context
            .encoder_config(&non_420, &output_path_outputs())
            .expect("non-4:2:0 formats may keep odd dimensions");
        assert_eq!(config.output_dimensions(), (1279, 719));
    }

    #[test]
    fn encoder_pipe_uses_the_tracked_frame_bit_depth() {
        let context = context_with_output(1920, 1080);
        context.pipe_bit_depth.set(16);

        let config = context
            .encoder_config(&HashMap::new(), &output_path_outputs())
            .unwrap();

        assert_eq!(config.bit_depth, 16);
        assert_eq!(pipe_bit_depth_for_source(10), 16);
        assert_eq!(pipe_bit_depth_for_source(8), 8);
    }

    #[test]
    fn encoder_config_uses_wired_source_path_and_falls_back_to_decoder_path() {
        // Given: a compile context whose decoder opened `input.mkv`, while VideoOutput
        // is wired to copy non-video streams from a different `source_path`.
        let context = context_with_output(1920, 1080);
        context.source_start_time.set(Some(5.0));
        let wired_source = PathBuf::from("alternate-tracks.mkv");
        let inputs = HashMap::from([(
            "source_path".to_string(),
            PortData::Path(wired_source.clone()),
        )]);

        let config = context
            .encoder_config(&inputs, &output_path_outputs())
            .expect("wired source_path should configure stream copy");
        assert_eq!(config.source_path, wired_source);
        assert_eq!(
            config.source_start_time, None,
            "decoder start time must not be applied to a different mux source"
        );

        // When `source_path` is omitted from VideoOutput inputs, fall back to the decoder path.
        let fallback = context
            .encoder_config(&HashMap::new(), &output_path_outputs())
            .expect("missing input source_path should fall back to decoder path");
        assert_eq!(fallback.source_path, PathBuf::from("input.mkv"));
        assert_eq!(fallback.source_start_time, Some(5.0));

        // Non-Path `source_path` inputs are rejected explicitly.
        let bad_inputs = HashMap::from([(
            "source_path".to_string(),
            PortData::Str("alternate-tracks.mkv".to_string()),
        )]);
        let error = context
            .encoder_config(&bad_inputs, &output_path_outputs())
            .unwrap_err();
        assert!(error.to_string().contains("source_path"), "{error}");
    }

    #[test]
    fn encoder_config_rejects_output_matching_decoder_source_when_source_path_is_wired() {
        let dir = tempfile::tempdir().unwrap();
        let decoder_source = dir.path().join("decoder_input.mkv");
        let wired_source = dir.path().join("alternate_tracks.mkv");
        std::fs::write(&decoder_source, b"original video").unwrap();
        std::fs::write(&wired_source, b"alternate audio").unwrap();

        let context = VideoCompileContext::default();
        context.source_path.replace(Some(decoder_source.clone()));
        context.output_width.set(1920);
        context.output_height.set(1080);

        let inputs = HashMap::from([(
            "source_path".to_string(),
            PortData::Path(wired_source.clone()),
        )]);
        for conflicting_output in [
            decoder_source,
            dir.path().join(".").join("decoder_input.mkv"),
            wired_source,
        ] {
            let outputs = HashMap::from([(
                "output_path".to_string(),
                PortData::Path(conflicting_output),
            )]);
            let error = context
                .encoder_config(&inputs, &outputs)
                .expect_err("output_path matching decoder or wired source must be rejected");
            assert!(error.to_string().contains("source"), "{error}");
        }
    }

    #[test]
    fn video_processing_chain_accepts_trailing_output_resizes() {
        for chain in [
            vec![],
            vec!["SuperResolution"],
            vec!["SuperResolution", "Rescale"],
            vec!["FrameInterpolation", "SuperResolution", "Resize", "Rescale"],
            vec!["Resize"],
        ] {
            validate_video_processing_chain(&chain)
                .unwrap_or_else(|error| panic!("{chain:?} should be accepted: {error}"));
        }
    }

    #[test]
    fn video_processing_chain_rejects_processing_after_output_resize() {
        let error = validate_video_processing_chain(&["Rescale", "SuperResolution"]).unwrap_err();
        let message = error.to_string();
        assert!(message.contains("'Rescale'"), "{message}");
        assert!(message.contains("'SuperResolution'"), "{message}");
    }

    #[test]
    fn video_processing_chain_rejects_nodes_without_a_video_stage() {
        let error = validate_video_processing_chain(&["ColorSpace"]).unwrap_err();
        assert!(
            error.to_string().contains("'ColorSpace' is not supported"),
            "{error}"
        );
    }

    /// Workflow JSON helpers for `validate_video_workflow` tests.
    mod video_workflow {
        use super::*;
        use crate::registry::build_default_registry;
        use serde_json::{json, Value};

        pub fn node(id: &str, node_type: &str, params: Value) -> Value {
            json!({"id": id, "node_type": node_type, "params": params})
        }

        pub fn frames(from: &str, to: &str) -> Value {
            json!({"from_node": from, "from_port": "frames", "to_node": to,
                   "to_port": "frames", "port_type": "VideoFrames"})
        }

        pub fn source_path(from: &str, to: &str) -> Value {
            json!({"from_node": from, "from_port": "source_path", "to_node": to,
                   "to_port": "source_path", "port_type": "Path"})
        }

        pub fn graph(nodes: Vec<Value>, connections: Vec<Value>) -> PipelineGraph {
            serde_json::from_value(json!({"nodes": nodes, "connections": connections}))
                .expect("workflow JSON should deserialize")
        }

        pub fn video_input(id: &str) -> Value {
            node(id, "VideoInput", json!({"path": "/tmp/in.mkv"}))
        }

        pub fn video_output(id: &str) -> Value {
            node(id, "VideoOutput", json!({"output_path": "/tmp/out.mkv"}))
        }

        pub fn validate(graph: &PipelineGraph) -> Result<()> {
            let registry = build_default_registry();
            graph.validate(&registry)?;
            validate_video_workflow(graph, &registry)
        }
    }

    #[test]
    fn video_workflow_accepts_complete_linear_chain() {
        use video_workflow::*;
        let graph = graph(
            vec![
                video_input("input"),
                node(
                    "sr",
                    "SuperResolution",
                    serde_json::json!({"model_path": "/tmp/model.onnx"}),
                ),
                video_output("output"),
            ],
            vec![
                frames("input", "sr"),
                frames("sr", "output"),
                source_path("input", "output"),
            ],
        );
        validate(&graph).expect("complete VideoInput -> SuperResolution -> VideoOutput chain");
    }

    #[test]
    fn video_workflow_rejects_non_source_feeding_video_frames() {
        use video_workflow::*;
        let graph = graph(
            vec![
                node(
                    "const",
                    "Constant",
                    serde_json::json!({"type": "Path", "value": "/tmp/in.mkv"}),
                ),
                video_output("output"),
            ],
            vec![
                frames("const", "output"),
                serde_json::json!({"from_node": "const", "from_port": "value", "to_node": "output",
                                   "to_port": "source_path", "port_type": "Path"}),
            ],
        );
        let error = validate(&graph).unwrap_err().to_string();
        assert_eq!(
            error,
            "node 'const' of type 'Constant' cannot be the VideoFrames source: it produces no \
             frames; start the frame chain at a VideoInput node"
        );
    }

    #[test]
    fn video_workflow_rejects_non_sink_consuming_video_frames() {
        use video_workflow::*;
        let graph = graph(
            vec![
                video_input("input"),
                node("print", "Print", serde_json::json!({"value": "x"})),
            ],
            vec![frames("input", "print")],
        );
        let error = validate(&graph).unwrap_err().to_string();
        assert!(
            error.contains("node 'print' of type 'Print' cannot be the VideoFrames sink"),
            "{error}"
        );
        assert!(error.contains("VideoOutput"), "{error}");
    }

    #[test]
    fn video_workflow_rejects_fan_out() {
        use video_workflow::*;
        let graph = graph(
            vec![
                video_input("input"),
                video_output("out_a"),
                video_output("out_b"),
            ],
            vec![
                frames("input", "out_a"),
                frames("input", "out_b"),
                source_path("input", "out_a"),
                source_path("input", "out_b"),
            ],
        );
        let error = validate(&graph).unwrap_err().to_string();
        assert!(error.contains("fan-out detected"), "{error}");
        assert!(error.contains("node 'input'"), "{error}");
    }

    #[test]
    fn video_workflow_rejects_fan_in() {
        use video_workflow::*;
        let graph = graph(
            vec![
                video_input("in_a"),
                video_input("in_b"),
                video_output("output"),
            ],
            vec![
                frames("in_a", "output"),
                frames("in_b", "output"),
                source_path("in_a", "output"),
            ],
        );
        let error = validate(&graph).unwrap_err().to_string();
        assert!(error.contains("fan-in detected"), "{error}");
        assert!(error.contains("node 'output'"), "{error}");
    }

    #[test]
    fn video_workflow_rejects_multiple_sources() {
        use video_workflow::*;
        let graph = graph(
            vec![
                video_input("in_a"),
                video_output("out_a"),
                video_input("in_b"),
                video_output("out_b"),
            ],
            vec![
                frames("in_a", "out_a"),
                frames("in_b", "out_b"),
                source_path("in_a", "out_a"),
                source_path("in_b", "out_b"),
            ],
        );
        let error = validate(&graph).unwrap_err().to_string();
        assert!(error.contains("multiple source nodes detected"), "{error}");
    }

    #[test]
    fn video_workflow_rejects_frame_chain_node_missing_required_param() {
        use video_workflow::*;
        let graph = graph(
            vec![
                video_input("input"),
                node("output", "VideoOutput", serde_json::json!({})),
            ],
            vec![frames("input", "output"), source_path("input", "output")],
        );
        let error = validate(&graph).unwrap_err().to_string();
        assert_eq!(
            error,
            "node 'output' missing required input port 'output_path'"
        );
    }

    #[test]
    fn video_workflow_accepts_custom_nodes_declaring_video_frames_ports() {
        use video_workflow::*;

        struct PortOnlyNode {
            inputs: Vec<PortDefinition>,
            outputs: Vec<PortDefinition>,
        }
        impl Node for PortOnlyNode {
            fn node_type(&self) -> &str {
                "port_only"
            }
            fn input_ports(&self) -> Vec<PortDefinition> {
                self.inputs.clone()
            }
            fn output_ports(&self) -> Vec<PortDefinition> {
                self.outputs.clone()
            }
            fn execute(
                &mut self,
                _inputs: &HashMap<String, PortData>,
                _ctx: &ExecutionContext,
            ) -> Result<HashMap<String, PortData>> {
                Ok(HashMap::new())
            }
        }
        fn frames_port() -> PortDefinition {
            PortDefinition {
                name: "frames".to_string(),
                port_type: PortType::VideoFrames,
                required: true,
                default_value: None,
            }
        }

        let mut registry = NodeRegistry::new();
        registry.register("custom_source", |_| {
            Ok(Box::new(PortOnlyNode {
                inputs: vec![],
                outputs: vec![frames_port()],
            }))
        });
        registry.register("custom_sink", |_| {
            Ok(Box::new(PortOnlyNode {
                inputs: vec![frames_port()],
                outputs: vec![],
            }))
        });

        let graph = graph(
            vec![
                node("src", "custom_source", serde_json::json!({})),
                node("dst", "custom_sink", serde_json::json!({})),
            ],
            vec![frames("src", "dst")],
        );
        graph.validate(&registry).expect("graph should validate");
        validate_video_workflow(&graph, &registry)
            .expect("nodes declaring VideoFrames ports are valid endpoints");
    }

    #[test]
    fn frame_interpolation_parallel_lanes_support_any_model_format() {
        assert!(!should_use_parallel_fi(1, ModelFormat::ThreeInput));
        for model_format in [ModelFormat::ThreeInput, ModelFormat::Concatenated] {
            assert!(should_use_parallel_fi(7, model_format));
        }
    }

    #[test]
    fn superres_worker_cache_identity_uses_pre_scale_dimensions() {
        let id = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("system time should follow the Unix epoch")
            .as_nanos();
        let root = std::env::temp_dir().join(format!("videnoa_sr_cache_identity_{id}"));
        std::fs::create_dir_all(&root).expect("temporary cache root should be created");
        let model_path = root.join("model.onnx");
        std::fs::write(&model_path, b"test model identity")
            .expect("temporary model should be written");
        let context = VideoCompileContext::new(root.join("cache"));
        set_test_trt_runtime(&context);
        context.output_width.set(1920);
        context.output_height.set(1080);
        let inputs = HashMap::from([
            ("backend".to_string(), PortData::Str("tensorrt".to_string())),
            ("model_path".to_string(), PortData::Path(model_path)),
        ]);
        let dimensions = SuperResDimensions::new(1920, 1080, 4)
            .expect("1080p at 4x should fit within the output side cap");

        let first_lane = context
            .resolve_trt_cache_dir_for_dimensions(
                &inputs,
                4,
                dimensions.input_width,
                dimensions.input_height,
            )
            .expect("first lane cache identity should resolve");
        context.output_width.set(dimensions.output_width);
        context.output_height.set(dimensions.output_height);
        let second_lane = context
            .resolve_trt_cache_dir_for_dimensions(
                &inputs,
                4,
                dimensions.input_width,
                dimensions.input_height,
            )
            .expect("second lane cache identity should resolve");

        assert_eq!(first_lane, second_lane);
        assert!(first_lane
            .expect("TensorRT should produce a cache directory")
            .to_string_lossy()
            .contains("1080x1920"));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn test_video_compile_context_sr_fi_combined() {
        let passthrough = should_enable_sr_to_fi_passthrough(Some("SuperResolution"), true);
        assert!(
            passthrough,
            "FP16 SuperResolution -> FrameInterpolation should enable passthrough"
        );

        let total_with_passthrough =
            superres_stage_count(true, 0) + fi_stage_count(ModelFormat::Concatenated, passthrough);
        assert_eq!(total_with_passthrough, 6);
        assert!((2..=6).contains(&total_with_passthrough));

        let total_without_passthrough =
            superres_stage_count(true, 0) + fi_stage_count(ModelFormat::Concatenated, false);
        assert_eq!(total_without_passthrough, 6);

        let no_passthrough_from_fp32 =
            should_enable_sr_to_fi_passthrough(Some("SuperResolution"), false);
        assert!(!no_passthrough_from_fp32);
    }

    #[test]
    fn test_video_compile_context_fi_sr_passthrough() {
        assert!(
            should_enable_fi_to_sr_passthrough(Some("FrameInterpolation")),
            "FrameInterpolation -> SuperResolution should enable passthrough"
        );
        assert!(
            !should_enable_fi_to_sr_passthrough(Some("SuperResolution")),
            "SuperResolution -> SuperResolution should not enable FI passthrough"
        );
        assert!(
            !should_enable_fi_to_sr_passthrough(None),
            "No previous node should not enable FI passthrough"
        );
    }

    #[test]
    fn test_video_compile_context_is_interpolator() {
        let ctx = VideoCompileContext::default();
        assert!(ctx.is_interpolator_type("FrameInterpolation"));
        assert!(!ctx.is_interpolator_type("RIFE"));
        assert!(!ctx.is_interpolator_type("SuperResolution"));
        assert!(!ctx.is_interpolator_type("VideoInput"));
    }

    /// Tests must not load ONNX Runtime or TensorRT to key the cache.
    fn set_test_trt_runtime(ctx: &VideoCompileContext) {
        ctx.trt_runtime
            .set(TrtRuntimeIdentity {
                tensorrt: "100900".to_string(),
                onnxruntime: "a83fc4d58c".to_string(),
            })
            .expect("the runtime identity is set once, before first use");
    }

    #[test]
    fn video_compile_context_cache_namespace_follows_the_selected_device() {
        let temp = tempfile::tempdir().expect("create temporary cache fixture");
        let model_path = temp.path().join("model.onnx");
        std::fs::write(&model_path, b"model").expect("write model fixture");
        let ctx = VideoCompileContext::new(temp.path().join("trt-cache"));
        set_test_trt_runtime(&ctx);
        ctx.output_width.set(1920);
        ctx.output_height.set(1080);
        let inputs_on = |device_id: Option<i64>| {
            let mut inputs = HashMap::from([
                ("model_path".to_string(), PortData::Path(model_path.clone())),
                ("backend".to_string(), PortData::Str("tensorrt".to_string())),
            ]);
            if let Some(device_id) = device_id {
                inputs.insert("device_id".to_string(), PortData::Int(device_id));
            }
            inputs
        };
        let namespace = |device_id| {
            ctx.resolve_trt_cache_dir(&inputs_on(device_id), 32)
                .expect("resolve cache namespace")
                .expect("TensorRT uses a cache namespace")
                .file_name()
                .expect("cache namespace has a name")
                .to_string_lossy()
                .into_owned()
        };

        assert!(namespace(None).contains("device-0_"), "{}", namespace(None));
        assert!(
            namespace(Some(1)).contains("device-1_"),
            "{}",
            namespace(Some(1))
        );
        ctx.resolve_trt_cache_dir(&inputs_on(Some(-1)), 32)
            .expect_err("a negative device_id must be rejected");
    }

    #[test]
    fn video_compile_context_when_rife_input_resolution_changes_uses_separate_cache_namespace() {
        // Given: one RIFE model and a TensorRT video compile context.
        let temp = tempfile::tempdir().expect("create temporary cache fixture");
        let model_path = temp.path().join("rife.onnx");
        std::fs::write(&model_path, b"rife-model").expect("write model fixture");
        let ctx = VideoCompileContext::new(temp.path().join("trt-cache"));
        set_test_trt_runtime(&ctx);
        let inputs = HashMap::from([
            ("model_path".to_string(), PortData::Path(model_path)),
            ("backend".to_string(), PortData::Str("tensorrt".to_string())),
        ]);

        // When: the same model is planned first for 1080p and then for 4K input.
        ctx.output_width.set(1920);
        ctx.output_height.set(1080);
        let hd = ctx
            .resolve_trt_cache_dir(&inputs, 32)
            .expect("resolve HD cache namespace")
            .expect("TensorRT uses a cache namespace");
        let hd_reuse = ctx
            .resolve_trt_cache_dir(&inputs, 32)
            .expect("resolve matching HD cache namespace")
            .expect("TensorRT uses a cache namespace");
        ctx.output_width.set(3840);
        ctx.output_height.set(2160);
        let uhd = ctx
            .resolve_trt_cache_dir(&inputs, 32)
            .expect("resolve UHD cache namespace")
            .expect("TensorRT uses a cache namespace");

        // Then: matching effective shapes reuse a directory and incompatible shapes do not.
        assert_eq!(hd, hd_reuse);
        assert_ne!(hd, uhd);
        assert!(hd
            .file_name()
            .expect("HD cache namespace has a name")
            .to_string_lossy()
            .ends_with("1088x1920"));
        assert!(uhd
            .file_name()
            .expect("UHD cache namespace has a name")
            .to_string_lossy()
            .ends_with("2176x3840"));
    }

    #[test]
    fn video_compile_context_when_superres_tile_size_changes_uses_separate_cache_namespace() {
        // Given: one super-resolution model, resolution, and TensorRT cache root.
        let temp = tempfile::tempdir().expect("create temporary cache fixture");
        let model_path = temp.path().join("superres.onnx");
        std::fs::write(&model_path, b"superres-model").expect("write model fixture");
        let ctx = VideoCompileContext::new(temp.path().join("trt-cache"));
        set_test_trt_runtime(&ctx);
        ctx.output_width.set(1920);
        ctx.output_height.set(1080);
        let mut inputs = HashMap::from([
            ("model_path".to_string(), PortData::Path(model_path)),
            ("backend".to_string(), PortData::Str("tensorrt".to_string())),
            ("tile_size".to_string(), PortData::Int(64)),
        ]);

        // When: the same frame shape is planned with two supported tile sizes.
        let tile_64 = ctx
            .resolve_trt_cache_dir(&inputs, 4)
            .expect("resolve 64-pixel tile namespace")
            .expect("TensorRT uses a cache namespace");
        inputs.insert("tile_size".to_string(), PortData::Int(128));
        let tile_128 = ctx
            .resolve_trt_cache_dir(&inputs, 4)
            .expect("resolve 128-pixel tile namespace")
            .expect("TensorRT uses a cache namespace");

        // Then: incompatible tiled inference shapes do not share cached engines.
        assert_ne!(tile_64, tile_128);
    }

    #[test]
    fn video_compile_context_when_tiled_edge_regime_changes_uses_separate_cache_namespace() {
        // Given: one tiled super-resolution model and dimensions sharing one padded shape.
        let temp = tempfile::tempdir().expect("create temporary cache fixture");
        let model_path = temp.path().join("superres.onnx");
        std::fs::write(&model_path, b"superres-model").expect("write model fixture");
        let ctx = VideoCompileContext::new(temp.path().join("trt-cache"));
        set_test_trt_runtime(&ctx);
        let inputs = HashMap::from([
            ("model_path".to_string(), PortData::Path(model_path)),
            ("backend".to_string(), PortData::Str("tensorrt".to_string())),
            ("tile_size".to_string(), PortData::Int(65)),
        ]);

        // When: original heights 66 and 68 both align to 68 but create different edge tiles.
        ctx.output_width.set(68);
        ctx.output_height.set(66);
        let height_66 = ctx
            .resolve_trt_cache_dir(&inputs, 4)
            .expect("resolve 66-pixel input namespace")
            .expect("TensorRT uses a cache namespace");
        ctx.output_height.set(68);
        let height_68 = ctx
            .resolve_trt_cache_dir(&inputs, 4)
            .expect("resolve 68-pixel input namespace")
            .expect("TensorRT uses a cache namespace");

        // Then: incompatible edge-tile shape sets do not share cached engines.
        assert_ne!(height_66, height_68);
    }
}
