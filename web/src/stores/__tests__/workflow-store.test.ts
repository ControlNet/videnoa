import type { Edge, Node } from '@xyflow/react';
import { beforeEach, describe, expect, it, vi } from 'vitest';

import presetJson from '../../../../presets/anime-2x-interpolation-2x.json';
import type { PipelineNodeData, Workflow, WorkflowPort } from '../../types';
import { useJobStore } from '../job-store';
import type { NodeDescriptor } from '../node-definitions-store';
import { useNodeDefinitions } from '../node-definitions-store';
import { selectIsDirty, useWorkflowStore } from '../workflow-store';

const preset: Workflow = presetJson.workflow as Workflow;

const MOCK_DESCRIPTORS: NodeDescriptor[] = [
  {
    node_type: 'VideoInput',
    display_name: 'Video Input',
    category: 'input',
    accent_color: '#8B5CF6',
    icon: 'file-video',
    inputs: [
      { name: 'path', port_type: 'Path', direction: 'param', required: true, default_value: null, ui_hint: null, enum_options: null, dynamic_type_param: null },
    ],
    outputs: [
      { name: 'frames', port_type: 'VideoFrames', direction: 'stream', required: true, default_value: null, ui_hint: null, enum_options: null, dynamic_type_param: null },
      { name: 'metadata', port_type: 'Metadata', direction: 'stream', required: true, default_value: null, ui_hint: null, enum_options: null, dynamic_type_param: null },
      { name: 'source_path', port_type: 'Path', direction: 'param', required: true, default_value: null, ui_hint: null, enum_options: null, dynamic_type_param: null },
    ],
  },
  {
    node_type: 'SuperResolution',
    display_name: 'Super Resolution',
    category: 'processing',
    accent_color: '#F97316',
    icon: 'microscope',
    inputs: [
      { name: 'frames', port_type: 'VideoFrames', direction: 'stream', required: true, default_value: null, ui_hint: null, enum_options: null, dynamic_type_param: null },
      { name: 'model_path', port_type: 'Path', direction: 'param', required: true, default_value: null, ui_hint: null, enum_options: null, dynamic_type_param: null },
      { name: 'scale', port_type: 'Int', direction: 'param', required: false, default_value: 4, ui_hint: null, enum_options: null, dynamic_type_param: null },
      { name: 'tile_size', port_type: 'Int', direction: 'param', required: false, default_value: 0, ui_hint: null, enum_options: null, dynamic_type_param: null },
      { name: 'backend', port_type: 'Str', direction: 'param', required: false, default_value: 'cuda', ui_hint: null, enum_options: ['cuda', 'tensorrt'], dynamic_type_param: null },
      { name: 'use_iobinding', port_type: 'Bool', direction: 'param', required: false, default_value: false, ui_hint: null, enum_options: null, dynamic_type_param: null },
    ],
    outputs: [
      { name: 'frames', port_type: 'VideoFrames', direction: 'stream', required: true, default_value: null, ui_hint: null, enum_options: null, dynamic_type_param: null },
    ],
  },
  {
    node_type: 'FrameInterpolation',
    display_name: 'Frame Interpolation',
    category: 'processing',
    accent_color: '#06B6D4',
    icon: 'film',
    inputs: [
      { name: 'frames', port_type: 'VideoFrames', direction: 'stream', required: true, default_value: null, ui_hint: null, enum_options: null, dynamic_type_param: null },
      { name: 'model_path', port_type: 'Path', direction: 'param', required: true, default_value: null, ui_hint: null, enum_options: null, dynamic_type_param: null },
      { name: 'multiplier', port_type: 'Int', direction: 'param', required: false, default_value: 2, ui_hint: null, enum_options: null, dynamic_type_param: null },
      { name: 'backend', port_type: 'Str', direction: 'param', required: false, default_value: 'cuda', ui_hint: null, enum_options: ['cuda', 'tensorrt'], dynamic_type_param: null },
      { name: 'use_iobinding', port_type: 'Bool', direction: 'param', required: false, default_value: false, ui_hint: null, enum_options: null, dynamic_type_param: null },
    ],
    outputs: [
      { name: 'frames', port_type: 'VideoFrames', direction: 'stream', required: true, default_value: null, ui_hint: null, enum_options: null, dynamic_type_param: null },
    ],
  },
  {
    node_type: 'VideoOutput',
    display_name: 'Video Output',
    category: 'output',
    accent_color: '#22C55E',
    icon: 'hard-drive',
    inputs: [
      { name: 'frames', port_type: 'VideoFrames', direction: 'stream', required: true, default_value: null, ui_hint: null, enum_options: null, dynamic_type_param: null },
      { name: 'source_path', port_type: 'Path', direction: 'param', required: true, default_value: null, ui_hint: null, enum_options: null, dynamic_type_param: null },
      { name: 'output_path', port_type: 'Path', direction: 'param', required: true, default_value: null, ui_hint: null, enum_options: null, dynamic_type_param: null },
      { name: 'codec', port_type: 'Str', direction: 'param', required: false, default_value: 'libx265', ui_hint: null, enum_options: ['libx265', 'libx264'], dynamic_type_param: null },
      { name: 'crf', port_type: 'Int', direction: 'param', required: false, default_value: 18, ui_hint: null, enum_options: null, dynamic_type_param: null },
      { name: 'pixel_format', port_type: 'Str', direction: 'param', required: false, default_value: 'yuv420p10le', ui_hint: null, enum_options: ['yuv420p10le', 'yuv420p'], dynamic_type_param: null },
      { name: 'width', port_type: 'Int', direction: 'param', required: false, default_value: null, ui_hint: null, enum_options: null, dynamic_type_param: null },
      { name: 'height', port_type: 'Int', direction: 'param', required: false, default_value: null, ui_hint: null, enum_options: null, dynamic_type_param: null },
    ],
    outputs: [
      { name: 'output_path', port_type: 'Path', direction: 'param', required: true, default_value: null, ui_hint: null, enum_options: null, dynamic_type_param: null },
    ],
  },
  {
    node_type: 'WorkflowInput',
    display_name: 'Workflow Input',
    category: 'workflow',
    accent_color: '#8B5CF6',
    icon: 'arrow-down-to-line',
    inputs: [],
    outputs: [],
  },
  {
    node_type: 'WorkflowOutput',
    display_name: 'Workflow Output',
    category: 'workflow',
    accent_color: '#8B5CF6',
    icon: 'arrow-up-from-line',
    inputs: [],
    outputs: [],
  },
  {
    node_type: 'StringTemplate',
    display_name: 'String Template',
    category: 'utility',
    accent_color: '#6366F1',
    icon: 'braces',
    inputs: [
      { name: 'num_input', port_type: 'Int', direction: 'param', required: false, default_value: 0, ui_hint: null, enum_options: null, dynamic_type_param: null },
      { name: 'template', port_type: 'Str', direction: 'param', required: false, default_value: '', ui_hint: null, enum_options: null, dynamic_type_param: null },
      { name: 'strict', port_type: 'Bool', direction: 'param', required: false, default_value: true, ui_hint: null, enum_options: null, dynamic_type_param: null },
    ],
    outputs: [
      { name: 'value', port_type: 'Str', direction: 'param', required: true, default_value: null, ui_hint: null, enum_options: null, dynamic_type_param: null },
    ],
  },
  {
    node_type: 'TypeConversion',
    display_name: 'Type Conversion',
    category: 'utility',
    accent_color: '#6366F1',
    icon: 'arrow-left-right',
    inputs: [
      { name: 'input_type', port_type: 'Str', direction: 'param', required: false, default_value: 'Int', ui_hint: null, enum_options: ['Int', 'Float', 'Str', 'Bool', 'Path'], dynamic_type_param: null },
      { name: 'output_type', port_type: 'Str', direction: 'param', required: false, default_value: 'Int', ui_hint: null, enum_options: ['Int', 'Float', 'Str', 'Bool', 'Path'], dynamic_type_param: null },
      { name: 'value', port_type: 'Int', direction: 'param', required: true, default_value: null, ui_hint: null, enum_options: null, dynamic_type_param: 'input_type' },
    ],
    outputs: [
      { name: 'value', port_type: 'Int', direction: 'param', required: true, default_value: null, ui_hint: null, enum_options: null, dynamic_type_param: 'output_type' },
    ],
  },
];

