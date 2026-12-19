import type { Edge, Node } from '@xyflow/react';
import { create } from 'zustand';
import type {
  NodeParamValue,
  NodeTypeName,
  PipelineNodeData,
  PortType,
  Workflow,
  WorkflowConnection,
  WorkflowInterface,
  WorkflowPort,
} from '../types';
import { MAX_STRING_TEMPLATE_INPUTS } from '../types';
import { useJobStore } from './job-store';
import { useNodeDefinitions } from './node-definitions-store';

const MAX_HISTORY = 50;

/**
 * Params as the editor holds them. The structured params the editor edits as
 * text (`ports`, `interface_*`) are held as JSON strings and parsed back on
 * export; every other value stays the JSON value the workflow holds, so a
 * `null` or a list is saved back unchanged rather than as a string.
 */
export function normalizeParams(
  params: Record<string, unknown>,
): Record<string, NodeParamValue> {
  const out: Record<string, NodeParamValue> = {};
  for (const [k, v] of Object.entries(params)) {
    if (STRUCTURED_EXPORT_PARAM_KEYS.has(k) && typeof v !== 'string') {
      out[k] = JSON.stringify(v);
    } else {
      out[k] = v as NodeParamValue;
    }
  }
  return out;
}

interface HistoryEntry {
  nodes: Node<PipelineNodeData>[];
  edges: Edge[];
}

interface WorkflowState {
  nodes: Node<PipelineNodeData>[];
  edges: Edge[];

  past: HistoryEntry[];
  future: HistoryEntry[];

  setNodes: (nodes: Node<PipelineNodeData>[]) => void;
  setEdges: (edges: Edge[]) => void;
  addNode: (node: Node<PipelineNodeData>) => void;
  removeNode: (nodeId: string) => void;
  /** Merge params into a node; keys set to `undefined` are removed. */
  updateNodeParams: (
    nodeId: string,
    params: Record<string, NodeParamValue | undefined>,
  ) => void;
  /**
   * Store params derived from others (a sub-workflow's fetched interface)
   * without an undo step: the user did not make this change.
   */
  refreshDerivedParams: (nodeId: string, params: Record<string, NodeParamValue>) => void;
  addEdge: (edge: Edge) => void;
  removeEdge: (edgeId: string) => void;
  /** Remove nodes (with their connections) and edges as one undo step. */
  removeElements: (nodeIds: string[], edgeIds: string[]) => void;
  loadWorkflow: (
    workflow: Workflow,
    nodePositions?: Record<string, { x: number; y: number }>,
  ) => void;
  clear: () => void;
  undo: () => void;
  redo: () => void;

  currentFile: { filename: string; name: string; description: string } | null;
  setCurrentFile: (file: { filename: string; name: string; description: string } | null) => void;

  /** Job submitted from this canvas; the editor shows runtime previews only for it. */
  submittedJobId: string | null;
  setSubmittedJobId: (jobId: string | null) => void;

  /**
   * Bumped by every load and clear. A save or run captures it when it starts
   * and applies its result to the canvas only while it is unchanged: a late
   * answer belongs to the document it was started from, not the one shown now.
   */
  documentGeneration: number;

  /** Fingerprint of the graph as last loaded, cleared or saved; see `selectIsDirty`. */
  savedFingerprint: string;
  /**
   * Record a graph as saved: the one passed (as it was when the save started,
   * so edits made while it ran stay unsaved) or else the current one.
   */
  markSaved: (saved?: { nodes: Node<PipelineNodeData>[]; edges: Edge[] }) => void;

  exportWorkflow: () => Workflow;
}

function mergeParams(
  current: Record<string, NodeParamValue>,
  updates: Record<string, NodeParamValue | undefined>,
): Record<string, NodeParamValue> {
  const merged = { ...current };
  for (const [key, value] of Object.entries(updates)) {
    if (value === undefined) {
      delete merged[key];
    } else {
      merged[key] = value;
    }
  }
  return merged;
}

