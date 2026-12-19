import { fireEvent, render, screen, waitFor } from '@testing-library/react'
import { expect, it, vi } from 'vitest'
import { ApiClientError } from '../api/client'
import { workerSchema } from '../api/workerSchemas'
import { WorkerFormDialog } from './WorkerFormDialog'

const worker = workerSchema.parse({
  id: '550e8400-e29b-41d4-a716-446655440000', version: 1, name: 'test worker', api_url: 'http://127.0.0.1:13000/',
  enabled: true, online: false, compute_slots: 1, has_password: true,
  capabilities: { workflows: [], refreshed_at: null },
  capacity: { used_slots: 0, available_slots: 1, assigned_tasks: 0, staged_tasks: 0, processing_tasks: 0, active_uploads: 0, active_downloads: 0, progress: null },
  last_seen_at: null, last_assigned_at: null, created_at: '2030-01-01T00:00:00Z', updated_at: '2030-01-01T00:00:00Z', last_error: null,
})
it('keeps a saved password without exposing it and supports explicit replacement and removal', async () => {
  const onUpdate = vi.fn().mockResolvedValue(false)
  render(<WorkerFormDialog worker={worker} open submitting={false} actionError={null} onClose={vi.fn()} onCreate={vi.fn()} onUpdate={onUpdate} />)
  const input = screen.getByLabelText('Access password (optional)')
  expect(input).toHaveValue('')
  expect(input).toHaveAttribute('type', 'password')
  fireEvent.click(screen.getByRole('button', { name: 'Save Worker' }))
  await waitFor(() => expect(onUpdate).toHaveBeenCalledTimes(1))
  expect(onUpdate.mock.calls[0]?.[1]).not.toHaveProperty('password')
  fireEvent.change(input, { target: { value: 'test-only-password' } })
  fireEvent.click(screen.getByRole('button', { name: 'Save Worker' }))
  await waitFor(() => expect(onUpdate).toHaveBeenCalledTimes(2))
  expect(onUpdate.mock.calls[1]?.[1]).toHaveProperty('password', 'test-only-password')
  fireEvent.click(screen.getByLabelText('Clear saved password'))
  expect(input).toHaveValue('')
  expect(input).toBeDisabled()
  fireEvent.click(screen.getByRole('button', { name: 'Save Worker' }))
  await waitFor(() => expect(onUpdate).toHaveBeenCalledTimes(3))
  expect(onUpdate.mock.calls[2]?.[1]).toHaveProperty('password', null)
})

it('registers an iroh Endpoint ID and password without an HTTP URL', async () => {
  // Synthetic public ID and credential for the form contract only.
  const endpointId = 'a'.repeat(64)
  const testCredential = 'test-only-iroh-password'
  const onCreate = vi.fn().mockResolvedValue(false)
  render(<WorkerFormDialog worker={null} open submitting={false} actionError={null} onClose={vi.fn()} onCreate={onCreate} onUpdate={vi.fn()} />)
  fireEvent.change(screen.getByLabelText('Worker name'), { target: { value: 'iroh worker' } })
  // Both connection types are on screen, so choosing one is a click, not a menu.
  expect(screen.getByRole('radio', { name: 'HTTP / HTTPS' })).toBeChecked()
  fireEvent.click(screen.getByRole('radio', { name: 'Iroh' }))
  expect(screen.getByRole('radio', { name: 'Iroh' })).toBeChecked()
  fireEvent.change(screen.getByLabelText('Worker Endpoint ID'), { target: { value: endpointId } })
  fireEvent.click(screen.getByRole('button', { name: 'Save Worker' }))
  expect(onCreate).not.toHaveBeenCalled()
  fireEvent.change(screen.getByLabelText(/^Access password/), { target: { value: testCredential } })
  fireEvent.click(screen.getByRole('button', { name: 'Save Worker' }))
  await waitFor(() => expect(onCreate).toHaveBeenCalledTimes(1))
  expect(onCreate.mock.calls[0]?.[0]).toMatchObject({ transport: 'iroh', endpoint_id: endpointId, password: testCredential })
  expect(onCreate.mock.calls[0]?.[0]).not.toHaveProperty('api_url')
})