function makeNode(
  id: string,
  nodeType: PipelineNodeData['nodeType'],
  params: Record<string, string | number | boolean> = {},
): Node<PipelineNodeData> {
  return {
    id,
    type: 'pipeline',
    position: { x: 0, y: 0 },
    data: { nodeType, params },
  };
}

function makeEdge(
  id: string,
  source: string,
  target: string,
  sourceHandle: string,
  targetHandle: string,
): Edge {
  return { id, source, target, sourceHandle, targetHandle };
}

beforeEach(() => {
  useNodeDefinitions.setState({ descriptors: MOCK_DESCRIPTORS, loading: false, error: null });
  useWorkflowStore.setState({
    nodes: [],
    edges: [],
    past: [],
    future: [],
    submittedJobId: null,
  });
});

describe('exportWorkflow', () => {
  it('produces correct JSON structure', () => {
    const nodes = [
      makeNode('input', 'VideoInput', {}),
      makeNode('sr', 'SuperResolution', { model_path: 'test.onnx', scale: 2, tile_size: 0 }),
      makeNode('output', 'VideoOutput', { codec: 'libx265', crf: 18 }),
    ];
    const edges = [
      makeEdge('e1', 'input', 'sr', 'frames', 'frames'),
      makeEdge('e2', 'sr', 'output', 'frames', 'frames'),
    ];
    useWorkflowStore.setState({ nodes, edges });

    const workflow = useWorkflowStore.getState().exportWorkflow();

    expect(workflow.nodes).toHaveLength(3);
    expect(workflow.connections).toHaveLength(2);
    expect(workflow.nodes[0]).toEqual({
      id: 'input',
      node_type: 'VideoInput',
      params: {},
    });
    expect(workflow.connections[0]).toMatchObject({
      from_node: 'input',
      from_port: 'frames',
      to_node: 'sr',
      to_port: 'frames',
    });
  });

  it('sets port_type VideoFrames for frames edges', () => {
    const nodes = [
      makeNode('input', 'VideoInput'),
      makeNode('sr', 'SuperResolution', { model_path: 'x.onnx', scale: 2, tile_size: 0 }),
    ];
    const edges = [makeEdge('e1', 'input', 'sr', 'frames', 'frames')];
    useWorkflowStore.setState({ nodes, edges });

    const workflow = useWorkflowStore.getState().exportWorkflow();

    expect(workflow.connections[0].port_type).toBe('VideoFrames');
  });

  it('resolves TypeConversion output value type from output_type param', () => {
    const nodes = [
      makeNode('conv', 'TypeConversion', { input_type: 'Str', output_type: 'Bool' }),
      makeNode('out', 'VideoOutput'),
    ];
    const edges = [makeEdge('e1', 'conv', 'out', 'value', 'codec')];
    useWorkflowStore.setState({ nodes, edges });

    const workflow = useWorkflowStore.getState().exportWorkflow();

    expect(workflow.connections[0].port_type).toBe('Bool');
  });

  it('uses dynamic output_type when it is a recognized PortType value', () => {
    const nodes = [
      makeNode('conv', 'TypeConversion', { input_type: 'Str', output_type: 'VideoFrames' }),
      makeNode('out', 'VideoOutput'),
    ];
    const edges = [makeEdge('e1', 'conv', 'out', 'value', 'codec')];
    useWorkflowStore.setState({ nodes, edges });

    const workflow = useWorkflowStore.getState().exportWorkflow();

    expect(workflow.connections[0].port_type).toBe('VideoFrames');
  });

  it('resolves StringTemplate dynamic input handles to Str', () => {
    const nodes = [
      makeNode('input', 'VideoInput'),
      makeNode('tpl', 'StringTemplate', { num_input: 2, template: '{str0}-{str1}', strict: true }),
    ];
    const edges = [makeEdge('e1', 'input', 'tpl', 'missing_source_port', 'str1')];
    useWorkflowStore.setState({ nodes, edges });

    const workflow = useWorkflowStore.getState().exportWorkflow();

    expect(workflow.connections[0].port_type).toBe('Str');
  });

  it('resolves TypeConversion input value type from input_type param', () => {
    const nodes = [
      makeNode('input', 'VideoInput'),
      makeNode('conv', 'TypeConversion', { input_type: 'Path', output_type: 'Str' }),
    ];
    const edges = [makeEdge('e1', 'input', 'conv', 'missing_source_port', 'value')];
    useWorkflowStore.setState({ nodes, edges });

    const workflow = useWorkflowStore.getState().exportWorkflow();

    expect(workflow.connections[0].port_type).toBe('Path');
  });

  it('keeps unknown handle fallback as Str', () => {
    const nodes = [
      makeNode('input', 'VideoInput'),
      makeNode('tpl', 'StringTemplate', { num_input: 1, template: '{str0}', strict: true }),
    ];
    const edges = [makeEdge('e1', 'input', 'tpl', 'missing_source_port', 'str3')];
    useWorkflowStore.setState({ nodes, edges });

    const workflow = useWorkflowStore.getState().exportWorkflow();

    expect(workflow.connections[0].port_type).toBe('Str');
  });

  it('preserves JSON-looking literal strings for non-allowlisted params', () => {
    const literal = '{"not":"structured-metadata"}';
    const nodes = [
      makeNode('tpl', 'StringTemplate', { num_input: 1, template: literal, strict: true }),
    ];
    useWorkflowStore.setState({ nodes, edges: [] });

    const workflow = useWorkflowStore.getState().exportWorkflow();

    expect(workflow.nodes[0].params.template).toBe(literal);
  });

  it('parses allowlisted structured params back to arrays/objects', () => {
    const portsJson = JSON.stringify([
      { name: 'input', port_type: 'Path', default_value: '/tmp/video.mkv' },
    ]);
    const ifaceOutputsJson = JSON.stringify([
      { name: 'result', port_type: 'Path' },
    ]);
    const nodes = [
      makeNode('wf-input', 'WorkflowInput', { ports: portsJson }),
      makeNode('wf', 'Workflow', { interface_outputs: ifaceOutputsJson }),
    ];
    useWorkflowStore.setState({ nodes, edges: [] });

    const workflow = useWorkflowStore.getState().exportWorkflow();

    expect(workflow.nodes[0].params.ports).toEqual([
      { name: 'input', port_type: 'Path', default_value: '/tmp/video.mkv' },
    ]);
    expect(workflow.nodes[1].params.interface_outputs).toEqual([
      { name: 'result', port_type: 'Path' },
    ]);
  });
});