interface DynamicPortConfig {
  name: string;
  port_type: string;
  default_value?: unknown;
  [key: string]: unknown;
}

const PORT_TYPE_VALUES = new Set<PortType>([
  'VideoFrames',
  'Metadata',
  'Model',
  'Int',
  'Float',
  'Str',
  'Bool',
  'Path',
  'WorkflowPath',
]);

const STRUCTURED_EXPORT_PARAM_KEYS = new Set<string>([
  'ports',
  'interface_inputs',
  'interface_outputs',
]);

/**
 * Param names a node keeps for its own configuration. A WorkflowInput port
 * value is stored under the port's name, so a port named like one of these
 * would overwrite the node's port list when the workflow is run.
 */
export const RESERVED_DYNAMIC_PORT_NAMES: ReadonlySet<string> = STRUCTURED_EXPORT_PARAM_KEYS;

function parseStructuredExportParam(key: string, value: string): unknown {
  if (!STRUCTURED_EXPORT_PARAM_KEYS.has(key)) return value;
  try {
    return JSON.parse(value);
  } catch {
    return value;
  }
}

/**
 * Params the editor refreshes by itself (a Workflow node re-reads its
 * sub-workflow's interface on mount); a change there is not the user's edit.
 */
const DERIVED_PARAM_KEYS = new Set<string>(['interface_inputs', 'interface_outputs']);

/** What Save writes, minus node positions and derived params. */
function graphFingerprint(nodes: Node<PipelineNodeData>[], edges: Edge[]): string {
  return JSON.stringify({
    nodes: nodes.map((n) => [
      n.id,
      n.data.nodeType,
      Object.entries(n.data.params)
        .filter(([key]) => !DERIVED_PARAM_KEYS.has(key))
        .sort(([a], [b]) => a.localeCompare(b)),
    ]),
    edges: edges.map((e) => [e.source, e.sourceHandle, e.target, e.targetHandle]),
  });
}

/** Whether the canvas differs from what was last loaded, cleared or saved. */
export function selectIsDirty(state: WorkflowState): boolean {
  return graphFingerprint(state.nodes, state.edges) !== state.savedFingerprint;
}

function snapshot(state: { nodes: Node<PipelineNodeData>[]; edges: Edge[] }): HistoryEntry {
  return {
    nodes: structuredClone(state.nodes),
    edges: structuredClone(state.edges),
  };
}

function parseIfacePorts(params: Record<string, NodeParamValue>, key: string): WorkflowPort[] {
  const raw = params[key];
  if (!raw || typeof raw !== 'string') return [];
  try {
    return JSON.parse(raw) as WorkflowPort[];
  } catch {
    return [];
  }
}

function toPortType(value: unknown): PortType | undefined {
  if (typeof value !== 'string') return undefined;
  if (!PORT_TYPE_VALUES.has(value as PortType)) return undefined;
  return value as PortType;
}

function resolveDescriptorPortType(
  port: { port_type: string; dynamic_type_param: string | null },
  params: Record<string, NodeParamValue>,
): PortType | undefined {
  if (port.dynamic_type_param) {
    const dynamicType = toPortType(params[port.dynamic_type_param]);
    if (dynamicType) return dynamicType;
  }
  return toPortType(port.port_type);
}

function parseStringTemplateDynamicInputs(
  params: Record<string, NodeParamValue>,
): WorkflowPort[] {
  const raw = params.num_input;
  const parsed = typeof raw === 'number' ? raw : Number(raw ?? 0);
  if (!Number.isFinite(parsed)) return [];
  // The worker refuses more than MAX_STRING_TEMPLATE_INPUTS inputs.
  const count = Math.min(MAX_STRING_TEMPLATE_INPUTS, Math.max(0, Math.floor(parsed)));
  return Array.from({ length: count }, (_, index) => ({
    name: `str${String(index)}`,
    port_type: 'Str',
  }));
}

