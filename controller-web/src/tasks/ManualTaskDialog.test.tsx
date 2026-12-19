import { act, fireEvent, render, screen, waitFor } from "@testing-library/react"
import { describe, expect, it, vi } from "vitest"

import { createApiClient } from "../api/client"
import type { Task } from "../api/taskSchemas"
import { ManualTaskDialog } from "./ManualTaskDialog"

const createdTask: Task = {
  id: "00000000-0000-4000-8000-000000000044",
  version: 1,
  status: "queued",
  input_path: "/media/in.mkv",
  output_path: "/media/out.mp4",
  input_extension: "mkv",
  output_extension: "mp4",
  workflow: "anime-2x",
  priority: 0,
  source: "manual",
  source_reference: null,
  input_size: 1024,
  worker_id: null,
  requested_worker_id: null,
  remote_job_id: null,
  progress: {
    percent: 0,
    processed_frames: null,
    total_frames: null,
    frames_per_second: null,
    eta_seconds: null,
    bytes_transferred: null,
    bytes_total: null,
  },
  attempt_count: 0,
  failure: null,
  cancel_requested_at: null,
  created_at: "2030-01-01T00:00:00Z",
  updated_at: "2030-01-01T00:00:00Z",
  completed_at: null,
  allowed_actions: ["cancel"],
}