describe('updateNodeParams param removal', () => {
  it('removes params set to undefined so they fall back to their defaults', () => {
    useWorkflowStore.setState({
      nodes: [makeNode('video-output', 'VideoOutput', { width: 3840, height: 2160, crf: 16 })],
      edges: [],
    });

    useWorkflowStore.getState().updateNodeParams('video-output', { width: undefined });

    const node = useWorkflowStore.getState().nodes.find((n) => n.id === 'video-output');
    expect(node?.data.params).toEqual({ height: 2160, crf: 16 });
    expect('width' in (node?.data.params ?? {})).toBe(false);
  });
});

describe('updateNodeParams dynamic WorkflowIO ports', () => {
  it('remaps WorkflowInput source handles when a dynamic port is renamed', () => {
    const nodes = [
      makeNode('wf-input', 'WorkflowInput', {
        ports: JSON.stringify([{ name: 'input_path', port_type: 'Path' }]),
      }),
      makeNode('video-output', 'VideoOutput'),
    ];
    const edges = [makeEdge('e1', 'wf-input', 'video-output', 'input_path', 'source_path')];
    useWorkflowStore.setState({ nodes, edges });

    useWorkflowStore.getState().updateNodeParams('wf-input', {
      ports: JSON.stringify([{ name: 'source_path', port_type: 'Path' }]),
    });

    const state = useWorkflowStore.getState();
    const updatedNode = state.nodes.find((node) => node.id === 'wf-input');
    const updatedPorts = JSON.parse(String(updatedNode?.data.params.ports)) as WorkflowPort[];

    expect(updatedPorts[0].name).toBe('source_path');
    expect(state.edges[0].sourceHandle).toBe('source_path');
  });

  it('keeps export/load valid after WorkflowOutput dynamic port rename', () => {
    const nodes = [
      makeNode('video-input', 'VideoInput'),
      makeNode('wf-output', 'WorkflowOutput', {
        ports: JSON.stringify([{ name: 'result', port_type: 'Path' }]),
      }),
    ];
    const edges = [makeEdge('e1', 'video-input', 'wf-output', 'source_path', 'result')];
    useWorkflowStore.setState({ nodes, edges });

    useWorkflowStore.getState().updateNodeParams('wf-output', {
      ports: JSON.stringify([{ name: 'output_path', port_type: 'Path' }]),
    });

    const exported = useWorkflowStore.getState().exportWorkflow();
    expect(exported.connections[0].to_port).toBe('output_path');

    useWorkflowStore.getState().loadWorkflow(exported);

    const reloadedState = useWorkflowStore.getState();
    expect(reloadedState.edges[0].targetHandle).toBe('output_path');

    const reloadedNode = reloadedState.nodes.find((node) => node.id === 'wf-output');
    const reloadedPorts = JSON.parse(String(reloadedNode?.data.params.ports)) as WorkflowPort[];
    expect(reloadedPorts[0].name).toBe('output_path');
  });

  it('resolves duplicate WorkflowInput rename deterministically without duplicate handles', () => {
    const nodes = [
      makeNode('wf-input', 'WorkflowInput', {
        ports: JSON.stringify([
          { name: 'alpha', port_type: 'Str' },
          { name: 'beta', port_type: 'Str' },
        ]),
      }),
      makeNode('tpl-a', 'StringTemplate', { num_input: 1, template: '{str0}', strict: true }),
      makeNode('tpl-b', 'StringTemplate', { num_input: 1, template: '{str0}', strict: true }),
    ];
    const edges = [
      makeEdge('e1', 'wf-input', 'tpl-a', 'alpha', 'str0'),
      makeEdge('e2', 'wf-input', 'tpl-b', 'beta', 'str0'),
    ];
    useWorkflowStore.setState({ nodes, edges });

    useWorkflowStore.getState().updateNodeParams('wf-input', {
      ports: JSON.stringify([
        { name: 'beta', port_type: 'Str' },
        { name: 'beta', port_type: 'Str' },
      ]),
    });

    const state = useWorkflowStore.getState();
    const updatedNode = state.nodes.find((node) => node.id === 'wf-input');
    const updatedPorts = JSON.parse(String(updatedNode?.data.params.ports)) as WorkflowPort[];
    const portNames = updatedPorts.map((port) => port.name);

    expect(portNames).toEqual(['beta_2', 'beta']);
    expect(new Set(portNames).size).toBe(portNames.length);
    expect(state.edges.find((edge) => edge.id === 'e1')?.sourceHandle).toBe('beta_2');
    expect(state.edges.find((edge) => edge.id === 'e2')?.sourceHandle).toBe('beta');
  });
});

