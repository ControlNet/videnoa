use std::collections::{HashMap, HashSet};
use std::fmt;

use anyhow::{anyhow, bail, Context, Result};
use petgraph::stable_graph::NodeIndex;

use crate::debug_event::{build_print_debug_value_event, NodeDebugEventCallback};
use crate::executor::{clone_port_data, port_data_from_json};
use crate::graph::PipelineGraph;
use crate::node::{ExecutionContext, FrameProcessor, Node};
use crate::registry::NodeRegistry;
use crate::streaming_executor::{FrameInterpolator, FrameSink, PipelineStage};
use crate::types::{Frame, PortData, PortType};

pub type FrameDecoder = Box<dyn Iterator<Item = Result<Frame>> + Send>;
pub type DecoderResult = Result<(FrameDecoder, Option<u64>)>;

/// Compiled pipeline ready for `StreamingExecutor::execute_pipeline_stages()`.
pub struct CompiledPipeline {
    pub decoder: FrameDecoder,
    pub stages: Vec<PipelineStage>,
    pub encoder: Box<dyn FrameSink>,
    /// Total number of **input** frames (from the decoder / source probe).
    pub total_frames: Option<u64>,
    /// Total number of **output** frames after interpolation expansion.
    /// Equals `total_frames` when no interpolator is present.
    pub total_output_frames: Option<u64>,
    /// Nodes that consume the sink's outputs. Compilation does not run them;
    /// the caller runs them once the stream has finished.
    pub after_stream: AfterStreamNodes,
}

impl fmt::Debug for CompiledPipeline {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CompiledPipeline")
            .field("stages", &self.stages.len())
            .field("total_frames", &self.total_frames)
            .field("after_stream", &self.after_stream.order.len())
            .finish_non_exhaustive()
    }
}

/// The scalar nodes that depend, directly or through other nodes, on the
/// outputs of the frame-chain sink, such as a "done" webhook fed by
/// `VideoOutput.output_path`. Those outputs describe a file that exists only
/// once the stream has been encoded and published, so these nodes must not
/// run before that, nor at all when the stream fails or is cancelled.
pub struct AfterStreamNodes {
    order: Vec<NodeIndex>,
    /// Outputs of the nodes run during compilation, which these nodes read.
    outputs_by_node: HashMap<String, HashMap<String, PortData>>,
}

impl AfterStreamNodes {
    /// Runs the nodes in execution order. Call it only after the stream has
    /// finished successfully; a node's error is the run's error.
    ///
    /// Once the sink has published its output, a late cancel can no longer undo
    /// the job, so these nodes run with cancellation cleared.
    pub fn run(
        mut self,
        graph: &PipelineGraph,
        registry: &NodeRegistry,
        exec_ctx: &ExecutionContext,
        mut node_debug_callback: Option<&mut NodeDebugEventCallback<'_>>,
    ) -> Result<()> {
        let post_publish_ctx = ExecutionContext {
            total_frames: exec_ctx.total_frames,
            current_frame: exec_ctx.current_frame,
            executing_workflows: exec_ctx.executing_workflows.clone(),
            nesting_depth: exec_ctx.nesting_depth,
            cancellation: None,
            scratch: exec_ctx.scratch.clone(),
            staged_output_hook: exec_ctx.staged_output_hook.clone(),
        };
        for node_idx in self.order {
            execute_scalar_node(
                graph,
                registry,
                node_idx,
                &mut self.outputs_by_node,
                &post_publish_ctx,
                &mut node_debug_callback,
            )?;
        }
        Ok(())
    }
}

/// Trait that the caller implements to bridge between `Box<dyn Node>` and the
/// concrete decoder / encoder / processor / interpolator types.
///
/// This keeps the `core` crate independent of the `nodes` crate: compile_graph
/// works with trait objects, and the caller (in `nodes` or `cli`) provides the
/// concrete downcasting or wrapping logic.
pub trait CompileContext {
    /// Turn a source node + its execute() outputs into a frame iterator and
    /// optional total frame count.
    fn create_decoder(
        &self,
        node: &mut dyn Node,
        outputs: &HashMap<String, PortData>,
    ) -> DecoderResult;

    /// Turn a sink node + its resolved inputs and execute() outputs into a FrameSink.
    fn create_encoder(
        &self,
        node: &mut dyn Node,
        inputs: &HashMap<String, PortData>,
        outputs: &HashMap<String, PortData>,
    ) -> Result<Box<dyn FrameSink>>;

    /// Wrap a processing node into a `FrameProcessor`.
    fn create_processor(
        &self,
        node: Box<dyn Node>,
        inputs: &HashMap<String, PortData>,
    ) -> Result<Box<dyn FrameProcessor>>;

    /// Wrap an interpolation node into a `FrameInterpolator`.
    fn create_interpolator(
        &self,
        node: Box<dyn Node>,
        inputs: &HashMap<String, PortData>,
    ) -> Result<Box<dyn FrameInterpolator>>;

    /// Whether the given node type should be treated as an interpolator rather
    /// than a regular processor.
    fn is_interpolator_type(&self, node_type: &str) -> bool;

    fn execute_processing_node(&self, _node_type: &str) -> bool {
        true
    }

    fn total_output_frames(&self) -> Option<u64> {
        None
    }

    /// Called once before any node is compiled, with the context of the
    /// execution being compiled. Contexts that initialise nodes themselves use
    /// its cancellation, so a cancel during a model load or engine build stops
    /// the compilation at the next check point.
    fn bind_execution_context(&self, _exec_ctx: &ExecutionContext) {}

    /// Create one or more streaming stages for a processing node.
    ///
    /// The default implementation preserves the original one-node -> one-stage
    /// behaviour by delegating to `create_processor()` / `create_interpolator()`.
    /// Context implementations can override this to expand a single node into
    /// multiple micro-stages.
    fn create_stages(
        &self,
        node: Box<dyn Node>,
        inputs: &HashMap<String, PortData>,
        is_interpolator: bool,
    ) -> Result<Vec<PipelineStage>> {
        if is_interpolator {
            Ok(vec![PipelineStage::Interpolator(
                self.create_interpolator(node, inputs)?,
            )])
        } else {
            Ok(vec![PipelineStage::Processor(
                self.create_processor(node, inputs)?,
            )])
        }
    }
}

/// Compile a `PipelineGraph` into the inputs needed by
/// `StreamingExecutor::execute_pipeline_stages()`.
///
/// The function walks the graph in topological order, validates that it
/// represents a linear VideoFrames pipeline (no fan-out / fan-in), resolves
/// parameter inputs for every node, and categorises nodes into source,
/// processing stages, and sink. Nodes that consume the sink's outputs are not
/// run; they are returned in [`CompiledPipeline::after_stream`].
pub fn compile_graph(
    graph: &PipelineGraph,
    registry: &NodeRegistry,
    ctx: &dyn CompileContext,
) -> Result<CompiledPipeline> {
    compile_graph_with_debug_hook(graph, registry, ctx, None)
}

pub fn compile_graph_with_debug_hook(
    graph: &PipelineGraph,
    registry: &NodeRegistry,
    ctx: &dyn CompileContext,
    node_debug_callback: Option<&mut NodeDebugEventCallback<'_>>,
) -> Result<CompiledPipeline> {
    compile_graph_with_execution_context(
        graph,
        registry,
        ctx,
        &ExecutionContext::default(),
        node_debug_callback,
    )
}

