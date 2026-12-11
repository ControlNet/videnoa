import { act, cleanup, fireEvent, render, screen } from '@testing-library/react';
import type React from 'react';
import { beforeEach, describe, expect, it, vi } from 'vitest';
import { getWorkflowInterface, listModels } from '@/api/client';
import { TooltipProvider } from '@/components/ui/tooltip';
import { i18n } from '@/i18n';
import { useJobStore } from '@/stores/job-store';
import { useNodeDefinitions } from '@/stores/node-definitions-store';
import { useWorkflowStore } from '@/stores/workflow-store';
import { CustomNode, defaultPixelFormat, modelSelectionParams } from '../CustomNode';

const { updateNodeInternalsMock } = vi.hoisted(() => ({
  updateNodeInternalsMock: vi.fn(),
}));

vi.mock('@xyflow/react', () => ({
  Handle: ({ id, type }: { id: string; type: string }) => (
    <div data-testid={`handle-${type}-${id}`} />
  ),
  Position: {
    Left: 'left',
    Right: 'right',
  },
  useUpdateNodeInternals: () => updateNodeInternalsMock,
}));

vi.mock('@/api/client', () => ({
  listModels: vi.fn().mockResolvedValue([]),
  getWorkflowInterface: vi.fn().mockResolvedValue({ inputs: [], outputs: [] }),
}));

vi.mock('@/components/shared/PathAutocomplete', () => ({
  PathAutocomplete: ({ value }: { value: string }) => (
    <div data-testid="path-autocomplete" data-value={value} />
  ),
}));

const PRINT_DESCRIPTOR = {
  node_type: 'Print',
  display_name: 'Print',
  category: 'utility',
  accent_color: '#6366F1',
  icon: 'hash',
  inputs: [
    {
      name: 'value',
      port_type: 'Str',
      direction: 'param',
      required: false,
      default_value: null,
      ui_hint: null,
      enum_options: null,
      dynamic_type_param: null,
    },
  ],
  outputs: [],
};

const VIDEO_INPUT_DESCRIPTOR = {
  node_type: 'VideoInput',
  display_name: 'Video Input',
  category: 'input',
  accent_color: '#8B5CF6',
  icon: 'file-video',
  inputs: [],
  outputs: [],
};

const CONSTANT_DESCRIPTOR = {
  node_type: 'Constant',
  display_name: 'Constant',
  category: 'utility',
  accent_color: '#6366F1',
  icon: 'hash',
  inputs: [
    {
      name: 'type',
      port_type: 'Str',
      direction: 'param',
      required: false,
      default_value: 'Int',
      ui_hint: null,
      enum_options: ['Int', 'Float', 'Str', 'Bool', 'Path'],
      dynamic_type_param: null,
    },
    {
      name: 'value',
      port_type: 'Str',
      direction: 'param',
      required: false,
      default_value: '0',
      ui_hint: null,
      enum_options: null,
      dynamic_type_param: null,
    },
  ],
  outputs: [],
};

const VIDEO_OUTPUT_DESCRIPTOR = {
  node_type: 'VideoOutput',
  display_name: 'Video Output',
  category: 'output',
  accent_color: '#10B981',
  icon: 'hard-drive',
  inputs: [
    { name: 'codec', port_type: 'Str', direction: 'param', required: false, default_value: 'libx265', ui_hint: null, enum_options: ['libx265', 'libx264', 'hevc_nvenc', 'h264_nvenc'], dynamic_type_param: null },
    { name: 'crf', port_type: 'Int', direction: 'param', required: false, default_value: 18, ui_hint: null, enum_options: null, dynamic_type_param: null },
    { name: 'cq_value', port_type: 'Int', direction: 'param', required: false, default_value: 20, ui_hint: null, enum_options: null, dynamic_type_param: null },
    { name: 'nvenc_preset', port_type: 'Str', direction: 'param', required: false, default_value: 'p4', ui_hint: null, enum_options: ['p1', 'p2', 'p3', 'p4', 'p5', 'p6', 'p7'], dynamic_type_param: null },
    { name: 'x265_preset', port_type: 'Str', direction: 'param', required: false, default_value: 'medium', ui_hint: null, enum_options: ['ultrafast', 'fast', 'medium', 'slow', 'veryslow'], dynamic_type_param: null },
    { name: 'pixel_format', port_type: 'Str', direction: 'param', required: false, default_value: 'yuv420p10le', ui_hint: null, enum_options: ['yuv420p10le', 'p010le', 'yuv420p'], dynamic_type_param: null },
    { name: 'width', port_type: 'Int', direction: 'param', required: false, default_value: null, ui_hint: null, enum_options: null, dynamic_type_param: null },
    { name: 'height', port_type: 'Int', direction: 'param', required: false, default_value: null, ui_hint: null, enum_options: null, dynamic_type_param: null },
  ],
  outputs: [],
};