describe("ManualTaskDialog", () => {
  it("prevents duplicate POST /api/tasks requests on rapid double submit", async () => {
    const postRequests: Request[] = []
    let resolvePost: ((response: Response) => void) | null = null
    const fetcher: typeof fetch = (input, init) => {
      const request = new Request(input, init)
      if (request.method === "POST") {
        postRequests.push(request)
        return new Promise<Response>((resolve) => {
          resolvePost = resolve
        })
      }
      return Promise.resolve(Response.json({ items: [] }))
    }
    const apiClient = createApiClient({ fetcher, onUnauthorized: () => undefined })
    const onCreated = vi.fn()
    const onClose = vi.fn()

    render(<ManualTaskDialog apiClient={apiClient} open onClose={onClose} onCreated={onCreated} />)

    fireEvent.change(screen.getByLabelText("Input Path"), { target: { value: "/media/in.mkv" } })
    fireEvent.change(screen.getByLabelText("Output Path"), { target: { value: "/media/out.mp4" } })
    fireEvent.change(screen.getByLabelText("Workflow"), { target: { value: "anime-2x" } })

    const form = screen.getByRole("button", { name: "Create Task" }).closest("form")
    if (form === null) throw new Error("expected task dialog form")

    // Submit twice synchronously before React disables the submit button.
    act(() => {
      fireEvent.submit(form)
      fireEvent.submit(form)
    })

    await waitFor(() => expect(postRequests).toHaveLength(1))
    expect(postRequests[0]?.headers.get("Idempotency-Key")).toBeTruthy()

    await act(async () => {
      resolvePost?.(Response.json(createdTask, { status: 201 }))
      await Promise.resolve()
    })

    await waitFor(() => expect(onCreated).toHaveBeenCalledTimes(1))
    expect(postRequests).toHaveLength(1)
    expect(onClose).toHaveBeenCalledTimes(1)
  })

  it("marks creation uncertain and replays the same key when the request times out", async () => {
    vi.useFakeTimers({ shouldAdvanceTime: true })
    try {
      const postRequests: Request[] = []
      const fetcher: typeof fetch = (input, init) => {
        const request = new Request(input, init)
        if (request.method === "POST") {
          postRequests.push(request)
          return new Promise<Response>(() => {})
        }
        return Promise.resolve(Response.json({ items: [] }))
      }
      const apiClient = createApiClient({ fetcher, onUnauthorized: () => undefined })

      render(<ManualTaskDialog apiClient={apiClient} open onClose={vi.fn()} onCreated={vi.fn()} />)
      fireEvent.change(screen.getByLabelText("Input Path"), { target: { value: "/media/in.mkv" } })
      fireEvent.change(screen.getByLabelText("Output Path"), { target: { value: "/media/out.mp4" } })
      fireEvent.change(screen.getByLabelText("Workflow"), { target: { value: "anime-2x" } })
      const form = screen.getByRole("button", { name: "Create Task" }).closest("form")
      if (form === null) throw new Error("expected task dialog form")

      // The first POST stalls until the client timeout fires.
      act(() => {
        fireEvent.submit(form)
      })
      await waitFor(() => expect(postRequests).toHaveLength(1))
      await act(async () => {
        await vi.advanceTimersByTimeAsync(15_001)
      })

      await waitFor(() => expect(screen.getByText(/creation is uncertain/)).toBeTruthy())

      act(() => {
        fireEvent.submit(form)
      })
      await waitFor(() => expect(postRequests).toHaveLength(2))
      expect(postRequests[1]?.headers.get("Idempotency-Key")).toBe(postRequests[0]?.headers.get("Idempotency-Key"))
    } finally {
      vi.useRealTimers()
    }
  })

  it("preserves the idempotency key when an edit after an uncertain create is undone", async () => {
    const postRequests: Request[] = []
    const fetcher: typeof fetch = (input, init) => {
      const request = new Request(input, init)
      if (request.method === "POST") {
        postRequests.push(request)
        if (postRequests.length === 1) return Promise.reject(new TypeError("connection dropped"))
        return Promise.resolve(Response.json(createdTask, { status: 201 }))
      }
      return Promise.resolve(Response.json({ items: [] }))
    }
    const apiClient = createApiClient({ fetcher, onUnauthorized: () => undefined })
    const onCreated = vi.fn()

    render(<ManualTaskDialog apiClient={apiClient} open onClose={vi.fn()} onCreated={onCreated} />)
    fireEvent.change(screen.getByLabelText("Input Path"), { target: { value: "/media/in.mkv" } })
    const outputInput = screen.getByLabelText("Output Path")
    fireEvent.change(outputInput, { target: { value: "/media/out.mp4" } })
    fireEvent.change(screen.getByLabelText("Workflow"), { target: { value: "anime-2x" } })

    // First submit drops over the network and leaves creation uncertain.
    fireEvent.click(screen.getByRole("button", { name: "Create Task" }))
    await waitFor(() => expect(screen.getByRole("button", { name: "Retry Same Task" })).toBeInTheDocument())
    expect(postRequests).toHaveLength(1)

    // Editing changes the submit button to Create Task, and undoing restores Retry Same Task.
    fireEvent.change(outputInput, { target: { value: "/media/out-edited.mp4" } })
    expect(screen.getByRole("button", { name: "Create Task" })).toBeInTheDocument()
    fireEvent.change(outputInput, { target: { value: "/media/out.mp4" } })
    expect(screen.getByRole("button", { name: "Retry Same Task" })).toBeInTheDocument()

    // Retrying after undoing the edit replays the original Idempotency-Key.
    fireEvent.click(screen.getByRole("button", { name: "Retry Same Task" }))
    await waitFor(() => expect(onCreated).toHaveBeenCalledTimes(1))
    expect(postRequests).toHaveLength(2)
    expect(postRequests[1]?.headers.get("Idempotency-Key")).toBe(postRequests[0]?.headers.get("Idempotency-Key"))
  })

  it("rotates the idempotency key when submitting a changed payload after an uncertain create", async () => {
    const postRequests: Request[] = []
    const fetcher: typeof fetch = (input, init) => {
      const request = new Request(input, init)
      if (request.method === "POST") {
        postRequests.push(request)
        if (postRequests.length === 1) return Promise.reject(new TypeError("connection dropped"))
        return Promise.resolve(Response.json({ ...createdTask, output_path: "/media/out-new.mp4" }, { status: 201 }))
      }
      return Promise.resolve(Response.json({ items: [] }))
    }
    const apiClient = createApiClient({ fetcher, onUnauthorized: () => undefined })
    const onCreated = vi.fn()

    render(<ManualTaskDialog apiClient={apiClient} open onClose={vi.fn()} onCreated={onCreated} />)
    fireEvent.change(screen.getByLabelText("Input Path"), { target: { value: "/media/in.mkv" } })
    const outputInput = screen.getByLabelText("Output Path")
    fireEvent.change(outputInput, { target: { value: "/media/out.mp4" } })
    fireEvent.change(screen.getByLabelText("Workflow"), { target: { value: "anime-2x" } })

    fireEvent.click(screen.getByRole("button", { name: "Create Task" }))
    await waitFor(() => expect(screen.getByRole("button", { name: "Retry Same Task" })).toBeInTheDocument())

    fireEvent.change(outputInput, { target: { value: "/media/out-new.mp4" } })
    fireEvent.click(screen.getByRole("button", { name: "Create Task" }))
    await waitFor(() => expect(onCreated).toHaveBeenCalledTimes(1))
    expect(postRequests).toHaveLength(2)
    expect(postRequests[1]?.headers.get("Idempotency-Key")).not.toBe(postRequests[0]?.headers.get("Idempotency-Key"))
  })

  it.each([
    [
      "502 proxy error",
      () => new Response(JSON.stringify({ error: { code: "unavailable", message: "bad gateway", retryable: true, field_errors: [] } }), {
        status: 502,
        headers: { "content-type": "application/json" },
      }),
    ],
    [
      "500 internal error",
      () => new Response(JSON.stringify({ error: { code: "internal_error", message: "server error", retryable: false, field_errors: [] } }), {
        status: 500,
        headers: { "content-type": "application/json" },
      }),
    ],
    [
      "201 malformed response",
      () => Response.json({ id: "not-a-task" }, { status: 201 }),
    ],
  ])("preserves the idempotency key on %s and replays it on retry", async (_case, buildErrorResponse) => {
    const postRequests: Request[] = []
    const fetcher: typeof fetch = (input, init) => {
      const request = new Request(input, init)
      if (request.method === "POST") {
        postRequests.push(request)
        if (postRequests.length === 1) return Promise.resolve(buildErrorResponse())
        return Promise.resolve(Response.json(createdTask, { status: 201 }))
      }
      return Promise.resolve(Response.json({ items: [] }))
    }
    const apiClient = createApiClient({ fetcher, onUnauthorized: () => undefined })
    const onCreated = vi.fn()

    render(<ManualTaskDialog apiClient={apiClient} open onClose={vi.fn()} onCreated={onCreated} />)
    fireEvent.change(screen.getByLabelText("Input Path"), { target: { value: "/media/in.mkv" } })
    fireEvent.change(screen.getByLabelText("Output Path"), { target: { value: "/media/out.mp4" } })
    fireEvent.change(screen.getByLabelText("Workflow"), { target: { value: "anime-2x" } })

    fireEvent.click(screen.getByRole("button", { name: "Create Task" }))
    await waitFor(() => expect(screen.getByRole("button", { name: "Retry Same Task" })).toBeInTheDocument())
    expect(postRequests).toHaveLength(1)

    fireEvent.click(screen.getByRole("button", { name: "Retry Same Task" }))
    await waitFor(() => expect(onCreated).toHaveBeenCalledTimes(1))
    expect(postRequests).toHaveLength(2)
    expect(postRequests[1]?.headers.get("Idempotency-Key")).toBe(postRequests[0]?.headers.get("Idempotency-Key"))
  })

  it("clears the idempotency key on a definitive 400 rejection", async () => {
    const postRequests: Request[] = []
    const fetcher: typeof fetch = (input, init) => {
      const request = new Request(input, init)
      if (request.method === "POST") {
        postRequests.push(request)
        if (postRequests.length === 1) {
          return Promise.resolve(
            new Response(
              JSON.stringify({
                error: {
                  code: "invalid_request",
                  message: "invalid task",
                  retryable: false,
                  field_errors: [{ field: "output_path", code: "invalid_value", message: "output path exists" }],
                },
              }),
              { status: 400, headers: { "content-type": "application/json" } },
            ),
          )
        }
        return Promise.resolve(Response.json(createdTask, { status: 201 }))
      }
      return Promise.resolve(Response.json({ items: [] }))
    }
    const apiClient = createApiClient({ fetcher, onUnauthorized: () => undefined })
    const onCreated = vi.fn()

    render(<ManualTaskDialog apiClient={apiClient} open onClose={vi.fn()} onCreated={onCreated} />)
    fireEvent.change(screen.getByLabelText("Input Path"), { target: { value: "/media/in.mkv" } })
    fireEvent.change(screen.getByLabelText("Output Path"), { target: { value: "/media/out.mp4" } })
    fireEvent.change(screen.getByLabelText("Workflow"), { target: { value: "anime-2x" } })

    fireEvent.click(screen.getByRole("button", { name: "Create Task" }))
    await waitFor(() => expect(screen.getByRole("alert")).toBeInTheDocument())
    expect(screen.getByRole("button", { name: "Create Task" })).toBeInTheDocument()

    fireEvent.click(screen.getByRole("button", { name: "Create Task" }))
    await waitFor(() => expect(onCreated).toHaveBeenCalledTimes(1))
    expect(postRequests).toHaveLength(2)
    expect(postRequests[1]?.headers.get("Idempotency-Key")).not.toBe(postRequests[0]?.headers.get("Idempotency-Key"))
  })

  it("locks the fields while the create request is in flight, then focuses the rejected field", async () => {
    // Given: a create request that stays pending.
    let finishPost!: (response: Response) => void
    const fetcher: typeof fetch = (input, init) => {
      const request = new Request(input, init)
      if (request.method === "POST") return new Promise<Response>((resolve) => { finishPost = resolve })
      return Promise.resolve(Response.json({ items: [] }))
    }
    const apiClient = createApiClient({ fetcher, onUnauthorized: () => undefined })
    render(<ManualTaskDialog apiClient={apiClient} open onClose={vi.fn()} onCreated={vi.fn()} />)
    fireEvent.change(screen.getByLabelText("Input Path"), { target: { value: "/media/in.mkv" } })
    fireEvent.change(screen.getByLabelText("Output Path"), { target: { value: "/media/out.mp4" } })
    fireEvent.change(screen.getByLabelText("Workflow"), { target: { value: "anime-2x" } })

    // When: the operator submits.
    fireEvent.click(screen.getByRole("button", { name: "Create Task" }))
    await waitFor(() => expect(finishPost).toBeTypeOf("function"))

    // Then: no field takes an edit the response would overwrite.
    for (const label of ["Input Path", "Output Path", "Workflow", "Priority"]) expect(screen.getByLabelText(label)).toBeDisabled()

    // And: a rejection unlocks them and focuses the field it names.
    await act(async () => {
      finishPost(Response.json({
        error: { code: "invalid_request", message: "invalid task", retryable: false, field_errors: [{ field: "output_path", code: "invalid_value", message: "output path exists" }] },
      }, { status: 400 }))
    })
    await waitFor(() => expect(screen.getByLabelText("Output Path")).toHaveFocus())
    for (const label of ["Input Path", "Output Path", "Workflow", "Priority"]) expect(screen.getByLabelText(label)).toBeEnabled()
  })
})