pub(crate) fn compile_graph_with_execution_context(
    graph: &PipelineGraph,
    registry: &NodeRegistry,
    ctx: &dyn CompileContext,
    exec_ctx: &ExecutionContext,
    mut node_debug_callback: Option<&mut NodeDebugEventCallback<'_>>,
) -> Result<CompiledPipeline> {
    exec_ctx.check_cancelled()?;
    ctx.bind_execution_context(exec_ctx);
    let execution_order = graph.execution_order()?;

    if !has_video_frames_ports(graph, registry, &execution_order)? {
        bail!("compile_graph only handles VideoFrames pipelines");
    }

    let VideoTopology {
        source: source_idx,
        sink: sink_idx,
        processing: processing_order,
    } = resolve_video_topology(graph, &execution_order)?;

    let after_stream = nodes_downstream_of(graph, sink_idx);

    let mut outputs_by_node: HashMap<String, HashMap<String, PortData>> = HashMap::new();
    let mut source: Option<(FrameDecoder, Option<u64>)> = None;
    let mut stages: Vec<PipelineStage> = Vec::new();
    let mut encoder: Option<Box<dyn FrameSink>> = None;

    // One pass in topological order: a param node may consume a scalar output
    // of a frame-chain node (e.g. VideoInput.source_path), and the order along
    // the VideoFrames chain stays source, processing nodes, sink. Nodes fed by
    // the sink are left for after the stream.
    for &node_idx in &execution_order {
        exec_ctx.check_cancelled()?;
        let instance = graph.node(node_idx);

        if after_stream.contains(&node_idx) {
            continue;
        } else if node_idx == source_idx {
            let mut source_node = registry
                .create(&instance.node_type, instance.params.clone())
                .with_context(|| {
                    format!(
                        "failed to instantiate source node '{}' of type '{}'",
                        instance.id, instance.node_type
                    )
                })?;
            let source_inputs = resolve_inputs(graph, registry, node_idx, &outputs_by_node)?;
            let source_outputs = source_node
                .execute(&source_inputs, exec_ctx)
                .with_context(|| format!("execution failed for source node '{}'", instance.id))?;
            exec_ctx.check_cancelled()?;
            emit_print_debug_event(
                &instance.id,
                &instance.node_type,
                &source_outputs,
                &mut node_debug_callback,
            );
            source = Some(ctx.create_decoder(source_node.as_mut(), &source_outputs)?);
            outputs_by_node.insert(instance.id.clone(), source_outputs);
        } else if node_idx == sink_idx {
            let mut sink_node = registry
                .create(&instance.node_type, instance.params.clone())
                .with_context(|| {
                    format!(
                        "failed to instantiate sink node '{}' of type '{}'",
                        instance.id, instance.node_type
                    )
                })?;
            let sink_inputs = resolve_inputs(graph, registry, node_idx, &outputs_by_node)?;
            // The sink's execute() validates its configuration (output path,
            // source file, codec settings). Its error is the most specific
            // diagnosis available, so surface it instead of guessing outputs
            // from raw params.
            let sink_outputs = sink_node
                .execute(&sink_inputs, exec_ctx)
                .with_context(|| format!("execution failed for sink node '{}'", instance.id))?;
            emit_print_debug_event(
                &instance.id,
                &instance.node_type,
                &sink_outputs,
                &mut node_debug_callback,
            );
            exec_ctx.check_cancelled()?;
            encoder = Some(ctx.create_encoder(sink_node.as_mut(), &sink_inputs, &sink_outputs)?);
            outputs_by_node.insert(instance.id.clone(), sink_outputs);
        } else if processing_order.contains(&node_idx) {
            let mut node = registry
                .create(&instance.node_type, instance.params.clone())
                .with_context(|| {
                    format!(
                        "failed to instantiate node '{}' of type '{}'",
                        instance.id, instance.node_type
                    )
                })?;
            let inputs = resolve_inputs(graph, registry, node_idx, &outputs_by_node)?;
            let outputs = if ctx.execute_processing_node(&instance.node_type) {
                node.execute(&inputs, exec_ctx)
                    .with_context(|| format!("execution failed for node '{}'", instance.id))?
            } else {
                HashMap::new()
            };
            exec_ctx.check_cancelled()?;
            emit_print_debug_event(
                &instance.id,
                &instance.node_type,
                &outputs,
                &mut node_debug_callback,
            );
            outputs_by_node.insert(instance.id.clone(), outputs);

            let is_interpolator = ctx.is_interpolator_type(&instance.node_type);
            let node_stages = ctx.create_stages(node, &inputs, is_interpolator)?;
            stages.extend(node_stages);
        } else {
            execute_scalar_node(
                graph,
                registry,
                node_idx,
                &mut outputs_by_node,
                exec_ctx,
                &mut node_debug_callback,
            )?;
        }
    }

    let (decoder, total_frames) =
        source.ok_or_else(|| anyhow!("no source node found in VideoFrames pipeline"))?;
    let encoder = encoder.ok_or_else(|| anyhow!("no sink node found in VideoFrames pipeline"))?;
    let total_output_frames = ctx.total_output_frames().or(total_frames);

    let after_stream = AfterStreamNodes {
        order: execution_order
            .into_iter()
            .filter(|node_idx| after_stream.contains(node_idx))
            .collect(),
        outputs_by_node,
    };

    Ok(CompiledPipeline {
        decoder,
        stages,
        encoder,
        total_frames,
        total_output_frames,
        after_stream,
    })
}

/// Runs a node that is not on the VideoFrames chain and records its outputs.
fn execute_scalar_node(
    graph: &PipelineGraph,
    registry: &NodeRegistry,
    node_idx: NodeIndex,
    outputs_by_node: &mut HashMap<String, HashMap<String, PortData>>,
    exec_ctx: &ExecutionContext,
    node_debug_callback: &mut Option<&mut NodeDebugEventCallback<'_>>,
) -> Result<()> {
    let instance = graph.node(node_idx);
    let mut node = registry
        .create(&instance.node_type, instance.params.clone())
        .with_context(|| {
            format!(
                "failed to instantiate param node '{}' of type '{}'",
                instance.id, instance.node_type
            )
        })?;
    let inputs = resolve_inputs(graph, registry, node_idx, outputs_by_node)?;
    let node_outputs = node
        .execute(&inputs, exec_ctx)
        .with_context(|| format!("execution failed for param node '{}'", instance.id))?;
    exec_ctx.check_cancelled()?;
    emit_print_debug_event(
        &instance.id,
        &instance.node_type,
        &node_outputs,
        node_debug_callback,
    );
    outputs_by_node.insert(instance.id.clone(), node_outputs);
    Ok(())
}

/// Every node reachable from `start` along any connection, `start` excluded.
fn nodes_downstream_of(graph: &PipelineGraph, start: NodeIndex) -> HashSet<NodeIndex> {
    let mut downstream = HashSet::new();
    let mut pending = vec![start];
    while let Some(node_idx) = pending.pop() {
        for (target, _) in graph.connections_from(node_idx) {
            if downstream.insert(target) {
                pending.push(target);
            }
        }
    }
    downstream
}

fn emit_print_debug_event(
    node_id: &str,
    node_type: &str,
    outputs: &HashMap<String, PortData>,
    node_debug_callback: &mut Option<&mut NodeDebugEventCallback<'_>>,
) {
    let Some(event) = build_print_debug_value_event(node_id, node_type, outputs) else {
        return;
    };

    if let Some(callback) = node_debug_callback.as_mut() {
        (**callback)(event);
    }
}