const STRING_TEMPLATE_DESCRIPTOR = {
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
    { name: 'value', port_type: 'Str', direction: 'stream', required: false, default_value: null, ui_hint: null, enum_options: null, dynamic_type_param: null },
  ],
};

const FLOAT_PARAM_DESCRIPTOR = {
  node_type: 'ColorAdjust',
  display_name: 'Color Adjust',
  category: 'filter',
  accent_color: '#F59E0B',
  icon: 'palette',
  inputs: [
    { name: 'gamma', port_type: 'Float', direction: 'param', required: false, default_value: 1, ui_hint: null, enum_options: null, dynamic_type_param: null },
  ],
  outputs: [],
};

function StoreBackedNode({ id }: { id: string }) {
  const node = useWorkflowStore((s) => s.nodes.find((n) => n.id === id));
  if (!node) return null;
  return (
    <CustomNode
      {...({
        id: node.id,
        data: node.data,
      } as unknown as React.ComponentProps<typeof CustomNode>)}
    />
  );
}

async function renderStoreNode(id: string): Promise<void> {
  await act(async () => {
    render(
      <TooltipProvider>
        <StoreBackedNode id={id} />
      </TooltipProvider>,
    );
  });
}

async function renderNode(
  nodeType: string,
  id: string,
  params: Record<string, string | number | boolean> = {},
): Promise<void> {
  await act(async () => {
    render(
      <TooltipProvider>
        <CustomNode
          {...({
            id,
            data: {
              nodeType,
              params,
            },
          } as unknown as React.ComponentProps<typeof CustomNode>)}
        />
      </TooltipProvider>,
    );
  });
}

beforeEach(() => {
  updateNodeInternalsMock.mockClear();
  useNodeDefinitions.setState({
    descriptors: [PRINT_DESCRIPTOR, VIDEO_INPUT_DESCRIPTOR, CONSTANT_DESCRIPTOR, VIDEO_OUTPUT_DESCRIPTOR],
    loading: false,
    error: null,
    fetch: vi.fn().mockResolvedValue(undefined),
  });

  useWorkflowStore.setState({
    nodes: [],
    edges: [],
    past: [],
    future: [],
    currentFile: null,
  });

  useJobStore.setState({
    jobs: [],
    activeJobId: null,
    activeProgress: null,
    runtimePreviewsByNodeId: {},
    wsCleanup: null,
  });
});

describe('CustomNode drift from the worker', () => {
  function loadNode(nodeType: string, params: Record<string, unknown>) {
    useWorkflowStore.getState().loadWorkflow({
      nodes: [{ id: 'n1', node_type: nodeType, params }],
      connections: [],
    });
    return useWorkflowStore.getState().nodes[0].data.params;
  }

  // An old workflow can name a node this worker no longer has. It used to
  // render nothing while still being exported, so it could not be seen or
  // removed.
  it('shows a node of an unknown type as a deletable placeholder', async () => {
    const params = loadNode('RemovedNode', { x: 1 });
    await renderNode('RemovedNode', 'n1', params as Record<string, string | number | boolean>);

    expect(screen.getByText('RemovedNode')).toBeInTheDocument();
    expect(screen.getByText('This worker has no node of this type.')).toBeInTheDocument();
    fireEvent.click(screen.getByRole('button', { name: 'Remove node' }));
    expect(useWorkflowStore.getState().nodes).toHaveLength(0);
  });

  it('lists params the node does not know as unsupported and lets them be removed', async () => {
    const params = loadNode('Print', { value: 'x', renamed_param: 3 });
    await renderNode('Print', 'n1', params as Record<string, string | number | boolean>);

    expect(screen.getByText('Unsupported params')).toBeInTheDocument();
    expect(screen.getByText('renamed_param')).toBeInTheDocument();
    fireEvent.click(screen.getByRole('button', { name: 'Remove param renamed_param' }));
    expect(useWorkflowStore.getState().exportWorkflow().nodes[0].params).toEqual({ value: 'x' });
  });

  it('keeps null, array and object params as JSON values', () => {
    loadNode('X', { opt: null, list: [1, 2], obj: { a: true }, text: '[1]' });

    expect(useWorkflowStore.getState().exportWorkflow().nodes[0].params).toEqual({
      opt: null,
      list: [1, 2],
      obj: { a: true },
      text: '[1]',
    });
  });
});