describe('refreshDerivedParams', () => {
  it('updates a node without touching undo or redo', () => {
    useWorkflowStore.setState({ nodes: [makeNode('wf', 'Workflow', { workflow_path: 'a.json' })], edges: [] });
    useWorkflowStore.getState().updateNodeParams('wf', { workflow_path: 'b.json' });
    useWorkflowStore.getState().undo();

    useWorkflowStore.getState().refreshDerivedParams('wf', { interface_inputs: '[]' });

    const state = useWorkflowStore.getState();
    expect(state.nodes[0]?.data.params).toEqual({ workflow_path: 'a.json', interface_inputs: '[]' });
    expect(state.past).toHaveLength(0);
    expect(state.future).toHaveLength(1);
  });

  it('keeps the same state when nothing changed', () => {
    useWorkflowStore.setState({ nodes: [makeNode('wf', 'Workflow', { interface_inputs: '[]' })], edges: [] });
    const before = useWorkflowStore.getState().nodes;

    useWorkflowStore.getState().refreshDerivedParams('wf', { interface_inputs: '[]' });

    expect(useWorkflowStore.getState().nodes).toBe(before);
  });

  it('prunes edges on removed Workflow interface inputs and outputs', () => {
    const nodes = [
      makeNode('src', 'Constant', { type: 'Str', value: 'x' }),
      makeNode('wf', 'Workflow', {
        workflow_path: 'sub.json',
        interface_inputs: JSON.stringify([
          { name: 'keep_in', port_type: 'Str' },
          { name: 'drop_in', port_type: 'Str' },
        ]),
        interface_outputs: JSON.stringify([
          { name: 'keep_out', port_type: 'Str' },
          { name: 'drop_out', port_type: 'Str' },
        ]),
      }),
      makeNode('dst', 'Print'),
    ];
    const edges = [
      makeEdge('e-path', 'src', 'wf', 'value', 'workflow_path'),
      makeEdge('e-keep-in', 'src', 'wf', 'value', 'keep_in'),
      makeEdge('e-drop-in', 'src', 'wf', 'value', 'drop_in'),
      makeEdge('e-keep-out', 'wf', 'dst', 'keep_out', 'value'),
      makeEdge('e-drop-out', 'wf', 'dst', 'drop_out', 'value'),
    ];
    useWorkflowStore.setState({ nodes, edges });

    useWorkflowStore.getState().refreshDerivedParams('wf', {
      interface_inputs: JSON.stringify([{ name: 'keep_in', port_type: 'Str' }]),
      interface_outputs: JSON.stringify([{ name: 'keep_out', port_type: 'Str' }]),
    });

    expect(useWorkflowStore.getState().edges.map((edge) => edge.id)).toEqual([
      'e-path',
      'e-keep-in',
      'e-keep-out',
    ]);
  });
});

