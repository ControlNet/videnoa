import { act, fireEvent, render, screen, waitFor, within } from "@testing-library/react"
import { describe, expect, it } from "vitest"

import { createApiClient } from "../api/client"
import { type Worker, type WorkerUpdateRequest, workerUpdateRequestSchema } from "../api/workerSchemas"
import { appWorkerUpdateStore } from "../events/workerUpdates"
import { WorkersPage } from "./WorkersPage"

const createdWorker: Worker = {
  id: "550e8400-e29b-41d4-a716-446655440000",
  version: 1,
  name: "render-east",
  transport: "http",
  api_url: "https://worker.example/api/",
  has_password: false,
  enabled: true,
  online: false,
  compute_slots: 1,
  capabilities: { workflows: [], invalid_workflows: [], refreshed_at: null },
  capacity: { used_slots: 0, available_slots: 1, assigned_tasks: 0, staged_tasks: 0, processing_tasks: 0, active_uploads: 0, active_downloads: 0, progress: null },
  last_seen_at: null,
  last_assigned_at: null,
  created_at: "2030-01-01T00:00:00Z",
  updated_at: "2030-01-01T00:00:00Z",
  last_error: null,
}

describe("Workers page", () => {
  it("renders dense operational state and an accessible add dialog", async () => {
    // Given: one offline enabled worker with durable activity and an error.
    const apiClient = createApiClient({
      fetcher: async () => Response.json({
        items: [{
          id: "550e8400-e29b-41d4-a716-446655440000",
          version: 4,
          name: "render-east",
          api_url: "https://worker.example/api/",
          enabled: true,
          online: false,
          compute_slots: 4,
          capabilities: { workflows: [], refreshed_at: null },
          capacity: { used_slots: 2, available_slots: 2, assigned_tasks: 3, staged_tasks: 1, processing_tasks: 2, active_uploads: 1, active_downloads: 1, progress: null },
          last_seen_at: null,
          last_assigned_at: null,
          created_at: "2030-01-01T00:00:00Z",
          updated_at: "2030-01-01T00:01:00Z",
          last_error: "health check failed",
        }],
        total: 1,
      }),
      onUnauthorized: () => undefined,
    })
    render(<WorkersPage apiClient={apiClient} />)

    // When: the worker table loads and Add Worker is opened.
    expect(await screen.findByText("render-east")).toBeInTheDocument()
    expect(screen.getByRole("region", { name: "Scrollable worker results" })).toHaveAttribute("tabindex", "0")
    fireEvent.click(screen.getByRole("button", { name: "Add Worker" }))

    // Then: health, policy, capacity, transfer state, and labelled inputs are exposed.
    const workerTable = screen.getByRole("table")
    expect(within(workerTable).getByText("Offline")).toBeInTheDocument()
    expect(within(workerTable).getByText("Enabled")).toBeInTheDocument()
    expect(within(workerTable).getByText("2 / 4")).toBeInTheDocument()
    expect(screen.getByText("health check failed")).toBeInTheDocument()
    expect(screen.getAllByRole("columnheader")).toHaveLength(9)
    for (const header of screen.getAllByRole("columnheader")) expect(header).toHaveAttribute("scope", "col")
    expect(screen.getByRole("dialog", { name: "Add Worker" })).toBeInTheDocument()
    expect(screen.getByLabelText("Worker name")).toHaveAttribute("autocomplete", "off")
    expect(screen.getByLabelText("Worker API URL")).toHaveAttribute("spellcheck", "false")
    expect(screen.getByLabelText("Compute slots")).toHaveAttribute("max", "65535")
  })

  it("shows workflows a healthy worker rejects in its error cell", async () => {
    // Given: an online worker without a health error that rejects two workflows.
    const apiClient = createApiClient({
      fetcher: async () => Response.json({
        items: [{
          id: "550e8400-e29b-41d4-a716-446655440000",
          version: 4,
          name: "render-east",
          api_url: "https://worker.example/api/",
          enabled: true,
          online: true,
          compute_slots: 4,
          capabilities: {
            workflows: [],
            invalid_workflows: [
              { name: "broken.json", kind: "workflow", reason: "unknown node type 'Blur'" },
              { name: "old-preset", kind: "preset", reason: "missing model file" },
            ],
            refreshed_at: "2030-01-01T00:00:00Z",
          },
          capacity: { used_slots: 0, available_slots: 4, assigned_tasks: 0, staged_tasks: 0, processing_tasks: 0, active_uploads: 0, active_downloads: 0, progress: null },
          last_seen_at: "2030-01-01T00:01:00Z",
          last_assigned_at: null,
          created_at: "2030-01-01T00:00:00Z",
          updated_at: "2030-01-01T00:01:00Z",
          last_error: null,
        }],
        total: 1,
      }),
      onUnauthorized: () => undefined,
    })

    // When: the table renders.
    render(<WorkersPage apiClient={apiClient} />)

    // Then: the count is visible and each reason is in the cell title.
    const cell = await screen.findByText("2 invalid workflows")
    expect(cell).toHaveAttribute("title", "broken.json: unknown node type 'Blur'\nold-preset: missing model file")
    expect(cell).toHaveClass("worker-error--present")
  })

  it("associates worker validation errors and focuses the first invalid field", async () => {
    // Given: the add dialog is open with invalid boundary values.
    const apiClient = createApiClient({
      fetcher: async () => Response.json({ items: [], total: 0 }),
      onUnauthorized: () => undefined,
    })
    render(<WorkersPage apiClient={apiClient} />)
    fireEvent.click(await screen.findByRole("button", { name: "Add Worker" }))
    const nameInput = screen.getByLabelText("Worker name")
    const urlInput = screen.getByLabelText("Worker API URL")
    fireEvent.change(urlInput, { target: { value: "https://worker.example?secret=blocked" } })

    // When: the invalid form is submitted.
    fireEvent.click(screen.getByRole("button", { name: "Save Worker" }))

    // Then: focus moves to the first invalid field and every rendered error is associated.
    await waitFor(() => expect(nameInput).toHaveFocus())
    expect(nameInput).toHaveAttribute("aria-describedby", "worker-name-error")
    expect(urlInput).toHaveAttribute("aria-describedby", "worker-api-url-error")
    expect(screen.getByText("Enter a worker name.")).toHaveAttribute("id", "worker-name-error")
    expect(screen.getByText("Enter a credential-free HTTP(S) base URL without a query or fragment.")).toHaveAttribute("id", "worker-api-url-error")
  })

  it("associates a compute-slot error and focuses its field", async () => {
    // Given: the add dialog contains a valid identity and invalid slot count.
    const apiClient = createApiClient({
      fetcher: async () => Response.json({ items: [], total: 0 }),
      onUnauthorized: () => undefined,
    })
    render(<WorkersPage apiClient={apiClient} />)
    fireEvent.click(await screen.findByRole("button", { name: "Add Worker" }))
    fireEvent.change(screen.getByLabelText("Worker name"), { target: { value: "render-west" } })
    fireEvent.change(screen.getByLabelText("Worker API URL"), { target: { value: "https://worker-west.example" } })
    const slotsInput = screen.getByLabelText("Compute slots")
    fireEvent.change(slotsInput, { target: { value: "0" } })

    // When: the invalid form is submitted.
    fireEvent.click(screen.getByRole("button", { name: "Save Worker" }))

    // Then: the slot field receives focus and owns its announced error.
    await waitFor(() => expect(slotsInput).toHaveFocus())
    expect(slotsInput).toHaveAttribute("aria-describedby", "worker-slots-error")
    expect(screen.getByText("Enter 1 to 65535 compute slots.")).toHaveAttribute("role", "alert")
  })

  it("focuses compute slots for a server field error", async () => {
    // Given: an add form whose valid request receives a server slot error.
    const apiClient = createApiClient({
      fetcher: async (input, init) => {
        const request = new Request(input, init)
        if (request.method === "POST") return Response.json({ error: { code: "invalid_request", message: "invalid worker", retryable: false, field_errors: [{ field: "compute_slots", code: "out_of_range", message: "Compute slots exceed available capacity." }] } }, { status: 400 })
        return Response.json({ items: [], total: 0 })
      },
      onUnauthorized: () => undefined,
    })
    render(<WorkersPage apiClient={apiClient} />)
    fireEvent.click(await screen.findByRole("button", { name: "Add Worker" }))
    fireEvent.change(screen.getByLabelText("Worker name"), { target: { value: "render-west" } })
    fireEvent.change(screen.getByLabelText("Worker API URL"), { target: { value: "https://worker-west.example" } })
    const slotsInput = screen.getByLabelText("Compute slots")

    // When: the valid form is rejected with a slot-specific response.
    fireEvent.click(screen.getByRole("button", { name: "Save Worker" }))

    // Then: the server-invalid slot field receives focus and owns its message.
    await waitFor(() => expect(slotsInput).toHaveFocus())
    expect(slotsInput).toHaveAttribute("aria-describedby", "worker-slots-error")
    expect(screen.getByText("Compute slots exceed available capacity.")).toHaveAttribute("role", "alert")
  })

  it("focuses Add Worker after a successful deletion removes the invoking row", async () => {
    // Given: one deletable worker and an API that removes it after DELETE.
    let deleted = false
    const apiClient = createApiClient({
      fetcher: async (input, init) => {
        const request = new Request(input, init)
        if (request.method === "DELETE") {
          deleted = true
          return Response.json({ worker_id: "550e8400-e29b-41d4-a716-446655440000", deleted: true })
        }
        return Response.json({
          items: deleted ? [] : [{
            id: "550e8400-e29b-41d4-a716-446655440000", version: 4, name: "render-east", api_url: "https://worker.example/api/", enabled: true, online: false, compute_slots: 4,
            capabilities: { workflows: [], refreshed_at: null },
            capacity: { used_slots: 0, available_slots: 4, assigned_tasks: 0, staged_tasks: 0, processing_tasks: 0, active_uploads: 0, active_downloads: 0, progress: null },
            last_seen_at: null, last_assigned_at: null, created_at: "2030-01-01T00:00:00Z", updated_at: "2030-01-01T00:01:00Z", last_error: null,
          }],
          total: deleted ? 0 : 1,
        })
      },
      onUnauthorized: () => undefined,
    })
    render(<WorkersPage apiClient={apiClient} />)
    fireEvent.click(await screen.findByRole("button", { name: "Delete render-east" }))

    // When: deletion succeeds.
    fireEvent.click(screen.getByRole("button", { name: "Delete Worker" }))

    // Then: the removed trigger is gone and focus lands on the stable add action.
    expect(await screen.findByText("No workers registered. Add a worker to make scheduling capacity available.")).toBeInTheDocument()
    await waitFor(() => expect(screen.getByRole("button", { name: "Add Worker" })).toHaveFocus())
  })

  it("contains worker deletion focus and restores the invoking row action", async () => {
    // Given: one worker whose exact row delete action is available.
    const apiClient = createApiClient({
      fetcher: async () => Response.json({
        items: [{
          id: "550e8400-e29b-41d4-a716-446655440000",
          version: 4,
          name: "render-east",
          api_url: "https://worker.example/api/",
          enabled: true,
          online: false,
          compute_slots: 4,
          capabilities: { workflows: [], refreshed_at: null },
          capacity: { used_slots: 0, available_slots: 4, assigned_tasks: 0, staged_tasks: 0, processing_tasks: 0, active_uploads: 0, active_downloads: 0, progress: null },
          last_seen_at: null,
          last_assigned_at: null,
          created_at: "2030-01-01T00:00:00Z",
          updated_at: "2030-01-01T00:01:00Z",
          last_error: null,
        }],
        total: 1,
      }),
      onUnauthorized: () => undefined,
    })
    render(<WorkersPage apiClient={apiClient} />)
    const deleteButton = await screen.findByRole("button", { name: "Delete render-east" })

    // When: deletion is opened, keyboard focus wraps, and Escape cancels.
    fireEvent.click(deleteButton)
    const confirmation = screen.getByRole("alertdialog", { name: "Delete render-east?" })
    const keepWorker = screen.getByRole("button", { name: "Keep Worker" })
    const confirmDelete = screen.getByRole("button", { name: "Delete Worker" })
    await waitFor(() => expect(keepWorker).toHaveFocus())
    fireEvent.keyDown(confirmation, { key: "Tab", shiftKey: true })
    expect(confirmDelete).toHaveFocus()
    fireEvent.keyDown(confirmation, { key: "Tab" })
    expect(keepWorker).toHaveFocus()
    fireEvent.keyDown(confirmation, { key: "Escape" })

    // Then: the modal closes and focus returns to the exact row action.
    expect(screen.queryByRole("alertdialog", { name: "Delete render-east?" })).not.toBeInTheDocument()
    await waitFor(() => expect(deleteButton).toHaveFocus())
  })

  it("sends the latest worker version when a health probe updates the row during delete confirmation", async () => {
    // Given: one worker at version 4 whose delete confirmation dialog is open.
    const initialWorker = {
      id: "550e8400-e29b-41d4-a716-446655440000",
      version: 4,
      name: "render-east",
      transport: "http" as const,
      api_url: "https://worker.example/api/",
      has_password: false,
      enabled: true,
      online: true,
      compute_slots: 4,
      capabilities: { workflows: [], invalid_workflows: [], refreshed_at: null },
      capacity: { used_slots: 0, available_slots: 4, assigned_tasks: 0, staged_tasks: 0, processing_tasks: 0, active_uploads: 0, active_downloads: 0, progress: null },
      last_seen_at: "2030-01-01T00:01:00Z",
      last_assigned_at: null,
      created_at: "2030-01-01T00:00:00Z",
      updated_at: "2030-01-01T00:01:00Z",
      last_error: null,
    }
    const deleteUrls: string[] = []
    let deleted = false
    const apiClient = createApiClient({
      fetcher: async (input, init) => {
        const request = new Request(input, init)
        if (request.method === "DELETE") {
          deleteUrls.push(request.url)
          if (new URL(request.url).searchParams.get("version") !== "5") {
            return Response.json({ error: { code: "conflict", message: "worker changed since it was read", retryable: false, field_errors: [] } }, { status: 409 })
          }
          deleted = true
          return Response.json({ worker_id: initialWorker.id, deleted: true })
        }
        return Response.json({ items: deleted ? [] : [initialWorker], total: deleted ? 0 : 1 })
      },
      onUnauthorized: () => undefined,
    })
    render(<WorkersPage apiClient={apiClient} />)
    fireEvent.click(await screen.findByRole("button", { name: "Delete render-east" }))
    expect(screen.getByRole("alertdialog", { name: "Delete render-east?" })).toBeInTheDocument()

    // When: a live health probe bumps the worker to version 5 before the operator confirms.
    act(() => {
      appWorkerUpdateStore.publish({ ...initialWorker, version: 5, updated_at: "2030-01-01T00:02:00Z" })
    })
    await act(async () => {
      await Promise.resolve()
    })
    fireEvent.click(screen.getByRole("button", { name: "Delete Worker" }))

    // Then: DELETE sends version 5 instead of the stale version captured when the dialog opened.
    await waitFor(() => expect(deleteUrls).toHaveLength(1))
    expect(new URL(deleteUrls[0] ?? "").searchParams.get("version")).toBe("5")
    expect(await screen.findByText("No workers registered. Add a worker to make scheduling capacity available.")).toBeInTheDocument()
  })

  it("uses the live version when a health-only delta arrives while editing a worker", async () => {
    // Given: one worker at version 4 whose edit dialog is open.
    const initialWorker: Worker = {
      id: "550e8400-e29b-41d4-a716-446655440000",
      version: 4,
      name: "render-east",
      transport: "http",
      api_url: "https://worker.example/api/",
      has_password: false,
      enabled: true,
      online: true,
      compute_slots: 4,
      capabilities: { workflows: [], invalid_workflows: [], refreshed_at: null },
      capacity: { used_slots: 0, available_slots: 4, assigned_tasks: 0, staged_tasks: 0, processing_tasks: 0, active_uploads: 0, active_downloads: 0, progress: null },
      last_seen_at: "2030-01-01T00:01:00Z",
      last_assigned_at: null,
      created_at: "2030-01-01T00:00:00Z",
      updated_at: "2030-01-01T00:01:00Z",
      last_error: null,
    }
    let currentWorker: Worker = { ...initialWorker }
    const putBodies: WorkerUpdateRequest[] = []
    const apiClient = createApiClient({
      fetcher: async (input, init) => {
        const request = new Request(input, init)
        if (request.method === "PUT") {
          const body = workerUpdateRequestSchema.parse(await request.json())
          putBodies.push(body)
          if (body.version !== currentWorker.version) {
            return Response.json({ error: { code: "conflict", message: "worker changed since it was read", retryable: false, field_errors: [] } }, { status: 409 })
          }
          currentWorker = { ...currentWorker, version: currentWorker.version + 1, name: body.name }
          return Response.json(currentWorker)
        }
        return Response.json({ items: [currentWorker], total: 1 })
      },
      onUnauthorized: () => undefined,
    })
    render(<WorkersPage apiClient={apiClient} />)
    fireEvent.click(await screen.findByRole("button", { name: "Edit render-east" }))
    expect(screen.getByRole("dialog", { name: "Edit Worker" })).toBeInTheDocument()

    // When: a health-only SSE delta bumps the worker to version 5 without changing policy fields.
    currentWorker = { ...initialWorker, version: 5, online: false, last_error: "health check timed out", updated_at: "2030-01-01T00:02:00Z" }
    act(() => {
      appWorkerUpdateStore.publish(currentWorker)
    })
    await act(async () => {
      await Promise.resolve()
    })
    fireEvent.change(screen.getByLabelText("Worker name"), { target: { value: "render-east-renamed" } })
    fireEvent.click(screen.getByRole("button", { name: "Save Worker" }))

    // Then: PUT sends live version 5 and succeeds without a spurious conflict.
    await waitFor(() => expect(putBodies).toHaveLength(1))
    expect(putBodies[0]?.version).toBe(5)
    await waitFor(() => expect(screen.queryByRole("dialog", { name: "Edit Worker" })).not.toBeInTheDocument())
  })

  it("keeps the opened version when a live policy field changes during editing", async () => {
    // Given: one worker at version 4 whose edit dialog is open.
    const initialWorker: Worker = {
      id: "550e8400-e29b-41d4-a716-446655440000",
      version: 4,
      name: "render-east",
      transport: "http",
      api_url: "https://worker.example/api/",
      has_password: false,
      enabled: true,
      online: true,
      compute_slots: 4,
      capabilities: { workflows: [], invalid_workflows: [], refreshed_at: null },
      capacity: { used_slots: 0, available_slots: 4, assigned_tasks: 0, staged_tasks: 0, processing_tasks: 0, active_uploads: 0, active_downloads: 0, progress: null },
      last_seen_at: "2030-01-01T00:01:00Z",
      last_assigned_at: null,
      created_at: "2030-01-01T00:00:00Z",
      updated_at: "2030-01-01T00:01:00Z",
      last_error: null,
    }
    let currentWorker: Worker = { ...initialWorker }
    const putBodies: WorkerUpdateRequest[] = []
    const apiClient = createApiClient({
      fetcher: async (input, init) => {
        const request = new Request(input, init)
        if (request.method === "PUT") {
          const body = workerUpdateRequestSchema.parse(await request.json())
          putBodies.push(body)
          if (body.version !== currentWorker.version) {
            return Response.json({ error: { code: "conflict", message: "worker changed since it was read", retryable: false, field_errors: [] } }, { status: 409 })
          }
          currentWorker = { ...currentWorker, version: currentWorker.version + 1, name: body.name }
          return Response.json(currentWorker)
        }
        return Response.json({ items: [currentWorker], total: 1 })
      },
      onUnauthorized: () => undefined,
    })
    render(<WorkersPage apiClient={apiClient} />)
    fireEvent.click(await screen.findByRole("button", { name: "Edit render-east" }))
    expect(screen.getByRole("dialog", { name: "Edit Worker" })).toBeInTheDocument()

    // When: another operator updates compute_slots to 8 (version 5) while this dialog is open.
    currentWorker = { ...initialWorker, version: 5, compute_slots: 8, updated_at: "2030-01-01T00:02:00Z" }
    act(() => {
      appWorkerUpdateStore.publish(currentWorker)
    })
    await act(async () => {
      await Promise.resolve()
    })
    fireEvent.change(screen.getByLabelText("Worker name"), { target: { value: "render-east-renamed" } })
    fireEvent.click(screen.getByRole("button", { name: "Save Worker" }))

    // Then: PUT sends the opened version 4 so the backend detects the conflict with 409.
    await waitFor(() => expect(putBodies).toHaveLength(1))
    expect(putBodies[0]?.version).toBe(4)
    expect(await screen.findByRole("alert")).toHaveTextContent(/changed on the Controller|worker changed/i)
    expect(screen.getByRole("dialog", { name: "Edit Worker" })).toBeInTheDocument()
  })

  it("reloads the edit form with the current worker after a conflict so the next save succeeds", async () => {
    // Given: one worker at version 4 whose edit dialog is open.
    const initialWorker: Worker = {
      id: "550e8400-e29b-41d4-a716-446655440000",
      version: 4,
      name: "render-east",
      transport: "http",
      api_url: "https://worker.example/api/",
      has_password: false,
      enabled: true,
      online: true,
      compute_slots: 4,
      capabilities: { workflows: [], invalid_workflows: [], refreshed_at: null },
      capacity: { used_slots: 0, available_slots: 4, assigned_tasks: 0, staged_tasks: 0, processing_tasks: 0, active_uploads: 0, active_downloads: 0, progress: null },
      last_seen_at: "2030-01-01T00:01:00Z",
      last_assigned_at: null,
      created_at: "2030-01-01T00:00:00Z",
      updated_at: "2030-01-01T00:01:00Z",
      last_error: null,
    }
    let currentWorker: Worker = { ...initialWorker }
    const putBodies: WorkerUpdateRequest[] = []
    const apiClient = createApiClient({
      fetcher: async (input, init) => {
        const request = new Request(input, init)
        if (request.method === "PUT") {
          const body = workerUpdateRequestSchema.parse(await request.json())
          putBodies.push(body)
          if (body.version !== currentWorker.version) {
            return Response.json({ error: { code: "conflict", message: "worker changed since it was read", retryable: false, field_errors: [] } }, { status: 409 })
          }
          currentWorker = { ...currentWorker, version: currentWorker.version + 1, name: body.name, compute_slots: body.compute_slots }
          return Response.json(currentWorker)
        }
        return Response.json({ items: [currentWorker], total: 1 })
      },
      onUnauthorized: () => undefined,
    })
    render(<WorkersPage apiClient={apiClient} />)
    fireEvent.click(await screen.findByRole("button", { name: "Edit render-east" }))

    // When: another operator raises compute_slots to 8 (version 5) and this dialog saves with version 4.
    currentWorker = { ...initialWorker, version: 5, compute_slots: 8, updated_at: "2030-01-01T00:02:00Z" }
    fireEvent.change(screen.getByLabelText("Worker name"), { target: { value: "render-east-renamed" } })
    fireEvent.click(screen.getByRole("button", { name: "Save Worker" }))
    await waitFor(() => expect(putBodies).toHaveLength(1))
    expect(putBodies[0]?.version).toBe(4)

    // Then: the dialog reloads the current values and says so.
    await waitFor(() => expect(within(screen.getByRole("dialog", { name: "Edit Worker" })).getByLabelText("Compute slots")).toHaveValue(8))
    const dialog = screen.getByRole("dialog", { name: "Edit Worker" })
    expect(within(dialog).getByLabelText("Worker name")).toHaveValue("render-east")
    expect(within(dialog).getByRole("alert")).toHaveTextContent("The form now shows its current values")

    // And: saving again sends version 5 and succeeds.
    fireEvent.change(within(dialog).getByLabelText("Worker name"), { target: { value: "render-east-renamed" } })
    fireEvent.click(within(dialog).getByRole("button", { name: "Save Worker" }))
    await waitFor(() => expect(putBodies).toHaveLength(2))
    expect(putBodies[1]?.version).toBe(5)
    expect(putBodies[1]?.compute_slots).toBe(8)
    await waitFor(() => expect(screen.queryByRole("dialog", { name: "Edit Worker" })).not.toBeInTheDocument())
  })

  it.each([
    ["succeeds", () => Response.json(createdWorker)],
    ["fails", () => Response.json({ error: { code: "invalid_request", message: "name is taken", retryable: false, field_errors: [{ field: "name", code: "invalid_value", message: "name is taken" }] } }, { status: 400 })],
  ] as const)("leaves a reopened Add Worker form alone when the dismissed form's save %s late", async (_outcome, answer) => {
    // Given: an Add Worker save whose POST stays pending.
    let finishPost!: (response: Response) => void
    const apiClient = createApiClient({
      fetcher: async (input, init) => {
        const request = new Request(input, init)
        if (request.method === "POST") return new Promise<Response>((resolve) => { finishPost = resolve })
        return Response.json({ items: [], total: 0 })
      },
      onUnauthorized: () => undefined,
    })
    render(<WorkersPage apiClient={apiClient} />)
    fireEvent.click(screen.getByRole("button", { name: "Add Worker" }))
    fireEvent.change(screen.getByLabelText("Worker name"), { target: { value: "render-east" } })
    fireEvent.change(screen.getByLabelText("Worker API URL"), { target: { value: "https://worker.example/api/" } })
    fireEvent.click(screen.getByRole("button", { name: "Save Worker" }))
    await waitFor(() => expect(finishPost).toBeTypeOf("function"))

    // When: the operator dismisses it with Escape, opens Add Worker again, and the first POST then answers.
    fireEvent(screen.getByRole("dialog", { name: "Add Worker" }), new Event("cancel", { cancelable: true }))
    expect(screen.queryByRole("dialog")).not.toBeInTheDocument()
    fireEvent.click(screen.getByRole("button", { name: "Add Worker" }))
    fireEvent.change(screen.getByLabelText("Worker name"), { target: { value: "render-west" } })
    await act(async () => {
      finishPost(answer())
      await new Promise((resolve) => setTimeout(resolve, 0))
    })

    // Then: the new form stays open with its own input and no error from the old one.
    const dialog = screen.getByRole("dialog", { name: "Add Worker" })
    expect(within(dialog).getByLabelText("Worker name")).toHaveValue("render-west")
    expect(screen.queryByRole("alert")).not.toBeInTheDocument()
  })

  it("does not take focus back when a dismissed form's save finishes after focus moved on", async () => {
    // Given: an Add Worker save whose POST stays pending.
    let finishPost!: (response: Response) => void
    const apiClient = createApiClient({
      fetcher: async (input, init) => {
        const request = new Request(input, init)
        if (request.method === "POST") return new Promise<Response>((resolve) => { finishPost = resolve })
        return Response.json({ items: [], total: 0 })
      },
      onUnauthorized: () => undefined,
    })
    render(<><WorkersPage apiClient={apiClient} /><button type="button">Elsewhere</button></>)
    fireEvent.click(screen.getByRole("button", { name: "Add Worker" }))
    fireEvent.change(screen.getByLabelText("Worker name"), { target: { value: "render-east" } })
    fireEvent.change(screen.getByLabelText("Worker API URL"), { target: { value: "https://worker.example/api/" } })
    fireEvent.click(screen.getByRole("button", { name: "Save Worker" }))
    await waitFor(() => expect(finishPost).toBeTypeOf("function"))

    // When: the operator dismisses it with Escape, moves on, and the POST then succeeds.
    fireEvent(screen.getByRole("dialog", { name: "Add Worker" }), new Event("cancel", { cancelable: true }))
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 0))
    })
    const elsewhere = screen.getByRole("button", { name: "Elsewhere" })
    elsewhere.focus()
    await act(async () => {
      finishPost(Response.json(createdWorker))
      await new Promise((resolve) => setTimeout(resolve, 0))
    })

    // Then: focus stays where the operator put it.
    expect(elsewhere).toHaveFocus()
  })
})