describe('CustomNode sub-workflow interface', () => {
  const WORKFLOW_DESCRIPTOR = {
    node_type: 'Workflow',
    display_name: 'Workflow',
    category: 'utility',
    accent_color: '#0EA5E9',
    icon: 'workflow',
    inputs: [],
    outputs: [],
  };

  // A failed interface fetch used to wipe the node's ports, dropping the
  // handles its connections hang off, with nothing telling the user why.
  it('keeps the stored ports and shows an error when the interface cannot be loaded', async () => {
    useNodeDefinitions.setState({ descriptors: [WORKFLOW_DESCRIPTOR] });
    vi.mocked(getWorkflowInterface).mockRejectedValueOnce(new Error('HTTP 500'));

    await renderNode('Workflow', 'wf-1', {
      workflow_path: 'sub.json',
      interface_inputs: JSON.stringify([{ name: 'clip', port_type: 'Path' }]),
      interface_outputs: JSON.stringify([{ name: 'result', port_type: 'Path' }]),
    });

    expect(screen.getByTestId('handle-target-clip')).toBeInTheDocument();
    expect(screen.getByTestId('handle-source-result')).toBeInTheDocument();
    expect(screen.getByRole('alert')).toHaveTextContent(
      'Could not load the interface of sub.json',
    );
  });

  it('stores the fetched interface without adding an undo step', async () => {
    useNodeDefinitions.setState({ descriptors: [WORKFLOW_DESCRIPTOR] });
    vi.mocked(getWorkflowInterface).mockResolvedValueOnce({
      inputs: [{ name: 'clip', port_type: 'Path' }],
      outputs: [],
    });
    useWorkflowStore.getState().loadWorkflow({
      nodes: [{ id: 'wf-1', node_type: 'Workflow', params: { workflow_path: 'sub.json' } }],
      connections: [],
    });

    await renderNode('Workflow', 'wf-1', { workflow_path: 'sub.json' });

    const state = useWorkflowStore.getState();
    expect(state.nodes[0]?.data.params.interface_inputs).toBe(
      JSON.stringify([{ name: 'clip', port_type: 'Path' }]),
    );
    expect(state.past).toHaveLength(0);
  });

  it('prunes edges whose sub-workflow ports disappeared after fetching the interface', async () => {
    useNodeDefinitions.setState({ descriptors: [WORKFLOW_DESCRIPTOR] });
    vi.mocked(getWorkflowInterface).mockResolvedValueOnce({
      inputs: [{ name: 'kept_in', port_type: 'Str' }],
      outputs: [{ name: 'kept_out', port_type: 'Str' }],
    });
    useWorkflowStore.getState().loadWorkflow({
      nodes: [
        { id: 'src', node_type: 'Constant', params: { type: 'Str', value: 'v' } },
        {
          id: 'wf-1',
          node_type: 'Workflow',
          params: {
            workflow_path: 'sub.json',
            interface_inputs: [
              { name: 'kept_in', port_type: 'Str' },
              { name: 'removed_in', port_type: 'Str' },
            ],
            interface_outputs: [
              { name: 'kept_out', port_type: 'Str' },
              { name: 'removed_out', port_type: 'Str' },
            ],
          },
        },
        { id: 'dst', node_type: 'Print', params: {} },
      ],
      connections: [
        { from_node: 'src', from_port: 'value', to_node: 'wf-1', to_port: 'kept_in', port_type: 'Str' },
        { from_node: 'src', from_port: 'value', to_node: 'wf-1', to_port: 'removed_in', port_type: 'Str' },
        { from_node: 'wf-1', from_port: 'kept_out', to_node: 'dst', to_port: 'value', port_type: 'Str' },
        { from_node: 'wf-1', from_port: 'removed_out', to_node: 'dst', to_port: 'value', port_type: 'Str' },
      ],
    });

    await renderNode('Workflow', 'wf-1', {
      workflow_path: 'sub.json',
      interface_inputs: JSON.stringify([
        { name: 'kept_in', port_type: 'Str' },
        { name: 'removed_in', port_type: 'Str' },
      ]),
      interface_outputs: JSON.stringify([
        { name: 'kept_out', port_type: 'Str' },
        { name: 'removed_out', port_type: 'Str' },
      ]),
    });

    const connections = useWorkflowStore.getState().exportWorkflow().connections;
    expect(connections.map((c) => [c.from_node, c.from_port, c.to_node, c.to_port])).toEqual([
      ['src', 'value', 'wf-1', 'kept_in'],
      ['wf-1', 'kept_out', 'dst', 'value'],
    ]);
  });
});