describe('WorkflowInput reserved and repeated port names', () => {
  it('does not let a new or renamed port take a reserved param name', () => {
    const nodes = [
      makeNode('wf-input', 'WorkflowInput', {
        ports: JSON.stringify([{ name: 'clip', port_type: 'Str' }]),
      }),
    ];
    useWorkflowStore.setState({ nodes, edges: [] });

    useWorkflowStore.getState().updateNodeParams('wf-input', {
      ports: JSON.stringify([
        { name: 'ports', port_type: 'Str' },
        { name: 'interface_inputs', port_type: 'Str' },
      ]),
    });

    const node = useWorkflowStore.getState().nodes[0];
    const names = (JSON.parse(String(node.data.params.ports)) as WorkflowPort[]).map((p) => p.name);
    expect(names).toEqual(['ports_2', 'interface_inputs_2']);
  });

  it('keeps a reserved name an older file already uses, with its connection', () => {
    const nodes = [
      makeNode('wf-input', 'WorkflowInput', {
        ports: JSON.stringify([
          { name: 'first', port_type: 'Str' },
          { name: 'ports', port_type: 'Str' },
        ]),
      }),
      makeNode('tpl', 'StringTemplate', { num_input: 1, template: '{str0}', strict: true }),
    ];
    const edges = [makeEdge('e1', 'wf-input', 'tpl', 'ports', 'str0')];
    useWorkflowStore.setState({ nodes, edges });

    // Removing the first port moves `ports` to index 0.
    useWorkflowStore.getState().updateNodeParams('wf-input', {
      ports: JSON.stringify([{ name: 'ports', port_type: 'Str' }]),
    });

    const state = useWorkflowStore.getState();
    const names = (JSON.parse(String(state.nodes[0].data.params.ports)) as WorkflowPort[]).map((p) => p.name);
    expect(names).toEqual(['ports']);
    expect(state.edges.map((edge) => edge.sourceHandle)).toEqual(['ports']);
  });

  it('exports the ports of every WorkflowInput and WorkflowOutput node', () => {
    useWorkflowStore.setState({
      nodes: [
        makeNode('in-a', 'WorkflowInput', {
          ports: JSON.stringify([{ name: 'a', port_type: 'Str' }, { name: 'shared', port_type: 'Int' }]),
        }),
        makeNode('in-b', 'WorkflowInput', {
          ports: JSON.stringify([{ name: 'b', port_type: 'Path' }, { name: 'shared', port_type: 'Int' }]),
        }),
        makeNode('out-a', 'WorkflowOutput', { ports: JSON.stringify([{ name: 'x', port_type: 'Path' }]) }),
        makeNode('out-b', 'WorkflowOutput', { ports: JSON.stringify([{ name: 'y', port_type: 'Path' }]) }),
      ],
      edges: [],
    });

    const { interface: iface } = useWorkflowStore.getState().exportWorkflow();

    expect(iface?.inputs.map((port) => port.name)).toEqual(['a', 'shared', 'b']);
    expect(iface?.outputs.map((port) => port.name)).toEqual(['x', 'y']);
  });
});

describe('documentGeneration', () => {
  it('changes on every load and clear, and on nothing else', () => {
    const start = useWorkflowStore.getState().documentGeneration;
    useWorkflowStore.getState().loadWorkflow({ nodes: [], connections: [] });
    expect(useWorkflowStore.getState().documentGeneration).toBe(start + 1);
    useWorkflowStore.getState().addNode(makeNode('n1', 'VideoInput'));
    useWorkflowStore.getState().setCurrentFile({ filename: 'a.json', name: 'a', description: '' });
    useWorkflowStore.getState().markSaved();
    expect(useWorkflowStore.getState().documentGeneration).toBe(start + 1);
    useWorkflowStore.getState().clear();
    expect(useWorkflowStore.getState().documentGeneration).toBe(start + 2);
  });
});