function resolvePortType(
  nodes: Node<PipelineNodeData>[],
  edge: Edge,
): PortType {
  const descriptors = useNodeDefinitions.getState().descriptors;

  const sourceNode = nodes.find((n) => n.id === edge.source);
  if (sourceNode) {
    const sourceType = sourceNode.data.nodeType as NodeTypeName;
    const desc = descriptors.find((d) => d.node_type === sourceType);
    if (desc) {
      const outputPort = desc.outputs.find((p) => p.name === edge.sourceHandle);
      if (outputPort) {
        const resolved = resolveDescriptorPortType(outputPort, sourceNode.data.params);
        if (resolved) return resolved;
      }
    }
    if (sourceType === 'Workflow') {
      const match = parseIfacePorts(sourceNode.data.params, 'interface_outputs')
        .find((p) => p.name === edge.sourceHandle);
      if (match) return match.port_type as PortType;
    }
    if (sourceType === 'WorkflowInput') {
      const dynPorts = parseDynPorts(sourceNode.data.params);
      const match = dynPorts.find((p) => p.name === edge.sourceHandle);
      if (match) return match.port_type as PortType;
    }
  }

  const targetNode = nodes.find((n) => n.id === edge.target);
  if (targetNode) {
    const targetType = targetNode.data.nodeType as NodeTypeName;
    const desc = descriptors.find((d) => d.node_type === targetType);
    if (desc) {
      const inputPort = desc.inputs.find((p) => p.name === edge.targetHandle);
      if (inputPort) {
        const resolved = resolveDescriptorPortType(inputPort, targetNode.data.params);
        if (resolved) return resolved;
      }
    }
    if (targetType === 'Workflow') {
      const match = parseIfacePorts(targetNode.data.params, 'interface_inputs')
        .find((p) => p.name === edge.targetHandle);
      if (match) return match.port_type as PortType;
    }
    if (targetType === 'StringTemplate') {
      const match = parseStringTemplateDynamicInputs(targetNode.data.params)
        .find((p) => p.name === edge.targetHandle);
      if (match) return match.port_type as PortType;
    }
    if (targetType === 'WorkflowOutput') {
      const dynPorts = parseDynPorts(targetNode.data.params);
      const match = dynPorts.find((p) => p.name === edge.targetHandle);
      if (match) return match.port_type as PortType;
    }
  }

  if (edge.data && typeof edge.data === 'object' && 'port_type' in edge.data) {
    return edge.data.port_type as PortType;
  }

  return 'Str';
}

function parseDynPorts(params: Record<string, NodeParamValue>): WorkflowPort[] {
  const raw = params.ports;
  if (!raw || typeof raw !== 'string') return [];
  try {
    return JSON.parse(raw) as WorkflowPort[];
  } catch {
    return [];
  }
}

function parseDynamicPortConfig(raw: NodeParamValue | undefined): DynamicPortConfig[] {
  if (typeof raw !== 'string') return [];
  try {
    const parsed = JSON.parse(raw);
    if (!Array.isArray(parsed)) return [];

    return parsed.flatMap((entry, index) => {
      if (!entry || typeof entry !== 'object') return [];

      const rawPort = entry as Record<string, unknown>;
      const name = typeof rawPort.name === 'string'
        ? rawPort.name
        : `port_${String(index + 1)}`;
      const port_type = typeof rawPort.port_type === 'string'
        ? rawPort.port_type
        : 'Str';

      return [{ ...rawPort, name, port_type }];
    });
  } catch {
    return [];
  }
}

function normalizeDynamicPortName(rawName: string, index: number): string {
  const trimmed = rawName.trim();
  return trimmed.length > 0 ? trimmed : `port_${String(index + 1)}`;
}