describe('CustomNode Print runtime preview', () => {
  it('renders Print runtime preview panel with empty fallback by default', async () => {
    await renderNode('Print', 'print-1');

    expect(screen.getByTestId('print-runtime-preview')).toBeInTheDocument();
    expect(screen.getByTestId('print-runtime-preview-value')).toHaveTextContent('—');
    expect(screen.queryByTestId('print-runtime-preview-truncated')).not.toBeInTheDocument();
  });

  it('does not render runtime preview panel for non-Print nodes', async () => {
    useJobStore.setState({
      runtimePreviewsByNodeId: {
        'video-1': {
          node_id: 'video-1',
          node_type: 'Print',
          value_preview: 'should not render',
          truncated: false,
          preview_max_chars: 512,
          updated_at_ms: 1,
        },
      },
    });

    await renderNode('VideoInput', 'video-1');

    expect(screen.queryByTestId('print-runtime-preview')).not.toBeInTheDocument();
  });

  it('reads latest runtime preview by node id and shows truncation hint', async () => {
    useJobStore.setState({
      runtimePreviewsByNodeId: {
        'print-1': {
          node_id: 'print-1',
          node_type: 'Print',
          value_preview: 'first preview',
          truncated: false,
          preview_max_chars: 512,
          updated_at_ms: 1,
        },
      },
    });

    await renderNode('Print', 'print-1');

    expect(screen.getByTestId('print-runtime-preview-value')).toHaveTextContent('first preview');
    expect(screen.queryByTestId('print-runtime-preview-truncated')).not.toBeInTheDocument();

    act(() => {
      useJobStore.setState({
        runtimePreviewsByNodeId: {
          'print-1': {
            node_id: 'print-1',
            node_type: 'Print',
            value_preview: 'second preview',
            truncated: true,
            preview_max_chars: 128,
            updated_at_ms: 2,
          },
        },
      });
    });

    expect(screen.getByTestId('print-runtime-preview-value')).toHaveTextContent('second preview');
    expect(screen.getByTestId('print-runtime-preview-truncated')).toHaveTextContent('Truncated to 128 chars');
  });
});

describe('CustomNode Constant value editor', () => {
  it('uses path autocomplete when Constant type is Path', async () => {
    await renderNode('Constant', 'constant-path', {
      type: 'Path',
      value: '/tmp/video.mkv',
    });

    expect(screen.getByTestId('path-autocomplete')).toBeInTheDocument();
  });

  it('keeps text input when Constant type is Str', async () => {
    await renderNode('Constant', 'constant-str', {
      type: 'Str',
      value: 'plain text',
    });

    expect(screen.queryByTestId('path-autocomplete')).not.toBeInTheDocument();
    expect(screen.getByPlaceholderText('value')).toBeInTheDocument();
  });
});