describe('updateNodeParams StringTemplate and Workflow port pruning', () => {
  it('keeps StringTemplate edges while the num_input field is cleared', () => {
    const nodes = [
      makeNode('src', 'Constant', { type: 'Str', value: 'hello' }),
      makeNode('tpl', 'StringTemplate', { num_input: 3, template: '{str0}-{str1}-{str2}', strict: true }),
    ];
    const edges = [
      makeEdge('e-str0', 'src', 'tpl', 'value', 'str0'),
      makeEdge('e-str1', 'src', 'tpl', 'value', 'str1'),
      makeEdge('e-str2', 'src', 'tpl', 'value', 'str2'),
    ];
    useWorkflowStore.setState({ nodes, edges });

    useWorkflowStore.getState().updateNodeParams('tpl', { num_input: undefined });
    useWorkflowStore.getState().updateNodeParams('tpl', { num_input: 5 });

    expect(useWorkflowStore.getState().edges.map((edge) => edge.id)).toEqual([
      'e-str0',
      'e-str1',
      'e-str2',
    ]);
  });

  it('prunes StringTemplate edges on removed dynamic inputs when num_input shrinks and restores on undo', () => {
    const nodes = [
      makeNode('src', 'Constant', { type: 'Str', value: 'hello' }),
      makeNode('tpl', 'StringTemplate', { num_input: 3, template: '{str0}-{str1}-{str2}', strict: true }),
      makeNode('dst', 'Print'),
    ];
    const edges = [
      makeEdge('e-template', 'src', 'tpl', 'value', 'template'),
      makeEdge('e-str0', 'src', 'tpl', 'value', 'str0'),
      makeEdge('e-str1', 'src', 'tpl', 'value', 'str1'),
      makeEdge('e-str2', 'src', 'tpl', 'value', 'str2'),
      makeEdge('e-out', 'tpl', 'dst', 'value', 'value'),
    ];
    useWorkflowStore.setState({ nodes, edges });

    useWorkflowStore.getState().updateNodeParams('tpl', { num_input: 1 });
    expect(useWorkflowStore.getState().edges.map((edge) => edge.id)).toEqual([
      'e-template',
      'e-str0',
      'e-out',
    ]);

    useWorkflowStore.getState().undo();
    expect(useWorkflowStore.getState().edges.map((edge) => edge.id)).toEqual([
      'e-template',
      'e-str0',
      'e-str1',
      'e-str2',
      'e-out',
    ]);
  });

  it('prunes Workflow edges when interface params are updated or workflow_path is cleared', () => {
    const nodes = [
      makeNode('src', 'Constant', { type: 'Str', value: 'x' }),
      makeNode('wf', 'Workflow', {
        workflow_path: 'sub.json',
        interface_inputs: JSON.stringify([
          { name: 'a', port_type: 'Str' },
          { name: 'b', port_type: 'Str' },
        ]),
        interface_outputs: JSON.stringify([
          { name: 'out_a', port_type: 'Str' },
          { name: 'out_b', port_type: 'Str' },
        ]),
      }),
      makeNode('dst', 'Print'),
    ];
    const edges = [
      makeEdge('e-in-a', 'src', 'wf', 'value', 'a'),
      makeEdge('e-in-b', 'src', 'wf', 'value', 'b'),
      makeEdge('e-out-a', 'wf', 'dst', 'out_a', 'value'),
      makeEdge('e-out-b', 'wf', 'dst', 'out_b', 'value'),
    ];
    useWorkflowStore.setState({ nodes, edges });

    useWorkflowStore.getState().updateNodeParams('wf', {
      interface_inputs: JSON.stringify([{ name: 'a', port_type: 'Str' }]),
      interface_outputs: JSON.stringify([{ name: 'out_a', port_type: 'Str' }]),
    });
    expect(useWorkflowStore.getState().edges.map((edge) => edge.id)).toEqual([
      'e-in-a',
      'e-out-a',
    ]);

    useWorkflowStore.getState().updateNodeParams('wf', { workflow_path: '' });
    expect(useWorkflowStore.getState().edges).toEqual([]);
  });
});

describe('updateNodeParams dynamic WorkflowIO port removal', () => {
  it('drops only the removed WorkflowInput port edges and leaves the others on their ports', () => {
    const nodes = [
      makeNode('wf-input', 'WorkflowInput', {
        ports: JSON.stringify([
          { name: 'a', port_type: 'Path' },
          { name: 'b', port_type: 'Path' },
        ]),
      }),
      makeNode('x', 'VideoOutput'),
      makeNode('y', 'VideoOutput'),
    ];
    const edges = [
      makeEdge('e-a', 'wf-input', 'x', 'a', 'source_path'),
      makeEdge('e-b', 'wf-input', 'y', 'b', 'source_path'),
    ];
    useWorkflowStore.setState({ nodes, edges });

    useWorkflowStore.getState().updateNodeParams('wf-input', {
      ports: JSON.stringify([{ name: 'b', port_type: 'Path' }]),
    });

    const state = useWorkflowStore.getState();
    expect(state.edges.map((edge) => [edge.id, edge.target, edge.sourceHandle])).toEqual([['e-b', 'y', 'b']]);
  });

  it('drops only the removed WorkflowOutput port edges', () => {
    const nodes = [
      makeNode('video-input', 'VideoInput'),
      makeNode('wf-output', 'WorkflowOutput', {
        ports: JSON.stringify([
          { name: 'first', port_type: 'Path' },
          { name: 'second', port_type: 'Path' },
        ]),
      }),
    ];
    const edges = [
      makeEdge('e-first', 'video-input', 'wf-output', 'source_path', 'first'),
      makeEdge('e-second', 'video-input', 'wf-output', 'source_path', 'second'),
    ];
    useWorkflowStore.setState({ nodes, edges });

    useWorkflowStore.getState().updateNodeParams('wf-output', {
      ports: JSON.stringify([{ name: 'second', port_type: 'Path' }]),
    });

    const state = useWorkflowStore.getState();
    expect(state.edges.map((edge) => [edge.id, edge.targetHandle])).toEqual([['e-second', 'second']]);
  });

  it('drops the edges of a removed last port', () => {
    const nodes = [
      makeNode('wf-input', 'WorkflowInput', {
        ports: JSON.stringify([
          { name: 'a', port_type: 'Path' },
          { name: 'b', port_type: 'Path' },
        ]),
      }),
      makeNode('x', 'VideoOutput'),
      makeNode('y', 'VideoOutput'),
    ];
    const edges = [
      makeEdge('e-a', 'wf-input', 'x', 'a', 'source_path'),
      makeEdge('e-b', 'wf-input', 'y', 'b', 'source_path'),
    ];
    useWorkflowStore.setState({ nodes, edges });

    useWorkflowStore.getState().updateNodeParams('wf-input', {
      ports: JSON.stringify([{ name: 'a', port_type: 'Path' }]),
    });

    const state = useWorkflowStore.getState();
    expect(state.edges.map((edge) => [edge.id, edge.sourceHandle])).toEqual([['e-a', 'a']]);
  });
});