use petgraph::Direction;

/// Check whether any node in the graph has a VideoFrames port.
fn has_video_frames_ports(
    graph: &PipelineGraph,
    _registry: &NodeRegistry,
    _execution_order: &[NodeIndex],
) -> Result<bool> {
    Ok(graph.has_video_frames_edges())
}

/// The single source, processing nodes (in execution order) and single sink
/// of a linear VideoFrames pipeline.
pub struct VideoTopology {
    pub source: NodeIndex,
    pub sink: NodeIndex,
    pub processing: Vec<NodeIndex>,
}

/// Classify the nodes on the VideoFrames chain, rejecting anything
/// `compile_graph` cannot run: fan-in/fan-out, several sources or sinks, or
/// a chain with no source or no sink.
pub fn resolve_video_topology(
    graph: &PipelineGraph,
    execution_order: &[NodeIndex],
) -> Result<VideoTopology> {
    check_linear_topology(graph, execution_order)?;

    let mut source: Option<NodeIndex> = None;
    let mut sink: Option<NodeIndex> = None;
    let mut processing: Vec<NodeIndex> = Vec::new();

    for &node_idx in execution_order {
        let incoming_vf = count_video_frames_edges(graph, node_idx, Direction::Incoming);
        let outgoing_vf = count_video_frames_edges(graph, node_idx, Direction::Outgoing);

        if incoming_vf == 0 && outgoing_vf > 0 {
            if source.is_some() {
                bail!(
                    "multiple source nodes detected — compile_graph only supports linear pipelines"
                );
            }
            source = Some(node_idx);
        } else if incoming_vf > 0 && outgoing_vf == 0 {
            if sink.is_some() {
                bail!(
                    "multiple sink nodes detected — compile_graph only supports linear pipelines"
                );
            }
            sink = Some(node_idx);
        } else if incoming_vf > 0 && outgoing_vf > 0 {
            processing.push(node_idx);
        }
    }

    let source = source.ok_or_else(|| anyhow!("no source node found in VideoFrames pipeline"))?;
    let sink = sink.ok_or_else(|| anyhow!("no sink node found in VideoFrames pipeline"))?;

    Ok(VideoTopology {
        source,
        sink,
        processing,
    })
}

/// Validate that the VideoFrames sub-graph is strictly linear: every node has
/// at most 1 incoming VF edge and at most 1 outgoing VF edge.
pub(crate) fn validate_linear_topology(
    graph: &PipelineGraph,
    _registry: &NodeRegistry,
    execution_order: &[NodeIndex],
) -> Result<()> {
    check_linear_topology(graph, execution_order)
}

fn check_linear_topology(graph: &PipelineGraph, execution_order: &[NodeIndex]) -> Result<()> {
    for &node_idx in execution_order {
        let incoming_vf = count_video_frames_edges(graph, node_idx, Direction::Incoming);
        let outgoing_vf = count_video_frames_edges(graph, node_idx, Direction::Outgoing);

        if incoming_vf > 1 {
            let instance = graph.node(node_idx);
            bail!(
                "node '{}' has {} incoming VideoFrames edges — \
                 compile_graph only supports linear pipelines (fan-in detected)",
                instance.id,
                incoming_vf
            );
        }
        if outgoing_vf > 1 {
            let instance = graph.node(node_idx);
            bail!(
                "node '{}' has {} outgoing VideoFrames edges — \
                 compile_graph only supports linear pipelines (fan-out detected)",
                instance.id,
                outgoing_vf
            );
        }
    }
    Ok(())
}

/// Count VideoFrames-typed edges in the given direction for a node.
fn count_video_frames_edges(
    graph: &PipelineGraph,
    node_idx: NodeIndex,
    direction: Direction,
) -> usize {
    let edges = match direction {
        Direction::Incoming => graph.connections_to(node_idx),
        Direction::Outgoing => graph.connections_from(node_idx),
    };
    edges
        .iter()
        .filter(|(_, conn)| conn.port_type == PortType::VideoFrames)
        .count()
}