describe('CustomNode VideoOutput encoder controls', () => {
  it('shows CRF and software preset for libx265', async () => {
    await renderNode('VideoOutput', 'video-output-software', { codec: 'libx265' });

    expect(screen.getByText('crf')).toBeInTheDocument();
    expect(screen.getByText('x265_preset')).toBeInTheDocument();
    expect(screen.queryByText('cq_value')).not.toBeInTheDocument();
    expect(screen.queryByText('nvenc_preset')).not.toBeInTheDocument();
  });

  it('shows CQ and NVENC preset for hevc_nvenc', async () => {
    await renderNode('VideoOutput', 'video-output-nvenc', { codec: 'hevc_nvenc' });

    expect(screen.getByText('cq_value')).toBeInTheDocument();
    expect(screen.getByText('nvenc_preset')).toBeInTheDocument();
    expect(screen.queryByText('crf')).not.toBeInTheDocument();
    expect(screen.queryByText('x265_preset')).not.toBeInTheDocument();
  });

  it('clears an optional output dimension when its input is emptied', async () => {
    useWorkflowStore.setState({
      nodes: [{
        id: 'video-output-size',
        type: 'pipeline',
        position: { x: 0, y: 0 },
        data: { nodeType: 'VideoOutput', params: { width: 3840, height: 2160 } },
      }],
    });
    await renderNode('VideoOutput', 'video-output-size', { width: 3840, height: 2160 });

    fireEvent.change(screen.getByDisplayValue('3840'), { target: { value: '' } });

    const params = useWorkflowStore.getState().nodes[0].data.params;
    expect('width' in params).toBe(false);
    expect(params.height).toBe(2160);
  });

  it('maps codecs to compatible default pixel formats', () => {
    expect(defaultPixelFormat('libx265')).toBe('yuv420p10le');
    expect(defaultPixelFormat('libx264')).toBe('yuv420p');
    expect(defaultPixelFormat('hevc_nvenc')).toBe('p010le');
    expect(defaultPixelFormat('h264_nvenc')).toBe('yuv420p');
  });

  it('notifies xyflow via updateNodeInternals when VideoOutput swaps codec handles', async () => {
    useWorkflowStore.getState().loadWorkflow({
      nodes: [{ id: 'vo-swap', node_type: 'VideoOutput', params: { codec: 'libx265' } }],
      connections: [],
    });

    await renderStoreNode('vo-swap');
    updateNodeInternalsMock.mockClear();

    await act(async () => {
      useWorkflowStore.getState().updateNodeParams('vo-swap', { codec: 'hevc_nvenc' });
    });

    expect(screen.getByTestId('handle-target-cq_value')).toBeInTheDocument();
    expect(screen.getByTestId('handle-target-nvenc_preset')).toBeInTheDocument();
    expect(updateNodeInternalsMock).toHaveBeenCalledWith('vo-swap');
  });
});

describe('CustomNode numeric draft editing (F34, F38)', () => {
  it('keeps StringTemplate num_input, handles, and edges intact while cleared and restores on blur', async () => {
    useNodeDefinitions.setState({
      descriptors: [CONSTANT_DESCRIPTOR, STRING_TEMPLATE_DESCRIPTOR],
    });
    useWorkflowStore.getState().loadWorkflow({
      nodes: [
        { id: 'src', node_type: 'Constant', params: { type: 'Str', value: 'hello' } },
        { id: 'tpl', node_type: 'StringTemplate', params: { num_input: 2, template: '{str0}-{str1}', strict: true } },
      ],
      connections: [
        { from_node: 'src', from_port: 'value', to_node: 'tpl', to_port: 'str0', port_type: 'Str' },
        { from_node: 'src', from_port: 'value', to_node: 'tpl', to_port: 'str1', port_type: 'Str' },
      ],
    });

    await renderStoreNode('tpl');

    const numInput = screen.getByDisplayValue('2') as HTMLInputElement;
    fireEvent.change(numInput, { target: { value: '' } });

    expect(numInput.value).toBe('');
    expect(useWorkflowStore.getState().nodes[1].data.params.num_input).toBe(2);
    expect(screen.getByTestId('handle-target-str0')).toBeInTheDocument();
    expect(screen.getByTestId('handle-target-str1')).toBeInTheDocument();
    expect(useWorkflowStore.getState().edges).toHaveLength(2);

    fireEvent.blur(numInput);
    expect(numInput.value).toBe('2');

    fireEvent.change(numInput, { target: { value: '' } });
    fireEvent.change(numInput, { target: { value: '3' } });
    expect(useWorkflowStore.getState().nodes[1].data.params.num_input).toBe(3);
    expect(screen.getByTestId('handle-target-str2')).toBeInTheDocument();
  });

  it('preserves Float draft "1.0" across self-commit on the way to "1.05"', async () => {
    useNodeDefinitions.setState({
      descriptors: [FLOAT_PARAM_DESCRIPTOR],
    });
    useWorkflowStore.getState().loadWorkflow({
      nodes: [{ id: 'adj', node_type: 'ColorAdjust', params: { gamma: 0.5 } }],
      connections: [],
    });

    await renderStoreNode('adj');

    const gammaInput = screen.getByDisplayValue('0.5') as HTMLInputElement;
    fireEvent.change(gammaInput, { target: { value: '1.0' } });
    expect(gammaInput.value).toBe('1.0');
    expect(useWorkflowStore.getState().nodes[0].data.params.gamma).toBe(1);

    fireEvent.change(gammaInput, { target: { value: '1.05' } });
    expect(gammaInput.value).toBe('1.05');
    expect(useWorkflowStore.getState().nodes[0].data.params.gamma).toBe(1.05);
  });
});