describe('undo / redo', () => {
  it('undoes addNode and redoes it', () => {
    const { addNode, undo, redo } = useWorkflowStore.getState();

    addNode(makeNode('n1', 'VideoInput'));
    expect(useWorkflowStore.getState().nodes).toHaveLength(1);

    undo();
    expect(useWorkflowStore.getState().nodes).toHaveLength(0);

    redo();
    expect(useWorkflowStore.getState().nodes).toHaveLength(1);
    expect(useWorkflowStore.getState().nodes[0].id).toBe('n1');
  });

  // History holds only nodes and edges. Undo after loading B used to bring
  // back A's graph while currentFile still named B, and Save then wrote A's
  // graph into B.json.
  it('does not undo across a workflow load', () => {
    const wfA: Workflow = { nodes: [{ id: 'a1', node_type: 'Print', params: { value: 'A' } }], connections: [] };
    const wfB: Workflow = { nodes: [{ id: 'b1', node_type: 'Print', params: { value: 'B' } }], connections: [] };
    const store = useWorkflowStore.getState();
    store.loadWorkflow(wfA);
    store.setCurrentFile({ filename: 'A.json', name: 'A', description: '' });
    store.loadWorkflow(wfB);
    store.setCurrentFile({ filename: 'B.json', name: 'B', description: '' });

    useWorkflowStore.getState().undo();

    const after = useWorkflowStore.getState();
    expect(after.currentFile?.filename).toBe('B.json');
    expect(after.exportWorkflow().nodes[0].params.value).toBe('B');
    expect(after.past).toHaveLength(0);
    expect(after.future).toHaveLength(0);
  });

  it('does not undo a clear back onto a canvas with no file', () => {
    const store = useWorkflowStore.getState();
    store.addNode(makeNode('n1', 'VideoInput'));
    store.clear();

    useWorkflowStore.getState().undo();

    expect(useWorkflowStore.getState().nodes).toHaveLength(0);
    expect(useWorkflowStore.getState().past).toHaveLength(0);
  });
});

describe('loadWorkflow', () => {
  it('loads preset JSON correctly', () => {
    useWorkflowStore.getState().loadWorkflow(preset);
    const { nodes, edges } = useWorkflowStore.getState();

    expect(nodes).toHaveLength(5);
    expect(edges).toHaveLength(6);

    const nodeIds = nodes.map((n) => n.id);
    expect(nodeIds).toContain('workflow_input');
    expect(nodeIds).toContain('input');
    expect(nodeIds).toContain('sr');
    expect(nodeIds).toContain('fi');
    expect(nodeIds).toContain('output');

    const srNode = nodes.find((n) => n.id === 'sr');
    expect(srNode?.data.nodeType).toBe('SuperResolution');
    expect(srNode?.data.params.scale).toBe(2);
  });
});

describe('addEdge', () => {
  it('replaces the connection already on the target input', () => {
    const { addNode, addEdge, undo } = useWorkflowStore.getState();
    addNode(makeNode('a', 'Constant'));
    addNode(makeNode('b', 'Constant'));
    addNode(makeNode('out', 'Print'));
    addEdge(makeEdge('e1', 'a', 'out', 'value', 'value'));
    addEdge(makeEdge('e2', 'b', 'out', 'value', 'value'));

    expect(useWorkflowStore.getState().edges.map((e) => e.id)).toEqual(['e2']);

    undo();
    expect(useWorkflowStore.getState().edges.map((e) => e.id)).toEqual(['e1']);
  });

  it('keeps connections into other inputs of the same node', () => {
    const { addNode, addEdge } = useWorkflowStore.getState();
    addNode(makeNode('a', 'Constant'));
    addNode(makeNode('t', 'StringTemplate'));
    addEdge(makeEdge('e1', 'a', 't', 'value', 'str0'));
    addEdge(makeEdge('e2', 'a', 't', 'value', 'str1'));

    expect(useWorkflowStore.getState().edges.map((e) => e.id)).toEqual(['e1', 'e2']);
  });
});

