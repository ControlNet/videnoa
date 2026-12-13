use std::collections::{HashMap, HashSet};

use anyhow::{anyhow, bail, Context, Result};
use petgraph::algo::toposort;
use petgraph::stable_graph::{NodeIndex, StableDiGraph};
use petgraph::visit::{EdgeRef, IntoEdgeReferences};
use petgraph::Direction;
use serde::de::Error as DeError;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::node::PortDefinition;
use crate::nodes::workflow_io::validate_nested_workflow;
use crate::registry::NodeRegistry;
use crate::types::PortType;

type PortDefinitions = (Vec<PortDefinition>, Vec<PortDefinition>);
type NodePortDefinitions = HashMap<NodeIndex, PortDefinitions>;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WorkflowInterface {
    pub inputs: Vec<WorkflowPort>,
    pub outputs: Vec<WorkflowPort>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WorkflowPort {
    pub name: String,
    pub port_type: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_value: Option<serde_json::Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NodeInstance {
    pub id: String,
    pub node_type: String,
    pub params: HashMap<String, serde_json::Value>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PortConnection {
    pub source_port: String,
    pub target_port: String,
    pub port_type: PortType,
}

#[derive(Debug, Clone)]
pub struct PipelineGraph {
    graph: StableDiGraph<NodeInstance, PortConnection>,
    node_ids: HashMap<String, NodeIndex>,
    pub interface: Option<WorkflowInterface>,
}

impl PipelineGraph {
    pub fn new() -> Self {
        Self {
            graph: StableDiGraph::new(),
            node_ids: HashMap::new(),
            interface: None,
        }
    }

    pub fn add_node(&mut self, instance: NodeInstance) -> Result<NodeIndex> {
        if self.node_ids.contains_key(&instance.id) {
            bail!("duplicate node id: {}", instance.id);
        }

        let node_id = instance.id.clone();
        let index = self.graph.add_node(instance);
        self.node_ids.insert(node_id, index);
        Ok(index)
    }

    pub fn add_connection(
        &mut self,
        from_id: &str,
        connection: PortConnection,
        to_id: &str,
    ) -> Result<()> {
        let from_idx = self
            .node_ids
            .get(from_id)
            .copied()
            .ok_or_else(|| anyhow!("unknown source node id: {from_id}"))?;
        let to_idx = self
            .node_ids
            .get(to_id)
            .copied()
            .ok_or_else(|| anyhow!("unknown target node id: {to_id}"))?;

        self.graph.add_edge(from_idx, to_idx, connection);
        Ok(())
    }

    pub fn has_video_frames_edges(&self) -> bool {
        self.graph
            .edge_references()
            .any(|e| e.weight().port_type == PortType::VideoFrames)
    }

    pub fn inject_workflow_input_params(
        &mut self,
        params: &HashMap<String, serde_json::Value>,
    ) -> bool {
        let mut injected = false;
        let node_indices: Vec<_> = self.graph.node_indices().collect();

        for idx in node_indices {
            let Some(node) = self.graph.node_weight_mut(idx) else {
                continue;
            };
            if node.node_type != "WorkflowInput" {
                continue;
            }

            for (key, value) in params {
                if matches!(
                    key.as_str(),
                    "ports" | "interface_inputs" | "interface_outputs"
                ) {
                    continue;
                }

                node.params.insert(key.clone(), value.clone());
                injected = true;
            }
        }

        injected
    }

    pub fn validate(&self, registry: &NodeRegistry) -> Result<()> {
        self.validate_own_nodes(registry)?;

        for node in self.nodes().filter(|node| node.node_type == "Workflow") {
            validate_nested_workflow(&node.params, registry)
                .with_context(|| format!("node '{}' of type 'Workflow'", node.id))?;
        }

        Ok(())
    }

    /// Everything [`validate`](Self::validate) checks except the workflows
    /// that `Workflow` nodes run, which the nested check walks itself.
    pub(crate) fn validate_own_nodes(&self, registry: &NodeRegistry) -> Result<()> {
        self.execution_order()?;

        let definitions = self.collect_port_definitions(registry)?;

        // The executor keeps one value per input port, so a second connection
        // would silently replace the first in whatever order they were saved.
        // VideoFrames fan-in is reported by `validate_video_workflow`.
        let mut fan_in: HashMap<(NodeIndex, &str), usize> = HashMap::new();
        for edge in self
            .graph
            .edge_references()
            .filter(|edge| edge.weight().port_type != PortType::VideoFrames)
        {
            *fan_in
                .entry((edge.target(), edge.weight().target_port.as_str()))
                .or_default() += 1;
        }
        let mut crowded: Vec<_> = fan_in.into_iter().filter(|(_, count)| *count > 1).collect();
        crowded.sort_by_key(|((idx, port), _)| (self.node(*idx).id.clone(), port.to_string()));
        if let Some(((idx, port), count)) = crowded.first() {
            bail!(
                "input port '{}:{}' has {} connections; an input takes at most one",
                self.node(*idx).id,
                port,
                count
            );
        }

        for edge in self.graph.edge_references() {
            let source_idx = edge.source();
            let target_idx = edge.target();
            let connection = edge.weight();

            // VideoFrames connections are virtual topology markers handled by
            // compile_graph / StreamingExecutor — skip port-level validation.
            if connection.port_type == PortType::VideoFrames {
                continue;
            }

            let source_node = self.node(source_idx);
            let target_node = self.node(target_idx);

            let source_outputs = &definitions
                .get(&source_idx)
                .expect("source node should be present")
                .1;
            let target_inputs = &definitions
                .get(&target_idx)
                .expect("target node should be present")
                .0;

            let source_port = source_outputs
                .iter()
                .find(|port| port.name == connection.source_port)
                .ok_or_else(|| {
                    anyhow!(
                        "node '{}' has no output port '{}'",
                        source_node.id,
                        connection.source_port
                    )
                })?;

            let target_port = target_inputs
                .iter()
                .find(|port| port.name == connection.target_port)
                .ok_or_else(|| {
                    anyhow!(
                        "node '{}' has no input port '{}'",
                        target_node.id,
                        connection.target_port
                    )
                })?;

            if !source_port.port_type.is_compatible(&target_port.port_type) {
                bail!(
                    "incompatible port types: '{}:{}' ({:?}) -> '{}:{}' ({:?})",
                    source_node.id,
                    connection.source_port,
                    source_port.port_type,
                    target_node.id,
                    connection.target_port,
                    target_port.port_type
                );
            }

            if !connection.port_type.is_compatible(&source_port.port_type)
                || !connection.port_type.is_compatible(&target_port.port_type)
            {
                bail!(
                    "connection '{}:{}' -> '{}:{}' declares {:?}, but node ports are {:?} -> {:?}",
                    source_node.id,
                    connection.source_port,
                    target_node.id,
                    connection.target_port,
                    connection.port_type,
                    source_port.port_type,
                    target_port.port_type
                );
            }
        }

        // Frame-chain nodes are exempt here so previews can run a workflow
        // whose VideoInput/VideoOutput are not configured yet; jobs must also
        // call `validate_frame_chain_inputs`.
        for (idx, (input_ports, _)) in &definitions {
            if self.has_video_frames_edge(*idx) {
                continue;
            }
            self.check_required_inputs(*idx, input_ports)?;
        }

        Ok(())
    }

    /// Require the non-VideoFrames inputs of every node on the frame chain.
    ///
    /// `validate` skips these nodes, so without this check a `VideoOutput`
    /// without `output_path` or a `SuperResolution` without `model_path` is
    /// accepted and only fails once the job compiles. VideoFrames ports are
    /// satisfied by the VideoFrames edges themselves.
    pub fn validate_frame_chain_inputs(&self, registry: &NodeRegistry) -> Result<()> {
        let definitions = self.collect_port_definitions(registry)?;

        for (idx, (input_ports, _)) in &definitions {
            if !self.has_video_frames_edge(*idx) {
                continue;
            }
            let param_ports: Vec<PortDefinition> = input_ports
                .iter()
                .filter(|port| port.port_type != PortType::VideoFrames)
                .cloned()
                .collect();
            self.check_required_inputs(*idx, &param_ports)?;
        }

        Ok(())
    }

    fn has_video_frames_edge(&self, idx: NodeIndex) -> bool {
        self.graph
            .edges_directed(idx, Direction::Incoming)
            .chain(self.graph.edges_directed(idx, Direction::Outgoing))
            .any(|e| e.weight().port_type == PortType::VideoFrames)
    }

    /// A required input without a default must be fed by a connection or a param.
    fn check_required_inputs(&self, idx: NodeIndex, input_ports: &[PortDefinition]) -> Result<()> {
        let connected_inputs: HashSet<&str> = self
            .connections_to(idx)
            .into_iter()
            .map(|(_, conn)| conn.target_port.as_str())
            .collect();

        let node = self.node(idx);
        for input in input_ports {
            if input.required
                && input.default_value.is_none()
                && !connected_inputs.contains(input.name.as_str())
                && !node.params.contains_key(&input.name)
            {
                bail!(
                    "node '{}' missing required input port '{}'",
                    node.id,
                    input.name
                );
            }
        }
        Ok(())
    }

    pub fn execution_order(&self) -> Result<Vec<NodeIndex>> {
        toposort(&self.graph, None).map_err(|_| anyhow!("cycle detected in pipeline graph"))
    }

    pub fn nodes(&self) -> impl Iterator<Item = &NodeInstance> {
        self.graph.node_weights()
    }

    pub fn node(&self, idx: NodeIndex) -> &NodeInstance {
        self.graph
            .node_weight(idx)
            .expect("node index should be valid")
    }

    pub fn connections_to(&self, idx: NodeIndex) -> Vec<(NodeIndex, &PortConnection)> {
        self.graph
            .edges_directed(idx, Direction::Incoming)
            .map(|edge| (edge.source(), edge.weight()))
            .collect()
    }

    pub fn connections_from(&self, node_idx: NodeIndex) -> Vec<(NodeIndex, &PortConnection)> {
        self.graph
            .edges_directed(node_idx, Direction::Outgoing)
            .map(|edge| (edge.target(), edge.weight()))
            .collect()
    }

    fn collect_port_definitions(&self, registry: &NodeRegistry) -> Result<NodePortDefinitions> {
        let mut definitions = HashMap::new();

        for idx in self.graph.node_indices() {
            let instance = self.node(idx);
            let node = registry
                .create(&instance.node_type, instance.params.clone())
                .with_context(|| {
                    format!(
                        "failed to instantiate node '{}' of type '{}'",
                        instance.id, instance.node_type
                    )
                })?;
            let input_ports = node.input_ports();

            // A renamed or misspelled param would otherwise run with the
            // port's default without any notice.
            let mut keys: Vec<&String> = instance.params.keys().collect();
            keys.sort();
            for key in keys {
                if !input_ports.iter().any(|port| port.name == *key)
                    && !node.accepts_config_param(key)
                {
                    bail!(
                        "node '{}' of type '{}' has unknown param '{key}'",
                        instance.id,
                        instance.node_type
                    );
                }
            }

            definitions.insert(idx, (input_ports, node.output_ports()));
        }

        Ok(definitions)
    }
}

impl Default for PipelineGraph {
    fn default() -> Self {
        Self::new()
    }
}

/// Version of the saved workflow format this build reads and writes.
///
/// Bump it when the format changes in a way older builds would misread, and
/// add the step from the previous version to [`migrate_workflow`].
pub const WORKFLOW_SCHEMA_VERSION: u32 = 1;

/// The version of a workflow saved before `schema_version` existed.
const LEGACY_WORKFLOW_SCHEMA_VERSION: u32 = 1;

/// The `schema_version` of a workflow document; legacy when absent.
fn workflow_schema_version(document: &serde_json::Value) -> Result<u32> {
    match document.get("schema_version") {
        None => Ok(LEGACY_WORKFLOW_SCHEMA_VERSION),
        Some(value) => value
            .as_u64()
            .filter(|version| *version >= 1)
            .and_then(|version| u32::try_from(version).ok())
            .ok_or_else(|| {
                anyhow!("workflow schema_version must be a positive integer, got {value}")
            }),
    }
}

/// Bring a workflow document saved as `version` to the current format.
///
/// All workflow migrations live here, one step per version, e.g.
/// `1 => migrate_v1_to_v2(document)?`. Version 1 is the current format, so
/// there is no step yet.
fn migrate_workflow(document: serde_json::Value, version: u32) -> Result<serde_json::Value> {
    if version > WORKFLOW_SCHEMA_VERSION {
        bail!(
            "workflow schema_version {version} is newer than this version of Videnoa supports \
             ({WORKFLOW_SCHEMA_VERSION}); upgrade Videnoa to open it"
        );
    }
    Ok(document)
}

/// A copy of a workflow document with the current `schema_version`, for a
/// document that does not state one (the editor sends the current format).
pub fn versioned_workflow(document: &serde_json::Value) -> serde_json::Value {
    let mut document = document.clone();
    if let Some(object) = document.as_object_mut() {
        object
            .entry("schema_version")
            .or_insert_with(|| serde_json::json!(WORKFLOW_SCHEMA_VERSION));
    }
    document
}

#[derive(Debug, Serialize, Deserialize)]
struct PipelineGraphSerde {
    /// Read by `migrate_workflow` before this struct is deserialized.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    schema_version: Option<u32>,
    nodes: Vec<NodeInstance>,
    connections: Vec<PipelineConnectionSerde>,
    #[serde(skip_serializing_if = "Option::is_none")]
    interface: Option<WorkflowInterface>,
}

#[derive(Debug, Serialize, Deserialize)]
struct PipelineConnectionSerde {
    from_node: String,
    from_port: String,
    to_node: String,
    to_port: String,
    port_type: PortType,
}

impl Serialize for PipelineGraph {
    fn serialize<S>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let mut nodes: Vec<NodeInstance> = self
            .graph
            .node_indices()
            .map(|idx| self.node(idx).clone())
            .collect();
        nodes.sort_by(|a, b| a.id.cmp(&b.id));

        let mut connections: Vec<PipelineConnectionSerde> = self
            .graph
            .edge_references()
            .map(|edge| {
                let from_node = self.node(edge.source()).id.clone();
                let to_node = self.node(edge.target()).id.clone();
                let weight = edge.weight();

                PipelineConnectionSerde {
                    from_node,
                    from_port: weight.source_port.clone(),
                    to_node,
                    to_port: weight.target_port.clone(),
                    port_type: weight.port_type.clone(),
                }
            })
            .collect();

        connections.sort_by(|a, b| {
            a.from_node
                .cmp(&b.from_node)
                .then_with(|| a.from_port.cmp(&b.from_port))
                .then_with(|| a.to_node.cmp(&b.to_node))
                .then_with(|| a.to_port.cmp(&b.to_port))
                .then_with(|| {
                    port_type_sort_key(&a.port_type).cmp(&port_type_sort_key(&b.port_type))
                })
        });

        PipelineGraphSerde {
            schema_version: Some(WORKFLOW_SCHEMA_VERSION),
            nodes,
            connections,
            interface: self.interface.clone(),
        }
        .serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for PipelineGraph {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let document = serde_json::Value::deserialize(deserializer)?;
        let document = workflow_schema_version(&document)
            .and_then(|version| migrate_workflow(document, version))
            .map_err(D::Error::custom)?;
        let serialized: PipelineGraphSerde =
            serde_json::from_value(document).map_err(D::Error::custom)?;
        let mut graph = PipelineGraph::new();
        graph.interface = serialized.interface;

        for node in serialized.nodes {
            graph.add_node(node).map_err(D::Error::custom)?;
        }

        for connection in serialized.connections {
            graph
                .add_connection(
                    &connection.from_node,
                    PortConnection {
                        source_port: connection.from_port,
                        target_port: connection.to_port,
                        port_type: connection.port_type,
                    },
                    &connection.to_node,
                )
                .map_err(D::Error::custom)?;
        }

        Ok(graph)
    }
}

fn port_type_sort_key(port_type: &PortType) -> u8 {
    match port_type {
        PortType::VideoFrames => 0,
        PortType::Metadata => 1,
        PortType::Model => 2,
        PortType::Int => 3,
        PortType::Float => 4,
        PortType::Str => 5,
        PortType::Bool => 6,
        PortType::Path => 7,
        PortType::WorkflowPath => 8,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::node::{ExecutionContext, Node};
    use crate::registry::build_default_registry;
    use crate::types::PortData;

    struct StaticNode {
        node_type: String,
        inputs: Vec<PortDefinition>,
        outputs: Vec<PortDefinition>,
    }

    impl Node for StaticNode {
        fn node_type(&self) -> &str {
            &self.node_type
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

    fn register_static_node(
        registry: &mut NodeRegistry,
        node_type: &str,
        inputs: Vec<PortDefinition>,
        outputs: Vec<PortDefinition>,
    ) {
        let type_name = node_type.to_string();
        registry.register(node_type, move |_| {
            Ok(Box::new(StaticNode {
                node_type: type_name.clone(),
                inputs: inputs.clone(),
                outputs: outputs.clone(),
            }))
        });
    }

    fn required_port(name: &str, port_type: PortType) -> PortDefinition {
        PortDefinition {
            name: name.to_string(),
            port_type,
            required: true,
            default_value: None,
        }
    }

    #[test]
    fn two_connections_into_one_input_port_are_rejected() {
        let registry = build_default_registry();
        let graph: PipelineGraph = serde_json::from_value(serde_json::json!({
            "nodes": [
                {"id": "a", "node_type": "Constant", "params": {"type": "Str", "value": "first"}},
                {"id": "b", "node_type": "Constant", "params": {"type": "Str", "value": "second"}},
                {"id": "out", "node_type": "WorkflowOutput",
                 "params": {"ports": [{"name": "value", "port_type": "Str"}]}}
            ],
            "connections": [
                {"from_node": "a", "from_port": "value", "to_node": "out", "to_port": "value", "port_type": "Str"},
                {"from_node": "b", "from_port": "value", "to_node": "out", "to_port": "value", "port_type": "Str"}
            ]
        }))
        .unwrap();

        let error = graph.validate(&registry).unwrap_err().to_string();
        assert!(
            error.contains("input port 'out:value' has 2 connections"),
            "unexpected error: {error}"
        );
    }

    #[test]
    fn test_duplicate_node_id_rejected() {
        let mut graph = PipelineGraph::new();
        graph
            .add_node(NodeInstance {
                id: "node".to_string(),
                node_type: "source".to_string(),
                params: HashMap::new(),
            })
            .expect("first node should be added");

        let err = graph
            .add_node(NodeInstance {
                id: "node".to_string(),
                node_type: "sink".to_string(),
                params: HashMap::new(),
            })
            .expect_err("duplicate node id should error");

        assert!(err.to_string().contains("duplicate node id"));
    }

    #[test]
    fn test_cycle_rejection() {
        let mut registry = NodeRegistry::new();
        register_static_node(
            &mut registry,
            "passthrough_int",
            vec![required_port("in", PortType::Int)],
            vec![required_port("out", PortType::Int)],
        );

        let mut graph = PipelineGraph::new();
        for node_id in ["a", "b", "c"] {
            graph
                .add_node(NodeInstance {
                    id: node_id.to_string(),
                    node_type: "passthrough_int".to_string(),
                    params: HashMap::new(),
                })
                .expect("node should be added");
        }

        graph
            .add_connection(
                "a",
                PortConnection {
                    source_port: "out".to_string(),
                    target_port: "in".to_string(),
                    port_type: PortType::Int,
                },
                "b",
            )
            .expect("connection should be added");
        graph
            .add_connection(
                "b",
                PortConnection {
                    source_port: "out".to_string(),
                    target_port: "in".to_string(),
                    port_type: PortType::Int,
                },
                "c",
            )
            .expect("connection should be added");
        graph
            .add_connection(
                "c",
                PortConnection {
                    source_port: "out".to_string(),
                    target_port: "in".to_string(),
                    port_type: PortType::Int,
                },
                "a",
            )
            .expect("connection should be added");

        let err = graph
            .validate(&registry)
            .expect_err("cyclic graph should fail validation");
        assert!(err.to_string().contains("cycle"));
    }

    #[test]
    fn test_type_mismatch_rejection() {
        let mut registry = NodeRegistry::new();
        register_static_node(
            &mut registry,
            "str_source",
            vec![],
            vec![required_port("out", PortType::Str)],
        );
        register_static_node(
            &mut registry,
            "int_sink",
            vec![required_port("in", PortType::Int)],
            vec![],
        );

        let mut graph = PipelineGraph::new();
        graph
            .add_node(NodeInstance {
                id: "source".to_string(),
                node_type: "str_source".to_string(),
                params: HashMap::new(),
            })
            .expect("source node should be added");
        graph
            .add_node(NodeInstance {
                id: "sink".to_string(),
                node_type: "int_sink".to_string(),
                params: HashMap::new(),
            })
            .expect("sink node should be added");
        graph
            .add_connection(
                "source",
                PortConnection {
                    source_port: "out".to_string(),
                    target_port: "in".to_string(),
                    port_type: PortType::Str,
                },
                "sink",
            )
            .expect("connection should be added");

        let err = graph
            .validate(&registry)
            .expect_err("type mismatch should fail validation");
        assert!(err.to_string().contains("incompatible port types"));
    }

    #[test]
    fn test_validate_rejects_legacy_downloader_video_path_output_port() {
        let registry = build_default_registry();

        let mut graph = PipelineGraph::new();
        graph
            .add_node(NodeInstance {
                id: "downloader".to_string(),
                node_type: "Downloader".to_string(),
                params: HashMap::new(),
            })
            .expect("downloader node should be added");
        graph
            .add_node(NodeInstance {
                id: "video_input".to_string(),
                node_type: "VideoInput".to_string(),
                params: HashMap::new(),
            })
            .expect("video input node should be added");
        graph
            .add_connection(
                "downloader",
                PortConnection {
                    source_port: "video_path".to_string(),
                    target_port: "path".to_string(),
                    port_type: PortType::Path,
                },
                "video_input",
            )
            .expect("connection should be added");

        let err = graph
            .validate(&registry)
            .expect_err("legacy downloader output port should fail validation");
        assert_eq!(
            err.to_string(),
            "node 'downloader' has no output port 'video_path'"
        );
    }

    #[test]
    fn test_validate_constant_params_type_drives_output_port_before_execute() {
        let registry = build_default_registry();

        let mut graph = PipelineGraph::new();
        graph
            .add_node(NodeInstance {
                id: "constant".to_string(),
                node_type: "Constant".to_string(),
                params: HashMap::from([
                    ("type".to_string(), serde_json::json!("Str")),
                    ("value".to_string(), serde_json::json!("episode-01")),
                ]),
            })
            .expect("constant node should be added");
        graph
            .add_node(NodeInstance {
                id: "print".to_string(),
                node_type: "Print".to_string(),
                params: HashMap::new(),
            })
            .expect("print node should be added");
        graph
            .add_connection(
                "constant",
                PortConnection {
                    source_port: "value".to_string(),
                    target_port: "value".to_string(),
                    port_type: PortType::Str,
                },
                "print",
            )
            .expect("connection should be added");

        graph
            .validate(&registry)
            .expect("validation should use params.type=Str for Constant output port definition");
    }

    #[test]
    fn test_validate_print_uses_params_value_type() {
        let registry = build_default_registry();

        let mut graph = PipelineGraph::new();
        graph
            .add_node(NodeInstance {
                id: "constant".to_string(),
                node_type: "Constant".to_string(),
                params: HashMap::from([
                    ("type".to_string(), serde_json::json!("Path")),
                    ("value".to_string(), serde_json::json!("/tmp/a.mkv")),
                ]),
            })
            .expect("constant node should be added");
        graph
            .add_node(NodeInstance {
                id: "print".to_string(),
                node_type: "Print".to_string(),
                params: HashMap::from([("value_type".to_string(), serde_json::json!("Path"))]),
            })
            .expect("print node should be added");
        graph
            .add_connection(
                "constant",
                PortConnection {
                    source_port: "value".to_string(),
                    target_port: "value".to_string(),
                    port_type: PortType::Path,
                },
                "print",
            )
            .expect("connection should be added");

        graph
            .validate(&registry)
            .expect("validation should use params.value_type=Path for the Print ports");
    }

    #[test]
    fn test_validate_constant_rejects_invalid_params_type_deterministically() {
        let registry = build_default_registry();

        let mut graph = PipelineGraph::new();
        graph
            .add_node(NodeInstance {
                id: "constant".to_string(),
                node_type: "Constant".to_string(),
                params: HashMap::from([("type".to_string(), serde_json::json!("VideoFrames"))]),
            })
            .expect("constant node should be added");

        let err = match graph.validate(&registry) {
            Ok(_) => panic!("invalid Constant params.type should fail validation"),
            Err(err) => err,
        };

        let full_err = format!("{err:#}");
        assert!(full_err.contains("failed to instantiate node 'constant' of type 'Constant'"));
        assert!(full_err.contains(
            "Constant: unsupported type 'VideoFrames', expected one of Int|Float|Str|Bool|Path"
        ));
    }

    fn video_frames(source: &str, target: &str) -> (String, PortConnection, String) {
        (
            source.to_string(),
            PortConnection {
                source_port: "frames".to_string(),
                target_port: "frames".to_string(),
                port_type: PortType::VideoFrames,
            },
            target.to_string(),
        )
    }

    /// VideoInput -> [middle nodes] -> VideoOutput, with `source_path` wired
    /// from the input and `output_path` supplied via `output_params`.
    fn frame_chain_graph(
        middle: &[(&str, &str, HashMap<String, serde_json::Value>)],
        output_params: HashMap<String, serde_json::Value>,
    ) -> PipelineGraph {
        let mut graph = PipelineGraph::new();
        graph
            .add_node(NodeInstance {
                id: "input".to_string(),
                node_type: "VideoInput".to_string(),
                params: HashMap::from([("path".to_string(), serde_json::json!("/tmp/in.mkv"))]),
            })
            .expect("input node should be added");
        let mut previous = "input".to_string();
        for (id, node_type, params) in middle {
            graph
                .add_node(NodeInstance {
                    id: id.to_string(),
                    node_type: node_type.to_string(),
                    params: params.clone(),
                })
                .expect("middle node should be added");
            let (from, conn, to) = video_frames(&previous, id);
            graph
                .add_connection(&from, conn, &to)
                .expect("frames connection should be added");
            previous = id.to_string();
        }
        graph
            .add_node(NodeInstance {
                id: "output".to_string(),
                node_type: "VideoOutput".to_string(),
                params: output_params,
            })
            .expect("output node should be added");
        let (from, conn, to) = video_frames(&previous, "output");
        graph
            .add_connection(&from, conn, &to)
            .expect("frames connection should be added");
        graph
            .add_connection(
                "input",
                PortConnection {
                    source_port: "source_path".to_string(),
                    target_port: "source_path".to_string(),
                    port_type: PortType::Path,
                },
                "output",
            )
            .expect("source_path connection should be added");
        graph
    }

    fn output_path_param() -> HashMap<String, serde_json::Value> {
        HashMap::from([("output_path".to_string(), serde_json::json!("/tmp/out.mkv"))])
    }

    #[test]
    fn test_frame_chain_inputs_reject_video_output_without_output_path() {
        let registry = build_default_registry();
        let graph = frame_chain_graph(&[], HashMap::new());

        graph
            .validate(&registry)
            .expect("validate() stays lenient on frame-chain nodes for previews");
        let err = graph
            .validate_frame_chain_inputs(&registry)
            .expect_err("VideoOutput without output_path must be rejected");
        assert_eq!(
            err.to_string(),
            "node 'output' missing required input port 'output_path'"
        );
    }

    #[test]
    fn test_frame_chain_inputs_reject_resize_without_dimensions() {
        let registry = build_default_registry();
        let graph = frame_chain_graph(&[("resize", "Resize", HashMap::new())], output_path_param());

        let err = graph
            .validate_frame_chain_inputs(&registry)
            .expect_err("Resize without width/height must be rejected");
        assert_eq!(
            err.to_string(),
            "node 'resize' missing required input port 'width'"
        );
    }

    #[test]
    fn test_frame_chain_inputs_reject_super_resolution_without_model_path() {
        let registry = build_default_registry();
        let graph = frame_chain_graph(
            &[("sr", "SuperResolution", HashMap::new())],
            output_path_param(),
        );

        let err = graph
            .validate_frame_chain_inputs(&registry)
            .expect_err("SuperResolution without model_path must be rejected");
        assert_eq!(
            err.to_string(),
            "node 'sr' missing required input port 'model_path'"
        );
    }

    #[test]
    fn test_frame_chain_inputs_accept_complete_super_resolution_chain() {
        let registry = build_default_registry();
        let graph = frame_chain_graph(
            &[(
                "sr",
                "SuperResolution",
                HashMap::from([(
                    "model_path".to_string(),
                    serde_json::json!("/tmp/model.onnx"),
                )]),
            )],
            output_path_param(),
        );

        graph
            .validate(&registry)
            .expect("complete chain should pass validate()");
        graph
            .validate_frame_chain_inputs(&registry)
            .expect("complete chain should pass frame-chain input validation");
    }

    #[test]
    fn test_validate_rejects_unknown_param_key() {
        let registry = build_default_registry();
        let mut graph = PipelineGraph::new();
        graph
            .add_node(NodeInstance {
                id: "join".to_string(),
                node_type: "PathJoiner".to_string(),
                params: HashMap::from([
                    ("file_name".to_string(), serde_json::json!("out.mkv")),
                    ("filename".to_string(), serde_json::json!("out.mkv")),
                ]),
            })
            .expect("node should be added");

        let err = graph
            .validate(&registry)
            .expect_err("a misspelled param must not be ignored");

        assert_eq!(
            err.to_string(),
            "node 'join' of type 'PathJoiner' has unknown param 'filename'"
        );
    }

    #[test]
    fn test_validate_keeps_the_specific_message_for_a_renamed_param() {
        let registry = build_default_registry();
        let mut graph = PipelineGraph::new();
        graph
            .add_node(NodeInstance {
                id: "fi".to_string(),
                node_type: "FrameInterpolation".to_string(),
                params: HashMap::from([(
                    "inference_concurrency".to_string(),
                    serde_json::json!(2),
                )]),
            })
            .expect("node should be added");

        let err = graph
            .validate(&registry)
            .expect_err("the renamed param must be rejected");

        assert!(
            format!("{err:#}").contains("'inference_concurrency' was renamed to 'num_workers'"),
            "{err:#}"
        );
    }

    /// Every key the editor, the presets, the batch endpoint and the job
    /// params write into node params must stay accepted.
    #[test]
    fn test_validate_accepts_every_param_key_the_writers_use() {
        let registry = build_default_registry();
        let dir = tempfile::tempdir().expect("temp dir");
        let nested = dir.path().join("nested.json");
        std::fs::write(&nested, r#"{"nodes": [], "connections": []}"#).expect("write nested");
        let workflow = serde_json::json!({
            "nodes": [
                {"id": "wi", "node_type": "WorkflowInput", "params": {
                    "ports": [{"name": "input", "port_type": "Path"}],
                    "input": "/videos/in.mkv",
                    "output": "/videos/out.mkv"
                }},
                {"id": "wo", "node_type": "WorkflowOutput", "params": {
                    "ports": [{"name": "result", "port_type": "Str"}]
                }},
                {"id": "wf", "node_type": "Workflow", "params": {
                    "workflow_path": nested,
                    "interface_inputs": [],
                    "interface_outputs": []
                }},
                {"id": "template", "node_type": "StringTemplate", "params": {
                    "num_input": 1, "template": "{str0}", "strict": true,
                    "str0": "a", "str3": "left behind when num_input was lowered"
                }},
                {"id": "constant", "node_type": "Constant", "params": {"type": "Str", "value": "x"}},
                {"id": "print", "node_type": "Print", "params": {"value_type": "Str", "value": "x"}},
                {"id": "convert", "node_type": "TypeConversion", "params": {
                    "input_type": "Int", "output_type": "Str", "value": 1
                }}
            ],
            "connections": [
                {"from_node": "template", "from_port": "value", "to_node": "wo", "to_port": "result", "port_type": "Str"}
            ]
        });
        let graph: PipelineGraph = serde_json::from_value(workflow).expect("graph parses");

        graph
            .validate(&registry)
            .expect("config keys written by the editor and the server must validate");
    }

    #[test]
    fn test_shipped_presets_validate() {
        let registry = build_default_registry();
        let presets = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../presets");
        let mut checked = 0;
        for entry in std::fs::read_dir(&presets).expect("presets dir") {
            let path = entry.expect("preset entry").path();
            let document: serde_json::Value =
                serde_json::from_str(&std::fs::read_to_string(&path).expect("read preset"))
                    .expect("preset is JSON");
            let graph: PipelineGraph = serde_json::from_value(document["workflow"].clone())
                .unwrap_or_else(|e| panic!("{}: {e}", path.display()));
            graph
                .validate(&registry)
                .unwrap_or_else(|e| panic!("{}: {e:#}", path.display()));
            checked += 1;
        }
        assert!(checked > 0, "no presets found in {}", presets.display());
    }

    #[test]
    fn test_workflow_json_roundtrip() {
        let mut graph = PipelineGraph::new();
        graph
            .add_node(NodeInstance {
                id: "source".to_string(),
                node_type: "source_node".to_string(),
                params: HashMap::from([(String::from("seed"), serde_json::json!(42))]),
            })
            .expect("source node should be added");
        graph
            .add_node(NodeInstance {
                id: "sink".to_string(),
                node_type: "sink_node".to_string(),
                params: HashMap::new(),
            })
            .expect("sink node should be added");
        graph
            .add_connection(
                "source",
                PortConnection {
                    source_port: "out".to_string(),
                    target_port: "in".to_string(),
                    port_type: PortType::Int,
                },
                "sink",
            )
            .expect("connection should be added");

        let serialized = serde_json::to_value(&graph).expect("graph should serialize");
        assert!(serialized.get("nodes").is_some());
        assert!(serialized.get("connections").is_some());

        let restored: PipelineGraph =
            serde_json::from_value(serialized.clone()).expect("graph should deserialize");
        let reserialized = serde_json::to_value(&restored).expect("graph should reserialize");

        assert_eq!(serialized, reserialized);
    }

    #[test]
    fn test_workflow_without_schema_version_loads_as_version_1_and_saves_it() {
        let legacy = serde_json::json!({
            "nodes": [{"id": "a", "node_type": "Print", "params": {}}],
            "connections": []
        });

        let graph: PipelineGraph =
            serde_json::from_value(legacy).expect("a legacy workflow must still load");
        let saved = serde_json::to_value(&graph).expect("graph should serialize");

        assert_eq!(saved["schema_version"], serde_json::json!(1));
        assert_eq!(WORKFLOW_SCHEMA_VERSION, 1);
    }

    #[test]
    fn test_workflow_with_newer_schema_version_is_rejected() {
        let newer = serde_json::json!({
            "schema_version": WORKFLOW_SCHEMA_VERSION + 1,
            "nodes": [],
            "connections": []
        });

        let err = serde_json::from_value::<PipelineGraph>(newer)
            .expect_err("a workflow from a newer version must not load silently");

        assert_eq!(
            err.to_string(),
            format!(
                "workflow schema_version {} is newer than this version of Videnoa supports \
                 ({WORKFLOW_SCHEMA_VERSION}); upgrade Videnoa to open it",
                WORKFLOW_SCHEMA_VERSION + 1
            )
        );
    }

    #[test]
    fn test_workflow_with_invalid_schema_version_is_rejected() {
        for invalid in [
            serde_json::json!("1"),
            serde_json::json!(0),
            serde_json::json!(-1),
        ] {
            let document = serde_json::json!({
                "schema_version": invalid,
                "nodes": [],
                "connections": []
            });
            let err = serde_json::from_value::<PipelineGraph>(document)
                .expect_err("an invalid schema_version must be rejected");
            assert!(err.to_string().contains("schema_version"), "{err}");
        }
    }

    #[test]
    fn test_versioned_workflow_stamps_the_current_version() {
        let stamped = versioned_workflow(&serde_json::json!({"nodes": [], "connections": []}));
        assert_eq!(
            stamped["schema_version"],
            serde_json::json!(WORKFLOW_SCHEMA_VERSION)
        );
        assert_eq!(
            versioned_workflow(&serde_json::json!(null)),
            serde_json::json!(null)
        );
    }

    #[test]
    fn test_connections_from_linear_graph_returns_outgoing_edge() {
        let mut graph = PipelineGraph::new();
        let source_idx = graph
            .add_node(NodeInstance {
                id: "a".to_string(),
                node_type: "source".to_string(),
                params: HashMap::new(),
            })
            .expect("source node should be added");
        let middle_idx = graph
            .add_node(NodeInstance {
                id: "b".to_string(),
                node_type: "middle".to_string(),
                params: HashMap::new(),
            })
            .expect("middle node should be added");
        let sink_idx = graph
            .add_node(NodeInstance {
                id: "c".to_string(),
                node_type: "sink".to_string(),
                params: HashMap::new(),
            })
            .expect("sink node should be added");

        graph
            .add_connection(
                "a",
                PortConnection {
                    source_port: "out".to_string(),
                    target_port: "in".to_string(),
                    port_type: PortType::Int,
                },
                "b",
            )
            .expect("connection should be added");
        graph
            .add_connection(
                "b",
                PortConnection {
                    source_port: "out".to_string(),
                    target_port: "in".to_string(),
                    port_type: PortType::Int,
                },
                "c",
            )
            .expect("connection should be added");

        let outgoing = graph.connections_from(source_idx);
        assert_eq!(outgoing.len(), 1);
        assert_eq!(outgoing[0].0, middle_idx);
        assert_eq!(outgoing[0].1.source_port, "out");
        assert_eq!(outgoing[0].1.target_port, "in");
        assert_eq!(outgoing[0].1.port_type, PortType::Int);
        assert_ne!(outgoing[0].0, sink_idx);
    }

    #[test]
    fn test_connections_from_returns_empty_for_node_without_outgoing_edges() {
        let mut graph = PipelineGraph::new();
        let source_idx = graph
            .add_node(NodeInstance {
                id: "a".to_string(),
                node_type: "source".to_string(),
                params: HashMap::new(),
            })
            .expect("source node should be added");
        let middle_idx = graph
            .add_node(NodeInstance {
                id: "b".to_string(),
                node_type: "middle".to_string(),
                params: HashMap::new(),
            })
            .expect("middle node should be added");
        let sink_idx = graph
            .add_node(NodeInstance {
                id: "c".to_string(),
                node_type: "sink".to_string(),
                params: HashMap::new(),
            })
            .expect("sink node should be added");

        graph
            .add_connection(
                "a",
                PortConnection {
                    source_port: "out".to_string(),
                    target_port: "in".to_string(),
                    port_type: PortType::Int,
                },
                "b",
            )
            .expect("connection should be added");
        graph
            .add_connection(
                "b",
                PortConnection {
                    source_port: "out".to_string(),
                    target_port: "in".to_string(),
                    port_type: PortType::Int,
                },
                "c",
            )
            .expect("connection should be added");

        assert_eq!(graph.connections_from(source_idx).len(), 1);
        assert_eq!(graph.connections_from(middle_idx).len(), 1);
        assert!(graph.connections_from(sink_idx).is_empty());
    }

    #[test]
    fn test_inject_workflow_input_params_updates_only_workflow_input_nodes() {
        let mut graph = PipelineGraph::new();
        let workflow_input_idx = graph
            .add_node(NodeInstance {
                id: "wi".to_string(),
                node_type: "WorkflowInput".to_string(),
                params: HashMap::from([(
                    "ports".to_string(),
                    serde_json::json!([{"name": "name", "port_type": "Str"}]),
                )]),
            })
            .expect("workflow input node should be added");
        let sink_idx = graph
            .add_node(NodeInstance {
                id: "sink".to_string(),
                node_type: "Print".to_string(),
                params: HashMap::new(),
            })
            .expect("sink node should be added");

        let injected = graph.inject_workflow_input_params(&HashMap::from([
            ("name".to_string(), serde_json::json!("episode-01")),
            ("ports".to_string(), serde_json::json!("ignored")),
        ]));

        assert!(injected, "workflow input params should be injected");
        assert_eq!(
            graph.node(workflow_input_idx).params.get("name"),
            Some(&serde_json::json!("episode-01"))
        );
        assert_eq!(
            graph.node(workflow_input_idx).params.get("ports"),
            Some(&serde_json::json!([{"name": "name", "port_type": "Str"}]))
        );
        assert!(
            !graph.node(sink_idx).params.contains_key("name"),
            "non-WorkflowInput nodes should remain unchanged"
        );
    }
}