it.each([false, true])('restores password editing after switching cleared HTTP credentials to iroh (replace=%s)', async (replace) => {
  // Synthetic public ID and credential; no remote Worker is contacted.
  const onUpdate = vi.fn().mockResolvedValue(false)
  render(<WorkerFormDialog worker={worker} open submitting={false} actionError={null} onClose={vi.fn()} onCreate={vi.fn()} onUpdate={onUpdate} />)
  fireEvent.click(screen.getByLabelText('Clear saved password'))
  fireEvent.click(screen.getByRole('radio', { name: 'Iroh' }))
  expect(screen.queryByLabelText('Clear saved password')).not.toBeInTheDocument()
  const password = screen.getByLabelText('Access password')
  expect(password).toBeEnabled()
  if (replace) fireEvent.change(password, { target: { value: 'test-only-replacement' } })
  fireEvent.change(screen.getByLabelText('Worker Endpoint ID'), { target: { value: 'a'.repeat(64) } })
  fireEvent.click(screen.getByRole('button', { name: 'Save Worker' }))
  await waitFor(() => expect(onUpdate).toHaveBeenCalledOnce())
  if (replace) expect(onUpdate.mock.calls[0]?.[1]).toHaveProperty('password', 'test-only-replacement')
  else expect(onUpdate.mock.calls[0]?.[1]).not.toHaveProperty('password')
  fireEvent.click(screen.getByRole('radio', { name: 'HTTP / HTTPS' }))
  expect(screen.getByLabelText('Clear saved password')).not.toBeChecked()
  expect(screen.getByLabelText('Access password (optional)')).toBeEnabled()
})

it('replaces fixed client errors with the server answer to the next submit', async () => {
  const onCreate = vi.fn().mockResolvedValue(false)
  const props = { worker: null, open: true, submitting: false, onClose: vi.fn(), onCreate, onUpdate: vi.fn() }
  const { rerender } = render(<WorkerFormDialog {...props} actionError={null} />)
  fireEvent.click(screen.getByRole('button', { name: 'Save Worker' }))
  expect(await screen.findByText('Enter a worker name.')).toBeInTheDocument()

  fireEvent.change(screen.getByLabelText(/^Worker name/), { target: { value: 'test worker' } })
  fireEvent.change(screen.getByLabelText(/^Worker API URL/), { target: { value: 'http://127.0.0.1:13000/' } })
  fireEvent.click(screen.getByRole('button', { name: 'Save Worker' }))
  await waitFor(() => expect(onCreate).toHaveBeenCalledOnce())
  rerender(<WorkerFormDialog {...props} actionError={new ApiClientError('conflict', 409, 'worker API URL is already registered')} />)

  expect(await screen.findByText('Enter a unique worker API URL.')).toBeInTheDocument()
  expect(screen.queryByText('Enter a worker name.')).not.toBeInTheDocument()
  expect(screen.queryByText('Provide an HTTP(S) URL.')).not.toBeInTheDocument()
})

it('clears a field error once that field is edited', async () => {
  render(<WorkerFormDialog worker={null} open submitting={false} actionError={null} onClose={vi.fn()} onCreate={vi.fn()} onUpdate={vi.fn()} />)
  fireEvent.click(screen.getByRole('button', { name: 'Save Worker' }))
  expect(await screen.findByText('Enter a worker name.')).toBeInTheDocument()

  fireEvent.change(screen.getByLabelText(/^Worker name/), { target: { value: 'test worker' } })

  expect(screen.queryByText('Enter a worker name.')).not.toBeInTheDocument()
})

it('does not send a second save while one is in flight', async () => {
  // Given: a form whose earlier save is still pending.
  const onUpdate = vi.fn().mockResolvedValue(false)
  render(<WorkerFormDialog worker={worker} open submitting actionError={null} onClose={vi.fn()} onCreate={vi.fn()} onUpdate={onUpdate} />)

  // When: the operator presses Enter in a field, which submits the form.
  const form = screen.getByLabelText('Worker name').closest('form')
  if (form === null) throw new Error('form missing')
  fireEvent.submit(form)
  await new Promise((resolve) => setTimeout(resolve, 0))

  // Then: no second save is sent.
  expect(onUpdate).not.toHaveBeenCalled()
})