describe('clear', () => {
  it('empties all nodes and edges', () => {
    const { addNode, addEdge, clear } = useWorkflowStore.getState();

    addNode(makeNode('a', 'VideoInput'));
    addNode(makeNode('b', 'SuperResolution', { model_path: 'x', scale: 2, tile_size: 0 }));
    addEdge(makeEdge('e1', 'a', 'b', 'frames', 'frames'));

    expect(useWorkflowStore.getState().nodes).toHaveLength(2);
    expect(useWorkflowStore.getState().edges).toHaveLength(1);

    clear();

    expect(useWorkflowStore.getState().nodes).toHaveLength(0);
    expect(useWorkflowStore.getState().edges).toHaveLength(0);
  });

  it('resets currentFile to null', () => {
    useWorkflowStore.getState().setCurrentFile({
      filename: 'test.json',
      name: 'Test',
      description: 'desc',
    });
    expect(useWorkflowStore.getState().currentFile).not.toBeNull();

    useWorkflowStore.getState().clear();

    expect(useWorkflowStore.getState().currentFile).toBeNull();
  });
});

describe('currentFile', () => {
  it('setCurrentFile stores file info', () => {
    const file = { filename: 'my-flow.json', name: 'My Flow', description: 'A flow' };
    useWorkflowStore.getState().setCurrentFile(file);

    expect(useWorkflowStore.getState().currentFile).toEqual(file);
  });

  it('loadWorkflow resets currentFile', () => {
    useWorkflowStore.getState().setCurrentFile({
      filename: 'old.json',
      name: 'Old',
      description: '',
    });
    expect(useWorkflowStore.getState().currentFile).not.toBeNull();

    useWorkflowStore.getState().loadWorkflow(preset);

    expect(useWorkflowStore.getState().currentFile).toBeNull();
  });
});

describe('submittedJobId', () => {
  function associateRunningJob(): ReturnType<typeof vi.fn> {
    const unsubscribeFromJob = vi.fn();
    useJobStore.setState({ unsubscribeFromJob });
    useWorkflowStore.getState().setSubmittedJobId('job-1');
    return unsubscribeFromJob;
  }

  it('keeps the association when the canvas is saved under a file name', () => {
    const unsubscribeFromJob = associateRunningJob();

    useWorkflowStore.getState().setCurrentFile({ filename: 'a.json', name: 'A', description: '' });

    expect(useWorkflowStore.getState().submittedJobId).toBe('job-1');
    expect(unsubscribeFromJob).not.toHaveBeenCalled();
  });

  it('loadWorkflow drops the association and the runtime previews', () => {
    const unsubscribeFromJob = associateRunningJob();

    useWorkflowStore.getState().loadWorkflow(preset);

    expect(useWorkflowStore.getState().submittedJobId).toBeNull();
    expect(unsubscribeFromJob).toHaveBeenCalledTimes(1);
  });

  it('clear drops the association and the runtime previews', () => {
    const unsubscribeFromJob = associateRunningJob();

    useWorkflowStore.getState().clear();

    expect(useWorkflowStore.getState().submittedJobId).toBeNull();
    expect(unsubscribeFromJob).toHaveBeenCalledTimes(1);
  });
});

describe('unsaved changes', () => {
  const dirty = () => selectIsDirty(useWorkflowStore.getState());
  const wf: Workflow = {
    nodes: [
      { id: 'p1', node_type: 'Print', params: { value: 'x' } },
      { id: 'sub', node_type: 'Workflow', params: { workflow_path: 'inner.json' } },
    ],
    connections: [],
  };

  it('is clean after a load and dirty after an edit', () => {
    useWorkflowStore.getState().loadWorkflow(wf);
    expect(dirty()).toBe(false);

    useWorkflowStore.getState().updateNodeParams('p1', { value: 'y' });
    expect(dirty()).toBe(true);
  });

  it('is clean again after the canvas is saved or cleared', () => {
    useWorkflowStore.getState().loadWorkflow(wf);
    useWorkflowStore.getState().removeNode('p1');
    expect(dirty()).toBe(true);

    useWorkflowStore.getState().markSaved();
    expect(dirty()).toBe(false);

    useWorkflowStore.getState().addNode(makeNode('n1', 'VideoInput'));
    expect(dirty()).toBe(true);
    useWorkflowStore.getState().clear();
    expect(dirty()).toBe(false);
  });

  it('ignores node moves and the sub-workflow interface refreshed on mount', () => {
    useWorkflowStore.getState().loadWorkflow(wf);
    const nodes = useWorkflowStore.getState().nodes;
    useWorkflowStore.setState({
      nodes: nodes.map((n) => ({ ...n, position: { x: 999, y: 999 } })),
    });
    useWorkflowStore.getState().updateNodeParams('sub', {
      interface_inputs: '[{"name":"a","port_type":"Str"}]',
      interface_outputs: '[]',
    });

    expect(dirty()).toBe(false);
  });

  it('counts a new graph on an empty canvas as unsaved', () => {
    useWorkflowStore.getState().clear();
    useWorkflowStore.getState().addNode(makeNode('n1', 'VideoInput'));

    expect(dirty()).toBe(true);
  });
});