function normalizeDynamicPorts(
  nextPorts: DynamicPortConfig[],
  previousPorts: DynamicPortConfig[],
): DynamicPortConfig[] {
  const normalized = nextPorts.map((port, index) => ({
    ...port,
    name: normalizeDynamicPortName(port.name, index),
  }));

  const reservedNames = new Set<string>();
  const lockedIndexes = new Set<number>();
  // A port that already had a reserved name (from an older file) keeps it, so
  // its connections survive; a new or renamed port cannot take one.
  const previousNames = new Set(previousPorts.map((port) => port.name));
  const isTaken = (name: string) =>
    reservedNames.has(name) || (RESERVED_DYNAMIC_PORT_NAMES.has(name) && !previousNames.has(name));

  normalized.forEach((port, index) => {
    const previousName = previousPorts[index]?.name;
    if (!previousName) return;
    if (port.name !== previousName) return;
    if (reservedNames.has(previousName)) return;
    reservedNames.add(previousName);
    lockedIndexes.add(index);
  });

  const nextSuffix = new Map<string, number>();

  return normalized.map((port, index) => {
    if (lockedIndexes.has(index)) return port;

    const base = port.name;
    let candidate = base;
    let suffix = nextSuffix.get(base) ?? 2;

    while (isTaken(candidate)) {
      candidate = `${base}_${String(suffix)}`;
      suffix += 1;
    }

    nextSuffix.set(base, suffix);
    reservedNames.add(candidate);

    if (candidate === port.name) return port;
    return { ...port, name: candidate };
  });
}

function buildDynamicPortRenameMap(
  previousPorts: DynamicPortConfig[],
  nextPorts: DynamicPortConfig[],
): Map<string, string> {
  const remap = new Map<string, string>();
  const overlap = Math.min(previousPorts.length, nextPorts.length);

  for (let index = 0; index < overlap; index += 1) {
    const previousName = previousPorts[index]?.name;
    const nextName = nextPorts[index]?.name;
    if (!previousName || !nextName || previousName === nextName) continue;
    if (!remap.has(previousName)) {
      remap.set(previousName, nextName);
    }
  }

  return remap;
}

function remapDynamicPortEdgeHandles(
  edges: Edge[],
  nodeId: string,
  side: 'source' | 'target',
  remap: Map<string, string>,
): Edge[] {
  if (remap.size === 0) return edges;

  return edges.map((edge) => {
    if (side === 'source') {
      if (edge.source !== nodeId || !edge.sourceHandle) return edge;
      const nextHandle = remap.get(edge.sourceHandle);
      if (!nextHandle) return edge;
      return { ...edge, sourceHandle: nextHandle };
    }

    if (edge.target !== nodeId || !edge.targetHandle) return edge;
    const nextHandle = remap.get(edge.targetHandle);
    if (!nextHandle) return edge;
    return { ...edge, targetHandle: nextHandle };
  });
}

function dropEdgesOnMissingPorts(
  edges: Edge[],
  nodeId: string,
  side: 'source' | 'target',
  portNames: Set<string>,
): Edge[] {
  const filtered = edges.filter((edge) => {
    const handle = side === 'source'
      ? edge.source === nodeId ? edge.sourceHandle : null
      : edge.target === nodeId ? edge.targetHandle : null;
    return !handle || portNames.has(handle);
  });
  return filtered.length === edges.length ? edges : filtered;
}

const STRING_TEMPLATE_STATIC_INPUTS = ['num_input', 'template', 'strict'] as const;
const WORKFLOW_STATIC_INPUTS = ['workflow_path'] as const;