describe('modelSelectionParams', () => {
  const model = (scale: number | null) => ({
    name: 'RealESRGAN_x4plus_anime_6B',
    model_type: 'SuperResolution' as const,
    filename: 'RealESRGAN_x4plus_anime_6B.onnx',
    url: null,
    sha256: null,
    scale,
    input_names: [],
    output_names: [],
    normalization_range: [0, 1] as [number, number],
    pad_align: 4,
    description: '',
    is_fp16: false,
    input_format: 'standard',
  });

  it('sets the SuperResolution scale to the selected model scale', () => {
    expect(modelSelectionParams('SuperResolution', 'models/a.onnx', model(4))).toEqual({
      model_path: 'models/a.onnx',
      scale: 4,
    });
  });

  it('keeps the scale when the model scale is unknown or the node is not SuperResolution', () => {
    expect(modelSelectionParams('SuperResolution', 'models/a.onnx', model(null))).toEqual({
      model_path: 'models/a.onnx',
    });
    expect(modelSelectionParams('SuperResolution', 'models/custom.onnx', undefined)).toEqual({
      model_path: 'models/custom.onnx',
    });
    expect(modelSelectionParams('FrameInterpolation', 'models/rife.onnx', model(4))).toEqual({
      model_path: 'models/rife.onnx',
    });
  });

  it('matches exact model basename across forward and backward slashes instead of endsWith suffix', async () => {
    const SUPER_RES_DESCRIPTOR = {
      node_type: 'SuperResolution',
      display_name: 'Super Resolution',
      category: 'ai',
      accent_color: '#EC4899',
      icon: 'scaling',
      inputs: [
        { name: 'model_path', port_type: 'Str', direction: 'param', required: false, default_value: '', ui_hint: null, enum_options: null, dynamic_type_param: null },
      ],
      outputs: [],
    };
    useNodeDefinitions.setState({ descriptors: [SUPER_RES_DESCRIPTOR] });
    vi.mocked(listModels).mockResolvedValue([
      { ...model(2), name: 'esrgan', filename: 'esrgan.onnx' },
      { ...model(4), name: 'real_esrgan', filename: 'real_esrgan.onnx' },
    ]);

    await renderNode('SuperResolution', 'sr-1', { model_path: 'models/real_esrgan.onnx' });
    expect(screen.getByRole('combobox')).toHaveTextContent('real_esrgan');
    cleanup();

    await renderNode('SuperResolution', 'sr-2', { model_path: 'models\\real_esrgan.onnx' });
    expect(screen.getByRole('combobox')).toHaveTextContent('real_esrgan');
    vi.mocked(listModels).mockResolvedValue([]);
  });
});

describe('CustomNode translations', () => {
  it('shows the Print preview labels in the selected language', async () => {
    await i18n.changeLanguage('zh-CN');
    useJobStore.setState({
      runtimePreviewsByNodeId: {
        'print-1': {
          node_id: 'print-1',
          node_type: 'Print',
          value_preview: 'abc',
          truncated: true,
          preview_max_chars: 3,
          updated_at_ms: 1,
        },
      },
    });

    await renderNode('Print', 'print-1');

    expect(screen.getByText('运行时预览')).toBeInTheDocument();
    expect(screen.getByTestId('print-runtime-preview-truncated')).toHaveTextContent(
      '已截断为 3 个字符',
    );
  });

  it('shows the add-port button of workflow IO nodes in the selected language', async () => {
    await i18n.changeLanguage('zh-CN');
    useNodeDefinitions.setState({
      descriptors: [{ ...VIDEO_INPUT_DESCRIPTOR, node_type: 'WorkflowInput', display_name: 'Workflow Input' }],
    });

    await renderNode('WorkflowInput', 'wi-1', { ports: '[]' });

    expect(screen.getByRole('button', { name: '添加端口' })).toBeInTheDocument();
  });
});
