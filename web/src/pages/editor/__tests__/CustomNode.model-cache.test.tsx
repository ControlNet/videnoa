import { act, cleanup, render, waitFor } from '@testing-library/react';
import type React from 'react';
import { beforeEach, describe, expect, it, vi } from 'vitest';
import { listModels } from '@/api/client';
import { TooltipProvider } from '@/components/ui/tooltip';
import { useNodeDefinitions } from '@/stores/node-definitions-store';
import { CustomNode } from '../CustomNode';

// Its own file: the model list is cached per module, and this test needs the
// first fetch of that module to fail.
vi.mock('@xyflow/react', () => ({
  Handle: () => null,
  Position: { Left: 'left', Right: 'right' },
  useUpdateNodeInternals: () => () => undefined,
}));

vi.mock('@/api/client', () => ({
  listModels: vi.fn(),
  getWorkflowInterface: vi.fn().mockResolvedValue({ inputs: [], outputs: [] }),
}));

const PRINT_DESCRIPTOR = {
  node_type: 'Print',
  display_name: 'Print',
  category: 'utility',
  accent_color: '#6366F1',
  icon: 'hash',
  inputs: [
    { name: 'value', port_type: 'Str', direction: 'param', required: false, default_value: null, ui_hint: null, enum_options: null, dynamic_type_param: null },
  ],
  outputs: [],
};

async function renderPrintNode(id: string): Promise<void> {
  await act(async () => {
    render(
      <TooltipProvider>
        <CustomNode {...({ id, data: { nodeType: 'Print', params: {} } } as unknown as React.ComponentProps<typeof CustomNode>)} />
      </TooltipProvider>,
    );
  });
}

describe('model list cache', () => {
  beforeEach(() => {
    cleanup();
    vi.clearAllMocks();
    useNodeDefinitions.setState({ descriptors: [PRINT_DESCRIPTOR], loading: false, error: null, fetch: vi.fn().mockResolvedValue(undefined) });
  });

  it('fetches the model list again after a failed fetch', async () => {
    vi.mocked(listModels).mockRejectedValueOnce(new Error('worker restarting')).mockResolvedValue([]);

    await renderPrintNode('first');
    await waitFor(() => expect(listModels).toHaveBeenCalledTimes(1));
    cleanup();

    await renderPrintNode('second');

    await waitFor(() => expect(listModels).toHaveBeenCalledTimes(2));
  });

  it('shares one fetch across concurrently mounted nodes and refetches after all unmount', async () => {
    vi.mocked(listModels).mockResolvedValue([]);

    await act(async () => {
      render(
        <TooltipProvider>
          <CustomNode {...({ id: 'n1', data: { nodeType: 'Print', params: {} } } as unknown as React.ComponentProps<typeof CustomNode>)} />
          <CustomNode {...({ id: 'n2', data: { nodeType: 'Print', params: {} } } as unknown as React.ComponentProps<typeof CustomNode>)} />
        </TooltipProvider>,
      );
    });

    await waitFor(() => expect(listModels).toHaveBeenCalledTimes(1));
    cleanup();

    await renderPrintNode('n3');

    await waitFor(() => expect(listModels).toHaveBeenCalledTimes(2));
  });
});