function pruneDynamicPortEdges(
  edges: Edge[],
  node: Node<PipelineNodeData>,
  mergedParams: Record<string, NodeParamValue>,
  updatedParams: Record<string, NodeParamValue | undefined>,
): Edge[] {
  const nodeType = node.data.nodeType;
  let nextEdges = edges;

  // A cleared num_input field is a half-typed value, not zero inputs.
  if (nodeType === 'StringTemplate' && updatedParams.num_input !== undefined) {
    const desc = useNodeDefinitions
      .getState()
      .descriptors.find((d) => d.node_type === 'StringTemplate');
    const validInputs = new Set<string>([
      ...STRING_TEMPLATE_STATIC_INPUTS,
      ...(desc ? desc.inputs.map((port) => port.name) : []),
      ...parseStringTemplateDynamicInputs(mergedParams).map((port) => port.name),
    ]);
    nextEdges = dropEdgesOnMissingPorts(nextEdges, node.id, 'target', validInputs);
  }

  if (nodeType === 'Workflow') {
    const workflowPathCleared = 'workflow_path' in updatedParams
      && !(typeof mergedParams.workflow_path === 'string' && mergedParams.workflow_path.length > 0);
    const desc = useNodeDefinitions
      .getState()
      .descriptors.find((d) => d.node_type === 'Workflow');

    if (workflowPathCleared || 'interface_inputs' in updatedParams) {
      const validInputs = new Set<string>([
        ...WORKFLOW_STATIC_INPUTS,
        ...(desc ? desc.inputs.map((port) => port.name) : []),
        ...(workflowPathCleared
          ? []
          : parseIfacePorts(mergedParams, 'interface_inputs').map((port) => port.name)),
      ]);
      nextEdges = dropEdgesOnMissingPorts(nextEdges, node.id, 'target', validInputs);
    }

    if (workflowPathCleared || 'interface_outputs' in updatedParams) {
      const validOutputs = new Set<string>([
        ...(desc ? desc.outputs.map((port) => port.name) : []),
        ...(workflowPathCleared
          ? []
          : parseIfacePorts(mergedParams, 'interface_outputs').map((port) => port.name)),
      ]);
      nextEdges = dropEdgesOnMissingPorts(nextEdges, node.id, 'source', validOutputs);
    }
  }

  return nextEdges;
}

function extractWorkflowInterface(
  nodes: Node<PipelineNodeData>[],
): WorkflowInterface | null {
  const inputNodes = nodes.filter((n) => n.data.nodeType === 'WorkflowInput');
  const outputNodes = nodes.filter((n) => n.data.nodeType === 'WorkflowOutput');

  if (inputNodes.length === 0 && outputNodes.length === 0) return null;

  const parsePortConfig = (params: Record<string, NodeParamValue>): WorkflowPort[] => {
    const portsRaw = params.ports;
    if (!portsRaw || typeof portsRaw !== 'string') return [];
    try {
      const parsed = JSON.parse(portsRaw) as Array<{ name: string; port_type: string; default_value?: unknown }>;
      return parsed.map((p) => ({
        name: p.name,
        port_type: p.port_type,
        ...(p.default_value !== undefined ? { default_value: p.default_value } : {}),
      }));
    } catch {
      return [];
    }
  };

  // Every WorkflowInput (or WorkflowOutput) node adds its ports. A name two
  // nodes share is one interface port: a run gives both nodes the same value.
  const collectPorts = (ioNodes: Node<PipelineNodeData>[]): WorkflowPort[] => {
    const seen = new Set<string>();
    return ioNodes.flatMap((n) => parsePortConfig(n.data.params)).filter((port) => {
      if (seen.has(port.name)) return false;
      seen.add(port.name);
      return true;
    });
  };

  return {
    inputs: collectPorts(inputNodes),
    outputs: collectPorts(outputNodes),
  };
}

