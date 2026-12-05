import { render, screen } from "@testing-library/react"
import { expect, it, vi } from "vitest"

import { workerSchema } from "../api/workerSchemas"
import { WorkerDeleteDialog } from "./WorkerDeleteDialog"

// Synthetic public Endpoint ID for the dialog contract only.
const endpointId = "a".repeat(64)

const irohWorker = workerSchema.parse({
  id: "550e8400-e29b-41d4-a716-446655440000", version: 1, name: "iroh worker", transport: "iroh", endpoint_id: endpointId,
  enabled: true, online: false, compute_slots: 1, has_password: true,
  capabilities: { workflows: [], refreshed_at: null },
  capacity: { used_slots: 0, available_slots: 1, assigned_tasks: 0, staged_tasks: 0, processing_tasks: 0, active_uploads: 0, active_downloads: 0, progress: null },
  last_seen_at: null, last_assigned_at: null, created_at: "2030-01-01T00:00:00Z", updated_at: "2030-01-01T00:00:00Z", last_error: null,
})

it("names an Iroh worker by its Endpoint ID", () => {
  render(<WorkerDeleteDialog worker={irohWorker} deleting={false} onClose={vi.fn()} onConfirm={vi.fn()} />)

  expect(screen.getByText(endpointId)).toBeInTheDocument()
})