/// Resolve input port data for a node by reading upstream outputs and applying
/// default values. Mirrors the pattern in `SequentialExecutor::execute()`.
pub(crate) fn resolve_inputs(
    graph: &PipelineGraph,
    registry: &NodeRegistry,
    node_idx: NodeIndex,
    outputs_by_node: &HashMap<String, HashMap<String, PortData>>,
) -> Result<HashMap<String, PortData>> {
    let instance = graph.node(node_idx);
    let node = registry
        .create(&instance.node_type, instance.params.clone())
        .with_context(|| {
            format!(
                "failed to instantiate node '{}' for input resolution",
                instance.id
            )
        })?;
    let input_port_defs = node.input_ports();
    let mut inputs: HashMap<String, PortData> = HashMap::new();

    for (source_idx, connection) in graph.connections_to(node_idx) {
        // Skip VideoFrames connections — those flow through the streaming
        // pipeline, not through execute() parameter passing.
        if connection.port_type == PortType::VideoFrames {
            continue;
        }

        let source_id = &graph.node(source_idx).id;
        let source_outputs = outputs_by_node
            .get(source_id)
            .ok_or_else(|| anyhow!("missing outputs for upstream node '{source_id}'"))?;

        let data = source_outputs.get(&connection.source_port).ok_or_else(|| {
            anyhow!(
                "upstream node '{}' did not produce output '{}'",
                source_id,
                connection.source_port
            )
        })?;

        inputs.insert(connection.target_port.clone(), clone_port_data(data));
    }

    for input_port in input_port_defs {
        if inputs.contains_key(&input_port.name) {
            continue;
        }

        if let Some(param_value) = instance.params.get(&input_port.name) {
            let decoded =
                port_data_from_json(&input_port.port_type, param_value).with_context(|| {
                    format!(
                        "failed to decode param value for '{}.{}'",
                        instance.id, input_port.name
                    )
                })?;
            inputs.insert(input_port.name.clone(), decoded);
            continue;
        }

        if let Some(default_value) = input_port.default_value {
            let decoded =
                port_data_from_json(&input_port.port_type, &default_value).with_context(|| {
                    format!(
                        "failed to decode default value for '{}.{}'",
                        instance.id, input_port.name
                    )
                })?;
            inputs.insert(input_port.name, decoded);
        }
    }

    Ok(inputs)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::debug_event::NodeDebugValueEvent;
    use crate::graph::{NodeInstance, PortConnection};
    use crate::node::PortDefinition;
    use crate::nodes::video_output::VideoOutputNode;
    use std::cell::RefCell;
    use std::path::PathBuf;

    struct MockSourceNode {
        #[allow(dead_code)]
        total_frames: Option<u64>,
    }

    impl Node for MockSourceNode {
        fn node_type(&self) -> &str {
            "mock_source"
        }

        fn input_ports(&self) -> Vec<PortDefinition> {
            vec![]
        }

        fn output_ports(&self) -> Vec<PortDefinition> {
            vec![PortDefinition {
                name: "frames".to_string(),
                port_type: PortType::VideoFrames,
                required: true,
                default_value: None,
            }]
        }

        fn execute(
            &mut self,
            _inputs: &HashMap<String, PortData>,
            _ctx: &ExecutionContext,
        ) -> Result<HashMap<String, PortData>> {
            Ok(HashMap::new())
        }
    }

    /// A source that, like VideoInput, also outputs the path it decodes.
    struct MockPathSourceNode;

    impl Node for MockPathSourceNode {
        fn node_type(&self) -> &str {
            "mock_path_source"
        }

        fn input_ports(&self) -> Vec<PortDefinition> {
            vec![]
        }

        fn output_ports(&self) -> Vec<PortDefinition> {
            vec![
                PortDefinition {
                    name: "frames".to_string(),
                    port_type: PortType::VideoFrames,
                    required: true,
                    default_value: None,
                },
                PortDefinition {
                    name: "source_path".to_string(),
                    port_type: PortType::Path,
                    required: true,
                    default_value: None,
                },
            ]
        }

        fn execute(
            &mut self,
            _inputs: &HashMap<String, PortData>,
            _ctx: &ExecutionContext,
        ) -> Result<HashMap<String, PortData>> {
            Ok(HashMap::from([(
                "source_path".to_string(),
                PortData::Path("/videos/episode-01.mkv".into()),
            )]))
        }
    }

    /// A sink that, like VideoOutput, takes its output path as a scalar input.
    struct MockPathSinkNode;

    impl Node for MockPathSinkNode {
        fn node_type(&self) -> &str {
            "mock_path_sink"
        }

        fn input_ports(&self) -> Vec<PortDefinition> {
            vec![
                PortDefinition {
                    name: "frames".to_string(),
                    port_type: PortType::VideoFrames,
                    required: true,
                    default_value: None,
                },
                PortDefinition {
                    name: "output_path".to_string(),
                    port_type: PortType::Path,
                    required: true,
                    default_value: None,
                },
            ]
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

    struct MockProcessorNode;

    impl Node for MockProcessorNode {
        fn node_type(&self) -> &str {
            "mock_processor"
        }

        fn input_ports(&self) -> Vec<PortDefinition> {
            vec![PortDefinition {
                name: "frames".to_string(),
                port_type: PortType::VideoFrames,
                required: true,
                default_value: None,
            }]
        }

        fn output_ports(&self) -> Vec<PortDefinition> {
            vec![PortDefinition {
                name: "frames".to_string(),
                port_type: PortType::VideoFrames,
                required: true,
                default_value: None,
            }]
        }

        fn execute(
            &mut self,
            _inputs: &HashMap<String, PortData>,
            _ctx: &ExecutionContext,
        ) -> Result<HashMap<String, PortData>> {
            Ok(HashMap::new())
        }
    }

    impl FrameProcessor for MockProcessorNode {
        fn process_frame(&mut self, frame: Frame, _ctx: &ExecutionContext) -> Result<Frame> {
            Ok(frame)
        }
    }

    struct MockInterpolatorNode;

    impl Node for MockInterpolatorNode {
        fn node_type(&self) -> &str {
            "mock_interpolator"
        }

        fn input_ports(&self) -> Vec<PortDefinition> {
            vec![PortDefinition {
                name: "frames".to_string(),
                port_type: PortType::VideoFrames,
                required: true,
                default_value: None,
            }]
        }

        fn output_ports(&self) -> Vec<PortDefinition> {
            vec![PortDefinition {
                name: "frames".to_string(),
                port_type: PortType::VideoFrames,
                required: true,
                default_value: None,
            }]
        }

        fn execute(
            &mut self,
            _inputs: &HashMap<String, PortData>,
            _ctx: &ExecutionContext,
        ) -> Result<HashMap<String, PortData>> {
            Ok(HashMap::new())
        }
    }

    struct MockSinkNode;

    impl Node for MockSinkNode {
        fn node_type(&self) -> &str {
            "mock_sink"
        }

        fn input_ports(&self) -> Vec<PortDefinition> {
            vec![PortDefinition {
                name: "frames".to_string(),
                port_type: PortType::VideoFrames,
                required: true,
                default_value: None,
            }]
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

    #[derive(Clone, Copy)]
    enum PrintCompileRole {
        Param,
        Source,
        Processing,
        Sink,
    }

    impl PrintCompileRole {
        fn from_params(params: &HashMap<String, serde_json::Value>) -> Self {
            match params
                .get("role")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("processing")
            {
                "param" => Self::Param,
                "source" => Self::Source,
                "sink" => Self::Sink,
                _ => Self::Processing,
            }
        }
    }

    struct PrintCompileNode {
        role: PrintCompileRole,
        default_value: String,
    }

    impl Node for PrintCompileNode {
        fn node_type(&self) -> &str {
            "Print"
        }

        fn input_ports(&self) -> Vec<PortDefinition> {
            match self.role {
                PrintCompileRole::Param => vec![],
                PrintCompileRole::Source => vec![PortDefinition {
                    name: "value".to_string(),
                    port_type: PortType::Str,
                    required: true,
                    default_value: None,
                }],
                PrintCompileRole::Processing => vec![
                    PortDefinition {
                        name: "frames".to_string(),
                        port_type: PortType::VideoFrames,
                        required: true,
                        default_value: None,
                    },
                    PortDefinition {
                        name: "value".to_string(),
                        port_type: PortType::Str,
                        required: true,
                        default_value: None,
                    },
                ],
                PrintCompileRole::Sink => vec![
                    PortDefinition {
                        name: "frames".to_string(),
                        port_type: PortType::VideoFrames,
                        required: true,
                        default_value: None,
                    },
                    PortDefinition {
                        name: "value".to_string(),
                        port_type: PortType::Str,
                        required: true,
                        default_value: None,
                    },
                ],
            }
        }

        fn output_ports(&self) -> Vec<PortDefinition> {
            match self.role {
                PrintCompileRole::Param => vec![PortDefinition {
                    name: "value".to_string(),
                    port_type: PortType::Str,
                    required: true,
                    default_value: None,
                }],
                PrintCompileRole::Source => vec![
                    PortDefinition {
                        name: "frames".to_string(),
                        port_type: PortType::VideoFrames,
                        required: true,
                        default_value: None,
                    },
                    PortDefinition {
                        name: "value".to_string(),
                        port_type: PortType::Str,
                        required: true,
                        default_value: None,
                    },
                ],
                PrintCompileRole::Processing => vec![
                    PortDefinition {
                        name: "frames".to_string(),
                        port_type: PortType::VideoFrames,
                        required: true,
                        default_value: None,
                    },
                    PortDefinition {
                        name: "value".to_string(),
                        port_type: PortType::Str,
                        required: true,
                        default_value: None,
                    },
                ],
                PrintCompileRole::Sink => vec![PortDefinition {
                    name: "value".to_string(),
                    port_type: PortType::Str,
                    required: true,
                    default_value: None,
                }],
            }
        }

        fn execute(
            &mut self,
            inputs: &HashMap<String, PortData>,
            _ctx: &ExecutionContext,
        ) -> Result<HashMap<String, PortData>> {
            let value = match self.role {
                PrintCompileRole::Param => self.default_value.clone(),
                PrintCompileRole::Source
                | PrintCompileRole::Processing
                | PrintCompileRole::Sink => match inputs.get("value") {
                    Some(PortData::Str(value)) => value.clone(),
                    _ => self.default_value.clone(),
                },
            };

            Ok(HashMap::from([(
                String::from("value"),
                PortData::Str(value),
            )]))
        }
    }

    struct IntOnlyNode {
        node_type_name: String,
        has_input: bool,
        has_output: bool,
    }

    impl Node for IntOnlyNode {
        fn node_type(&self) -> &str {
            &self.node_type_name
        }

        fn input_ports(&self) -> Vec<PortDefinition> {
            if self.has_input {
                vec![PortDefinition {
                    name: "in".to_string(),
                    port_type: PortType::Int,
                    required: true,
                    default_value: None,
                }]
            } else {
                vec![]
            }
        }

        fn output_ports(&self) -> Vec<PortDefinition> {
            if self.has_output {
                vec![PortDefinition {
                    name: "out".to_string(),
                    port_type: PortType::Int,
                    required: true,
                    default_value: None,
                }]
            } else {
                vec![]
            }
        }

        fn execute(
            &mut self,
            _inputs: &HashMap<String, PortData>,
            _ctx: &ExecutionContext,
        ) -> Result<HashMap<String, PortData>> {
            Ok(HashMap::new())
        }
    }

    struct PassthroughProcessor;

    impl Node for PassthroughProcessor {
        fn node_type(&self) -> &str {
            "passthrough"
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

    impl FrameProcessor for PassthroughProcessor {
        fn process_frame(&mut self, frame: Frame, _ctx: &ExecutionContext) -> Result<Frame> {
            Ok(frame)
        }
    }

    struct DuplicateInterpolator;

    impl FrameInterpolator for DuplicateInterpolator {
        fn interpolate(
            &mut self,
            previous: &Frame,
            _current: &Frame,
            _is_scene_change: bool,
            _ctx: &ExecutionContext,
        ) -> Result<Vec<Frame>> {
            let cloned = match previous {
                Frame::CpuRgb {
                    data,
                    width,
                    height,
                    bit_depth,
                } => Frame::CpuRgb {
                    data: data.clone(),
                    width: *width,
                    height: *height,
                    bit_depth: *bit_depth,
                },
                _ => return Err(anyhow!("unexpected frame type in mock interpolator")),
            };
            Ok(vec![cloned])
        }
    }

    struct MockSink;

    impl FrameSink for MockSink {
        fn write_frame(&mut self, _frame: &Frame) -> Result<()> {
            Ok(())
        }
        fn finish(&mut self) -> Result<()> {
            Ok(())
        }
    }

    struct MockCompileContext {
        decoder_frames: Vec<Frame>,
        total_frames: Option<u64>,
        encoder_settings: RefCell<Option<(String, i64, String)>>,
        encoder_output_path: RefCell<Option<PathBuf>>,
        bound_cancellation: RefCell<Option<tokio::sync::watch::Receiver<bool>>>,
    }

    impl MockCompileContext {
        fn new(num_frames: usize) -> Self {
            let frames: Vec<Frame> = (0..num_frames)
                .map(|i| Frame::CpuRgb {
                    data: vec![i as u8; 3],
                    width: 1,
                    height: 1,
                    bit_depth: 8,
                })
                .collect();
            Self {
                total_frames: Some(num_frames as u64),
                decoder_frames: frames,
                encoder_settings: RefCell::new(None),
                encoder_output_path: RefCell::new(None),
                bound_cancellation: RefCell::new(None),
            }
        }
    }

    impl CompileContext for MockCompileContext {
        fn create_decoder(
            &self,
            _node: &mut dyn Node,
            _outputs: &HashMap<String, PortData>,
        ) -> Result<(Box<dyn Iterator<Item = Result<Frame>> + Send>, Option<u64>)> {
            let frames: Vec<Result<Frame>> = self
                .decoder_frames
                .iter()
                .map(|f| match f {
                    Frame::CpuRgb {
                        data,
                        width,
                        height,
                        bit_depth,
                    } => Ok(Frame::CpuRgb {
                        data: data.clone(),
                        width: *width,
                        height: *height,
                        bit_depth: *bit_depth,
                    }),
                    _ => Err(anyhow!("unsupported frame type")),
                })
                .collect();
            Ok((Box::new(frames.into_iter()), self.total_frames))
        }

        fn create_encoder(
            &self,
            _node: &mut dyn Node,
            inputs: &HashMap<String, PortData>,
            _outputs: &HashMap<String, PortData>,
        ) -> Result<Box<dyn FrameSink>> {
            let codec = match inputs.get("codec") {
                Some(PortData::Str(value)) => value.clone(),
                _ => "libx265".to_string(),
            };
            let crf = match inputs.get("crf") {
                Some(PortData::Int(value)) => *value,
                _ => 18,
            };
            let pixel_format = match inputs.get("pixel_format") {
                Some(PortData::Str(value)) => value.clone(),
                _ => "yuv420p10le".to_string(),
            };
            self.encoder_settings
                .replace(Some((codec, crf, pixel_format)));
            if let Some(PortData::Path(path)) = inputs.get("output_path") {
                self.encoder_output_path.replace(Some(path.clone()));
            }
            Ok(Box::new(MockSink))
        }

        fn create_processor(
            &self,
            _node: Box<dyn Node>,
            _inputs: &HashMap<String, PortData>,
        ) -> Result<Box<dyn FrameProcessor>> {
            Ok(Box::new(PassthroughProcessor))
        }

        fn create_interpolator(
            &self,
            _node: Box<dyn Node>,
            _inputs: &HashMap<String, PortData>,
        ) -> Result<Box<dyn FrameInterpolator>> {
            Ok(Box::new(DuplicateInterpolator))
        }

        fn is_interpolator_type(&self, node_type: &str) -> bool {
            node_type == "mock_interpolator"
        }

        fn bind_execution_context(&self, exec_ctx: &ExecutionContext) {
            self.bound_cancellation
                .replace(exec_ctx.cancellation.clone());
        }
    }

    fn build_video_registry() -> NodeRegistry {
        let mut registry = NodeRegistry::new();

        registry.register("mock_source", |_| {
            Ok(Box::new(MockSourceNode {
                total_frames: Some(10),
            }))
        });

        registry.register("mock_processor", |_| Ok(Box::new(MockProcessorNode)));
        registry.register("mock_interpolator", |_| Ok(Box::new(MockInterpolatorNode)));
        registry.register("mock_sink", |_| Ok(Box::new(MockSinkNode)));
        registry.register("mock_path_source", |_| Ok(Box::new(MockPathSourceNode)));
        registry.register("mock_path_sink", |_| Ok(Box::new(MockPathSinkNode)));
        registry.register("VideoOutput", |_| Ok(Box::new(VideoOutputNode::new())));

        registry.register("int_source", |_| {
            Ok(Box::new(IntOnlyNode {
                node_type_name: "int_source".to_string(),
                has_input: false,
                has_output: true,
            }))
        });

        registry.register("int_process", |_| {
            Ok(Box::new(IntOnlyNode {
                node_type_name: "int_process".to_string(),
                has_input: true,
                has_output: true,
            }))
        });

        registry.register("int_sink", |_| {
            Ok(Box::new(IntOnlyNode {
                node_type_name: "int_sink".to_string(),
                has_input: true,
                has_output: false,
            }))
        });

        registry
    }

    fn build_print_compile_registry() -> NodeRegistry {
        let mut registry = build_video_registry();
        registry.register("Print", |params| {
            let role = PrintCompileRole::from_params(&params);
            let default_value = params
                .get("default_value")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("print-default")
                .to_string();

            Ok(Box::new(PrintCompileNode {
                role,
                default_value,
            }))
        });
        registry
    }

    #[test]
    fn test_compile_linear_three_node_graph() {
        let registry = build_video_registry();
        let compile_ctx = MockCompileContext::new(5);

        let mut graph = PipelineGraph::new();
        graph
            .add_node(NodeInstance {
                id: "source".to_string(),
                node_type: "mock_source".to_string(),
                params: HashMap::new(),
            })
            .unwrap();
        graph
            .add_node(NodeInstance {
                id: "processor".to_string(),
                node_type: "mock_processor".to_string(),
                params: HashMap::new(),
            })
            .unwrap();
        graph
            .add_node(NodeInstance {
                id: "sink".to_string(),
                node_type: "mock_sink".to_string(),
                params: HashMap::new(),
            })
            .unwrap();

        graph
            .add_connection(
                "source",
                PortConnection {
                    source_port: "frames".to_string(),
                    target_port: "frames".to_string(),
                    port_type: PortType::VideoFrames,
                },
                "processor",
            )
            .unwrap();
        graph
            .add_connection(
                "processor",
                PortConnection {
                    source_port: "frames".to_string(),
                    target_port: "frames".to_string(),
                    port_type: PortType::VideoFrames,
                },
                "sink",
            )
            .unwrap();

        let compiled = compile_graph(&graph, &registry, &compile_ctx)
            .expect("linear 3-node graph should compile");

        assert_eq!(
            compiled.stages.len(),
            1,
            "should have exactly 1 processing stage"
        );
        assert!(
            matches!(compiled.stages[0], PipelineStage::Processor(_)),
            "stage should be a Processor"
        );
        assert_eq!(compiled.total_frames, Some(5));
    }

    #[test]
    fn test_compile_graph_with_interpolator() {
        let registry = build_video_registry();
        let compile_ctx = MockCompileContext::new(10);

        let mut graph = PipelineGraph::new();
        graph
            .add_node(NodeInstance {
                id: "source".to_string(),
                node_type: "mock_source".to_string(),
                params: HashMap::new(),
            })
            .unwrap();
        graph
            .add_node(NodeInstance {
                id: "processor".to_string(),
                node_type: "mock_processor".to_string(),
                params: HashMap::new(),
            })
            .unwrap();
        graph
            .add_node(NodeInstance {
                id: "interpolator".to_string(),
                node_type: "mock_interpolator".to_string(),
                params: HashMap::new(),
            })
            .unwrap();
        graph
            .add_node(NodeInstance {
                id: "sink".to_string(),
                node_type: "mock_sink".to_string(),
                params: HashMap::new(),
            })
            .unwrap();

        graph
            .add_connection(
                "source",
                PortConnection {
                    source_port: "frames".to_string(),
                    target_port: "frames".to_string(),
                    port_type: PortType::VideoFrames,
                },
                "processor",
            )
            .unwrap();
        graph
            .add_connection(
                "processor",
                PortConnection {
                    source_port: "frames".to_string(),
                    target_port: "frames".to_string(),
                    port_type: PortType::VideoFrames,
                },
                "interpolator",
            )
            .unwrap();
        graph
            .add_connection(
                "interpolator",
                PortConnection {
                    source_port: "frames".to_string(),
                    target_port: "frames".to_string(),
                    port_type: PortType::VideoFrames,
                },
                "sink",
            )
            .unwrap();

        let compiled = compile_graph(&graph, &registry, &compile_ctx)
            .expect("graph with interpolator should compile");

        assert_eq!(compiled.stages.len(), 2, "should have 2 processing stages");
        assert!(
            matches!(compiled.stages[0], PipelineStage::Processor(_)),
            "first stage should be a Processor"
        );
        assert!(
            matches!(compiled.stages[1], PipelineStage::Interpolator(_)),
            "second stage should be an Interpolator"
        );
        assert_eq!(compiled.total_frames, Some(10));
    }

    #[test]
    fn test_compile_binds_the_job_cancellation_to_the_compile_context() {
        let registry = build_video_registry();
        let compile_ctx = MockCompileContext::new(1);
        let mut graph = PipelineGraph::new();
        for (id, node_type) in [("source", "mock_source"), ("sink", "mock_sink")] {
            graph
                .add_node(NodeInstance {
                    id: id.to_string(),
                    node_type: node_type.to_string(),
                    params: HashMap::new(),
                })
                .unwrap();
        }
        graph
            .add_connection(
                "source",
                PortConnection {
                    source_port: "frames".to_string(),
                    target_port: "frames".to_string(),
                    port_type: PortType::VideoFrames,
                },
                "sink",
            )
            .unwrap();
        let (cancel_tx, cancel_rx) = tokio::sync::watch::channel(false);
        let exec_ctx = ExecutionContext {
            cancellation: Some(cancel_rx),
            ..ExecutionContext::default()
        };

        compile_graph_with_execution_context(&graph, &registry, &compile_ctx, &exec_ctx, None)
            .expect("graph should compile");

        cancel_tx.send(true).unwrap();
        let bound = compile_ctx
            .bound_cancellation
            .borrow()
            .clone()
            .expect("compile must hand the job cancellation to the context");
        assert!(*bound.borrow(), "the bound receiver must follow the job");
    }

    #[test]
    fn test_compile_runs_scalar_nodes_that_consume_frame_chain_outputs() {
        // source.source_path -> PathDivider -> PathJoiner -> sink.output_path,
        // the editor's way to derive an output path from the input path.
        let mut registry = build_video_registry();
        crate::registry::register_all_nodes(&mut registry);
        let compile_ctx = MockCompileContext::new(2);

        let mut graph = PipelineGraph::new();
        for (id, node_type, params) in [
            ("source", "mock_path_source", HashMap::new()),
            ("divide", "PathDivider", HashMap::new()),
            (
                "join",
                "PathJoiner",
                HashMap::from([("file_name".to_string(), serde_json::json!("derived.mkv"))]),
            ),
            ("sink", "mock_path_sink", HashMap::new()),
        ] {
            graph
                .add_node(NodeInstance {
                    id: id.to_string(),
                    node_type: node_type.to_string(),
                    params,
                })
                .unwrap();
        }
        for (from, from_port, to, to_port, port_type) in [
            ("source", "frames", "sink", "frames", PortType::VideoFrames),
            ("source", "source_path", "divide", "path", PortType::Path),
            (
                "divide",
                "parent_path",
                "join",
                "parent_path",
                PortType::Path,
            ),
            ("join", "path", "sink", "output_path", PortType::Path),
        ] {
            graph
                .add_connection(
                    from,
                    PortConnection {
                        source_port: from_port.to_string(),
                        target_port: to_port.to_string(),
                        port_type,
                    },
                    to,
                )
                .unwrap();
        }
        graph.validate(&registry).expect("graph should validate");

        compile_graph(&graph, &registry, &compile_ctx)
            .expect("a graph that validates must compile");

        assert_eq!(
            compile_ctx.encoder_output_path.borrow().as_deref(),
            Some(std::path::Path::new("/videos/derived.mkv"))
        );
    }

    #[test]
    fn test_compile_rejects_fan_out() {
        let registry = build_video_registry();
        let compile_ctx = MockCompileContext::new(5);

        let mut graph = PipelineGraph::new();
        graph
            .add_node(NodeInstance {
                id: "source".to_string(),
                node_type: "mock_source".to_string(),
                params: HashMap::new(),
            })
            .unwrap();
        graph
            .add_node(NodeInstance {
                id: "proc_a".to_string(),
                node_type: "mock_processor".to_string(),
                params: HashMap::new(),
            })
            .unwrap();
        graph
            .add_node(NodeInstance {
                id: "proc_b".to_string(),
                node_type: "mock_processor".to_string(),
                params: HashMap::new(),
            })
            .unwrap();
        graph
            .add_node(NodeInstance {
                id: "sink".to_string(),
                node_type: "mock_sink".to_string(),
                params: HashMap::new(),
            })
            .unwrap();

        graph
            .add_connection(
                "source",
                PortConnection {
                    source_port: "frames".to_string(),
                    target_port: "frames".to_string(),
                    port_type: PortType::VideoFrames,
                },
                "proc_a",
            )
            .unwrap();
        graph
            .add_connection(
                "source",
                PortConnection {
                    source_port: "frames".to_string(),
                    target_port: "frames".to_string(),
                    port_type: PortType::VideoFrames,
                },
                "proc_b",
            )
            .unwrap();
        graph
            .add_connection(
                "proc_a",
                PortConnection {
                    source_port: "frames".to_string(),
                    target_port: "frames".to_string(),
                    port_type: PortType::VideoFrames,
                },
                "sink",
            )
            .unwrap();

        let err = compile_graph(&graph, &registry, &compile_ctx)
            .expect_err("fan-out graph should be rejected");
        let msg = err.to_string();
        assert!(
            msg.contains("fan-out"),
            "error should mention fan-out, got: {msg}"
        );
    }

    #[test]
    fn test_compile_rejects_non_video_frames_graph() {
        let registry = build_video_registry();
        let compile_ctx = MockCompileContext::new(5);

        let mut graph = PipelineGraph::new();
        graph
            .add_node(NodeInstance {
                id: "src".to_string(),
                node_type: "int_source".to_string(),
                params: HashMap::new(),
            })
            .unwrap();
        graph
            .add_node(NodeInstance {
                id: "proc".to_string(),
                node_type: "int_process".to_string(),
                params: HashMap::new(),
            })
            .unwrap();
        graph
            .add_node(NodeInstance {
                id: "snk".to_string(),
                node_type: "int_sink".to_string(),
                params: HashMap::new(),
            })
            .unwrap();

        graph
            .add_connection(
                "src",
                PortConnection {
                    source_port: "out".to_string(),
                    target_port: "in".to_string(),
                    port_type: PortType::Int,
                },
                "proc",
            )
            .unwrap();
        graph
            .add_connection(
                "proc",
                PortConnection {
                    source_port: "out".to_string(),
                    target_port: "in".to_string(),
                    port_type: PortType::Int,
                },
                "snk",
            )
            .unwrap();

        let err = compile_graph(&graph, &registry, &compile_ctx)
            .expect_err("non-VideoFrames graph should be rejected");
        let msg = err.to_string();
        assert!(
            msg.contains("VideoFrames"),
            "error should mention VideoFrames, got: {msg}"
        );
    }

    #[test]
    fn test_compile_rejects_missing_source() {
        let registry = build_video_registry();
        let compile_ctx = MockCompileContext::new(5);

        let mut graph = PipelineGraph::new();
        graph
            .add_node(NodeInstance {
                id: "sink".to_string(),
                node_type: "mock_sink".to_string(),
                params: HashMap::new(),
            })
            .unwrap();

        let err = compile_graph(&graph, &registry, &compile_ctx)
            .expect_err("graph without source should be rejected");
        let msg = err.to_string();
        assert!(
            msg.contains("no source node") || msg.contains("only handles VideoFrames"),
            "error should reject graph, got: {msg}"
        );
    }

    #[test]
    fn test_compile_source_to_sink_no_processing_stages() {
        let registry = build_video_registry();
        let compile_ctx = MockCompileContext::new(3);

        let mut graph = PipelineGraph::new();
        graph
            .add_node(NodeInstance {
                id: "source".to_string(),
                node_type: "mock_source".to_string(),
                params: HashMap::new(),
            })
            .unwrap();
        graph
            .add_node(NodeInstance {
                id: "sink".to_string(),
                node_type: "mock_sink".to_string(),
                params: HashMap::new(),
            })
            .unwrap();

        graph
            .add_connection(
                "source",
                PortConnection {
                    source_port: "frames".to_string(),
                    target_port: "frames".to_string(),
                    port_type: PortType::VideoFrames,
                },
                "sink",
            )
            .unwrap();

        let compiled = compile_graph(&graph, &registry, &compile_ctx)
            .expect("source-to-sink graph should compile");

        assert!(
            compiled.stages.is_empty(),
            "should have no processing stages"
        );
        assert_eq!(compiled.total_frames, Some(3));
    }

    #[test]
    fn test_compile_preserves_custom_sink_encoder_settings() {
        let registry = build_video_registry();
        let compile_ctx = MockCompileContext::new(1);
        let source_file = tempfile::NamedTempFile::new().expect("source fixture should be created");
        let output_path = source_file.path().with_extension("out.mkv");

        let mut graph = PipelineGraph::new();
        graph
            .add_node(NodeInstance {
                id: "source".to_string(),
                node_type: "mock_source".to_string(),
                params: HashMap::new(),
            })
            .expect("source node should be added");
        graph
            .add_node(NodeInstance {
                id: "sink".to_string(),
                node_type: "VideoOutput".to_string(),
                params: HashMap::from([
                    (
                        "source_path".to_string(),
                        serde_json::json!(source_file.path()),
                    ),
                    ("output_path".to_string(), serde_json::json!(output_path)),
                    ("codec".to_string(), serde_json::json!("libx264")),
                    ("crf".to_string(), serde_json::json!(27)),
                    ("pixel_format".to_string(), serde_json::json!("yuv444p")),
                    ("width".to_string(), serde_json::json!(1920)),
                    ("height".to_string(), serde_json::json!(1080)),
                ]),
            })
            .expect("sink node should be added");
        graph
            .add_connection(
                "source",
                PortConnection {
                    source_port: "frames".to_string(),
                    target_port: "frames".to_string(),
                    port_type: PortType::VideoFrames,
                },
                "sink",
            )
            .expect("source -> sink frames connection should be added");

        compile_graph(&graph, &registry, &compile_ctx)
            .expect("source-to-sink graph should compile");

        assert_eq!(
            compile_ctx.encoder_settings.borrow().as_ref(),
            Some(&("libx264".to_string(), 27, "yuv444p".to_string()))
        );
    }

    #[test]
    fn test_compile_reports_sink_execute_error_for_missing_source_file() {
        let registry = build_video_registry();
        let compile_ctx = MockCompileContext::new(1);
        let missing_source = std::env::temp_dir().join(format!(
            "videnoa-compile-missing-source-{}-{}.mkv",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));

        let mut graph = PipelineGraph::new();
        graph
            .add_node(NodeInstance {
                id: "source".to_string(),
                node_type: "mock_source".to_string(),
                params: HashMap::new(),
            })
            .expect("source node should be added");
        graph
            .add_node(NodeInstance {
                id: "sink".to_string(),
                node_type: "VideoOutput".to_string(),
                params: HashMap::from([
                    ("source_path".to_string(), serde_json::json!(missing_source)),
                    (
                        "output_path".to_string(),
                        serde_json::json!(missing_source.with_extension("out.mkv")),
                    ),
                ]),
            })
            .expect("sink node should be added");
        graph
            .add_connection(
                "source",
                PortConnection {
                    source_port: "frames".to_string(),
                    target_port: "frames".to_string(),
                    port_type: PortType::VideoFrames,
                },
                "sink",
            )
            .expect("source -> sink frames connection should be added");

        let err = compile_graph(&graph, &registry, &compile_ctx)
            .expect_err("a missing source file must fail compilation");
        let msg = format!("{err:#}");
        assert!(
            msg.contains("execution failed for sink node 'sink'"),
            "error should name the sink node, got: {msg}"
        );
        assert!(
            msg.contains("source file does not exist"),
            "error should carry VideoOutput's own message, got: {msg}"
        );
        assert!(
            compile_ctx.encoder_settings.borrow().is_none(),
            "encoder must not be created when the sink failed to execute"
        );
    }

    #[test]
    fn test_compile_graph_print_nodes_emit_debug_events_for_all_execution_sites() {
        let registry = build_print_compile_registry();
        let compile_ctx = MockCompileContext::new(2);

        let mut graph = PipelineGraph::new();
        graph
            .add_node(NodeInstance {
                id: "print_param".to_string(),
                node_type: "Print".to_string(),
                params: HashMap::from([
                    (String::from("role"), serde_json::json!("param")),
                    (
                        String::from("default_value"),
                        serde_json::json!("preview-value"),
                    ),
                ]),
            })
            .expect("param print node should be added");
        graph
            .add_node(NodeInstance {
                id: "print_source".to_string(),
                node_type: "Print".to_string(),
                params: HashMap::from([(String::from("role"), serde_json::json!("source"))]),
            })
            .expect("source print node should be added");
        graph
            .add_node(NodeInstance {
                id: "print_processing".to_string(),
                node_type: "Print".to_string(),
                params: HashMap::from([(String::from("role"), serde_json::json!("processing"))]),
            })
            .expect("processing print node should be added");
        graph
            .add_node(NodeInstance {
                id: "print_sink".to_string(),
                node_type: "Print".to_string(),
                params: HashMap::from([(String::from("role"), serde_json::json!("sink"))]),
            })
            .expect("sink print node should be added");

        graph
            .add_connection(
                "print_param",
                PortConnection {
                    source_port: "value".to_string(),
                    target_port: "value".to_string(),
                    port_type: PortType::Str,
                },
                "print_source",
            )
            .expect("param -> source value connection should be added");
        graph
            .add_connection(
                "print_source",
                PortConnection {
                    source_port: "value".to_string(),
                    target_port: "value".to_string(),
                    port_type: PortType::Str,
                },
                "print_processing",
            )
            .expect("source -> processing value connection should be added");
        graph
            .add_connection(
                "print_processing",
                PortConnection {
                    source_port: "value".to_string(),
                    target_port: "value".to_string(),
                    port_type: PortType::Str,
                },
                "print_sink",
            )
            .expect("processing -> sink value connection should be added");

        graph
            .add_connection(
                "print_source",
                PortConnection {
                    source_port: "frames".to_string(),
                    target_port: "frames".to_string(),
                    port_type: PortType::VideoFrames,
                },
                "print_processing",
            )
            .expect("source -> processing frames connection should be added");
        graph
            .add_connection(
                "print_processing",
                PortConnection {
                    source_port: "frames".to_string(),
                    target_port: "frames".to_string(),
                    port_type: PortType::VideoFrames,
                },
                "print_sink",
            )
            .expect("processing -> sink frames connection should be added");

        let mut events: Vec<NodeDebugValueEvent> = Vec::new();
        let mut callback = |event| events.push(event);

        let compiled =
            compile_graph_with_debug_hook(&graph, &registry, &compile_ctx, Some(&mut callback))
                .expect("print compile graph should compile");

        assert_eq!(compiled.stages.len(), 1, "one processing stage expected");
        assert_eq!(
            events.len(),
            4,
            "param/source/processing/sink should emit events"
        );
        assert_eq!(
            events
                .iter()
                .map(|event| event.node_id.as_str())
                .collect::<Vec<_>>(),
            vec![
                "print_param",
                "print_source",
                "print_processing",
                "print_sink"
            ]
        );
        assert!(events.iter().all(|event| event.node_type == "Print"));
        assert!(events
            .iter()
            .all(|event| event.value_preview == "preview-value"));
    }

    #[test]
    fn after_stream_nodes_ignore_late_cancellation_and_preserve_execution_context() {
        use std::sync::{Arc, Mutex};

        struct ContextRecorderNode {
            seen: Arc<Mutex<Vec<(u32, bool, bool)>>>,
        }

        impl Node for ContextRecorderNode {
            fn node_type(&self) -> &str {
                "context_recorder"
            }

            fn input_ports(&self) -> Vec<PortDefinition> {
                vec![PortDefinition {
                    name: "path".to_string(),
                    port_type: PortType::Path,
                    required: true,
                    default_value: None,
                }]
            }

            fn output_ports(&self) -> Vec<PortDefinition> {
                vec![]
            }

            fn execute(
                &mut self,
                _inputs: &HashMap<String, PortData>,
                ctx: &ExecutionContext,
            ) -> Result<HashMap<String, PortData>> {
                ctx.check_cancelled()?;
                self.seen.lock().unwrap().push((
                    ctx.nesting_depth,
                    ctx.cancellation.is_none(),
                    ctx.staged_output_hook.is_some(),
                ));
                Ok(HashMap::new())
            }
        }

        let seen = Arc::new(Mutex::new(Vec::new()));
        let mut registry = build_video_registry();
        let seen_clone = Arc::clone(&seen);
        registry.register("context_recorder", move |_| {
            Ok(Box::new(ContextRecorderNode {
                seen: Arc::clone(&seen_clone),
            }))
        });

        let source_file = tempfile::NamedTempFile::new().unwrap();
        let output_path = source_file.path().with_extension("out.mkv");
        let mut graph = PipelineGraph::new();
        graph
            .add_node(NodeInstance {
                id: "source".to_string(),
                node_type: "mock_source".to_string(),
                params: HashMap::new(),
            })
            .unwrap();
        graph
            .add_node(NodeInstance {
                id: "sink".to_string(),
                node_type: "VideoOutput".to_string(),
                params: HashMap::from([
                    (
                        "source_path".to_string(),
                        serde_json::json!(source_file.path()),
                    ),
                    ("output_path".to_string(), serde_json::json!(output_path)),
                ]),
            })
            .unwrap();
        graph
            .add_node(NodeInstance {
                id: "after".to_string(),
                node_type: "context_recorder".to_string(),
                params: HashMap::new(),
            })
            .unwrap();
        graph
            .add_connection(
                "source",
                PortConnection {
                    source_port: "frames".to_string(),
                    target_port: "frames".to_string(),
                    port_type: PortType::VideoFrames,
                },
                "sink",
            )
            .unwrap();
        graph
            .add_connection(
                "sink",
                PortConnection {
                    source_port: "output_path".to_string(),
                    target_port: "path".to_string(),
                    port_type: PortType::Path,
                },
                "after",
            )
            .unwrap();

        let compile_ctx = MockCompileContext::new(1);
        let (cancel_tx, cancel_rx) = tokio::sync::watch::channel(false);
        let exec_ctx = ExecutionContext {
            nesting_depth: 2,
            cancellation: Some(cancel_rx),
            staged_output_hook: Some(crate::node::StagedOutputHook::new(|_| Ok(()))),
            ..Default::default()
        };
        let compiled =
            compile_graph_with_execution_context(&graph, &registry, &compile_ctx, &exec_ctx, None)
                .expect("pipeline should compile before cancel");

        // Cancel arrives after publication.
        cancel_tx.send_replace(true);
        compiled
            .after_stream
            .run(&graph, &registry, &exec_ctx, None)
            .expect("after-stream nodes must run even when cancelled after publication");

        assert_eq!(*seen.lock().unwrap(), vec![(2, true, true)]);
    }
}