export const useWorkflowStore = create<WorkflowState>((set, get) => ({
  nodes: [],
  edges: [],
  past: [],
  future: [],
  currentFile: null,
  submittedJobId: null,
  documentGeneration: 0,
  savedFingerprint: graphFingerprint([], []),

  markSaved: (saved) => {
    const { nodes, edges } = saved ?? get();
    set({ savedFingerprint: graphFingerprint(nodes, edges) });
  },

  setNodes: (nodes) => {
    const state = get();
    set({
      past: [...state.past, snapshot(state)].slice(-MAX_HISTORY),
      future: [],
      nodes,
    });
  },

  setEdges: (edges) => {
    const state = get();
    set({
      past: [...state.past, snapshot(state)].slice(-MAX_HISTORY),
      future: [],
      edges,
    });
  },

  addNode: (node) => {
    const state = get();
    set({
      past: [...state.past, snapshot(state)].slice(-MAX_HISTORY),
      future: [],
      nodes: [...state.nodes, node],
    });
  },

  removeNode: (nodeId) => {
    const state = get();
    set({
      past: [...state.past, snapshot(state)].slice(-MAX_HISTORY),
      future: [],
      nodes: state.nodes.filter((n) => n.id !== nodeId),
      edges: state.edges.filter(
        (e) => e.source !== nodeId && e.target !== nodeId,
      ),
    });
  },

  updateNodeParams: (nodeId, params) => {
    const state = get();

    let nextParams = params;
    let nextEdges = state.edges;

    const targetNode = state.nodes.find((n) => n.id === nodeId);
    const nodeType = targetNode?.data.nodeType;

    if (
      targetNode
      && (nodeType === 'WorkflowInput' || nodeType === 'WorkflowOutput')
      && params.ports !== undefined
    ) {
      const previousPorts = parseDynamicPortConfig(targetNode.data.params.ports);
      const requestedPorts = parseDynamicPortConfig(params.ports);
      const normalizedPorts = normalizeDynamicPorts(requestedPorts, previousPorts);
      // Ports line up by index only for a rename or retype; adding or
      // removing one keeps every surviving name, so nothing is remapped.
      const remap = previousPorts.length === normalizedPorts.length
        ? buildDynamicPortRenameMap(previousPorts, normalizedPorts)
        : new Map<string, string>();
      const side = nodeType === 'WorkflowInput' ? 'source' : 'target';

      nextParams = {
        ...params,
        ports: JSON.stringify(normalizedPorts),
      };

      nextEdges = dropEdgesOnMissingPorts(
        remapDynamicPortEdgeHandles(state.edges, nodeId, side, remap),
        nodeId,
        side,
        new Set(normalizedPorts.map((port) => port.name)),
      );
    }

    if (
      targetNode
      && nodeType === 'Workflow'
      && 'workflow_path' in nextParams
      && !(typeof nextParams.workflow_path === 'string' && nextParams.workflow_path.length > 0)
    ) {
      nextParams = {
        interface_inputs: undefined,
        interface_outputs: undefined,
        ...nextParams,
      };
    }

    const mergedParams = targetNode ? mergeParams(targetNode.data.params, nextParams) : null;
    if (targetNode && mergedParams) {
      nextEdges = pruneDynamicPortEdges(nextEdges, targetNode, mergedParams, nextParams);
    }

    set({
      past: [...state.past, snapshot(state)].slice(-MAX_HISTORY),
      future: [],
      edges: nextEdges,
      nodes: state.nodes.map((n) =>
        n.id === nodeId && mergedParams
          ? { ...n, data: { ...n.data, params: mergedParams } }
          : n,
      ),
    });
  },

  refreshDerivedParams: (nodeId, params) => {
    const state = get();
    const node = state.nodes.find((n) => n.id === nodeId);
    if (!node) return;
    const paramsChanged = Object.entries(params).some(
      ([key, value]) => node.data.params[key] !== value,
    );
    const mergedParams = paramsChanged ? mergeParams(node.data.params, params) : node.data.params;
    const nextEdges = pruneDynamicPortEdges(state.edges, node, mergedParams, params);
    if (!paramsChanged && nextEdges === state.edges) return;
    set((current) => ({
      edges: nextEdges,
      nodes: paramsChanged
        ? current.nodes.map((n) =>
            n.id === nodeId ? { ...n, data: { ...n.data, params: mergedParams } } : n,
          )
        : current.nodes,
    }));
  },

  addEdge: (edge) => {
    const state = get();
    set({
      past: [...state.past, snapshot(state)].slice(-MAX_HISTORY),
      future: [],
      // An input takes one connection; a new one replaces the old.
      edges: [
        ...state.edges.filter(
          (e) => !(e.target === edge.target && e.targetHandle === edge.targetHandle),
        ),
        edge,
      ],
    });
  },

  removeEdge: (edgeId) => {
    const state = get();
    set({
      past: [...state.past, snapshot(state)].slice(-MAX_HISTORY),
      future: [],
      edges: state.edges.filter((e) => e.id !== edgeId),
    });
  },

  removeElements: (nodeIds, edgeIds) => {
    const state = get();
    const removedNodes = new Set(nodeIds);
    const removedEdges = new Set(edgeIds);
    set({
      past: [...state.past, snapshot(state)].slice(-MAX_HISTORY),
      future: [],
      nodes: state.nodes.filter((n) => !removedNodes.has(n.id)),
      edges: state.edges.filter(
        (e) => !removedEdges.has(e.id) && !removedNodes.has(e.source) && !removedNodes.has(e.target),
      ),
    });
  },

  loadWorkflow: (workflow, nodePositions) => {
    const nodes: Node<PipelineNodeData>[] = workflow.nodes.map((wn, i) => ({
      id: wn.id,
      type: 'pipeline',
      position: nodePositions?.[wn.id] ?? { x: 250 * i, y: 100 },
      data: {
        nodeType: wn.node_type as NodeTypeName,
        params: normalizeParams(wn.params),
      },
    }));

    const edges: Edge[] = workflow.connections.map((conn, i) => ({
      id: `e-${conn.from_node}-${conn.from_port}-${conn.to_node}-${conn.to_port}-${String(i)}`,
      source: conn.from_node,
      sourceHandle: conn.from_port,
      target: conn.to_node,
      targetHandle: conn.to_port,
      data: { port_type: conn.port_type },
    }));

    // History holds only the graph, not the file it belongs to: undoing past
    // a load would show the previous graph under this file's name, and Save
    // would write it there. A load or clear therefore starts a new history.
    set((state) => ({
      past: [],
      future: [],
      nodes,
      edges,
      savedFingerprint: graphFingerprint(nodes, edges),
      currentFile: null,
      submittedJobId: null,
      documentGeneration: state.documentGeneration + 1,
    }));
    useJobStore.getState().unsubscribeFromJob();
  },

  clear: () => {
    set((state) => ({
      past: [],
      future: [],
      nodes: [],
      edges: [],
      savedFingerprint: graphFingerprint([], []),
      currentFile: null,
      submittedJobId: null,
      documentGeneration: state.documentGeneration + 1,
    }));
    useJobStore.getState().unsubscribeFromJob();
  },

  setCurrentFile: (file) => set({ currentFile: file }),

  setSubmittedJobId: (jobId) => set({ submittedJobId: jobId }),

  undo: () => {
    const state = get();
    const previous = state.past.at(-1);
    if (!previous) return;
    set({
      past: state.past.slice(0, -1),
      future: [snapshot(state), ...state.future],
      nodes: previous.nodes,
      edges: previous.edges,
    });
  },

  redo: () => {
    const state = get();
    const next = state.future.at(0);
    if (!next) return;
    set({
      past: [...state.past, snapshot(state)],
      future: state.future.slice(1),
      nodes: next.nodes,
      edges: next.edges,
    });
  },

  exportWorkflow: (): Workflow => {
    const { nodes, edges } = get();

    const workflowNodes = nodes.map((n) => {
      const params: Record<string, unknown> = {};
      for (const [k, v] of Object.entries(n.data.params)) {
        if (typeof v === 'string') {
          params[k] = parseStructuredExportParam(k, v);
        } else {
          params[k] = v;
        }
      }
      return { id: n.id, node_type: n.data.nodeType, params };
    });

    const connections: WorkflowConnection[] = edges.map((edge) => ({
      from_node: edge.source,
      from_port: edge.sourceHandle ?? '',
      to_node: edge.target,
      to_port: edge.targetHandle ?? '',
      port_type: resolvePortType(nodes, edge),
    }));

    const wfInterface = extractWorkflowInterface(nodes);
    if (wfInterface) {
      return { nodes: workflowNodes, connections, interface: wfInterface };
    }

    return { nodes: workflowNodes, connections };
  },
}));
