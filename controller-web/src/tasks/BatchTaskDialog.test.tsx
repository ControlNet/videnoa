import { fireEvent, render, screen, waitFor } from "@testing-library/react"
import { describe, expect, it, vi } from "vitest"

import { createApiClient } from "../api/client"
import type { Task } from "../api/taskSchemas"
import { BatchTaskDialog } from "./BatchTaskDialog"

function createdTask(inputPath: string, outputPath: string, index: number): Task {
  return {
    id: `00000000-0000-4000-8000-00000000000${index}`,
    version: 1,
    status: "queued",
    input_path: inputPath,
    output_path: outputPath,
    input_extension: "mkv",
    output_extension: "mkv",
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
}

function previewItem(inputPath: string, outputPath: string) {
  return {
    request: {
      input_path: inputPath,
      output_path: outputPath,
      workflow: "anime-2x",
      priority: 0,
      source: "manual" as const,
      source_reference: null,
    },
    error: null,
    validation_error: null,
    output_key: outputPath,
  }
}

async function openPreview(apiClient: ReturnType<typeof createApiClient>) {
  const onClose = vi.fn()
  const onCreated = vi.fn()
  render(<BatchTaskDialog apiClient={apiClient} onClose={onClose} onCreated={onCreated} />)
  fireEvent.change(screen.getByLabelText("Input Pattern"), { target: { value: "/media/*.mkv" } })
  fireEvent.change(screen.getByLabelText("Workflow"), { target: { value: "anime-2x" } })
  fireEvent.click(screen.getByRole("button", { name: "Preview Tasks" }))
  await screen.findByRole("button", { name: "Create Tasks" })
  return { onClose, onCreated }
}

describe("BatchTaskDialog", () => {
  it("skips a failed row and continues creating the remaining tasks", async () => {
    const submitted: string[] = []
    const items = [
      previewItem("/media/a.mkv", "/media/a.AI.mkv"),
      previewItem("/media/b.mkv", "/media/b.AI.mkv"),
      previewItem("/media/c.mkv", "/media/c.AI.mkv"),
    ]
    const fetcher: typeof fetch = async (input, init) => {
      const request = new Request(input, init)
      const path = new URL(request.url).pathname
      if (path === "/api/tasks/batch-preview") return Response.json({ items })
      if (path === "/api/tasks" && request.method === "POST") {
        const body = await request.json() as { input_path: string; output_path: string }
        submitted.push(body.input_path)
        if (body.input_path === "/media/b.mkv") {
          return Response.json(
            { error: { code: "invalid_request", message: "request validation failed", retryable: false, field_errors: [{ field: "output_path", code: "conflict", message: "Output already exists." }] } },
            { status: 400 },
          )
        }
        return Response.json(createdTask(body.input_path, body.output_path, submitted.length), { status: 201 })
      }
      return Response.json({ items: [] })
    }
    const apiClient = createApiClient({ fetcher, onUnauthorized: () => undefined })
    await openPreview(apiClient)

    // First run creates row A and pauses on row B.
    fireEvent.click(screen.getByRole("button", { name: "Create Tasks" }))
    expect(await screen.findByText("Output already exists.")).toBeInTheDocument()
    expect(screen.getByRole("button", { name: "Remove task /media/a.mkv" })).toBeDisabled()
    expect(screen.getByRole("button", { name: "Remove task /media/b.mkv" })).toBeEnabled()

    // Skipping the failed row marks it removed and creates row C.
    fireEvent.click(screen.getByRole("button", { name: "Skip Failed & Continue" }))
    expect(await screen.findByRole("button", { name: "Done" })).toBeInTheDocument()
    expect(submitted).toEqual(["/media/a.mkv", "/media/b.mkv", "/media/c.mkv"])
    expect(screen.getByText("Removed")).toBeInTheDocument()
    expect(screen.getAllByText("Created")).toHaveLength(2)
  })

  it("allows removing a failed row manually and continuing remaining tasks", async () => {
    const submitted: string[] = []
    const items = [
      previewItem("/media/a.mkv", "/media/a.AI.mkv"),
      previewItem("/media/b.mkv", "/media/b.AI.mkv"),
      previewItem("/media/c.mkv", "/media/c.AI.mkv"),
    ]
    const fetcher: typeof fetch = async (input, init) => {
      const request = new Request(input, init)
      const path = new URL(request.url).pathname
      if (path === "/api/tasks/batch-preview") return Response.json({ items })
      if (path === "/api/tasks" && request.method === "POST") {
        const body = await request.json() as { input_path: string; output_path: string }
        submitted.push(body.input_path)
        if (body.input_path === "/media/b.mkv") {
          return Response.json(
            { error: { code: "invalid_request", message: "output exists", retryable: false, field_errors: [] } },
            { status: 400 },
          )
        }
        return Response.json(createdTask(body.input_path, body.output_path, submitted.length), { status: 201 })
      }
      return Response.json({ items: [] })
    }
    const apiClient = createApiClient({ fetcher, onUnauthorized: () => undefined })
    await openPreview(apiClient)

    fireEvent.click(screen.getByRole("button", { name: "Create Tasks" }))
    expect(await screen.findByText("output exists")).toBeInTheDocument()

    // Remove the failed row and continue with the remaining ready row.
    fireEvent.click(screen.getByRole("button", { name: "Remove task /media/b.mkv" }))
    expect(screen.getByText("Removed")).toBeInTheDocument()
    fireEvent.click(screen.getByRole("button", { name: "Continue Remaining" }))
    expect(await screen.findByRole("button", { name: "Done" })).toBeInTheDocument()
    expect(submitted).toEqual(["/media/a.mkv", "/media/b.mkv", "/media/c.mkv"])
  })

  it("replays a transiently failed row with the same idempotency key on retry", async () => {
    const attempts: { input: string; key: string | null }[] = []
    const items = [
      previewItem("/media/a.mkv", "/media/a.AI.mkv"),
      previewItem("/media/b.mkv", "/media/b.AI.mkv"),
    ]
    let failedOnce = false
    const fetcher: typeof fetch = async (input, init) => {
      const request = new Request(input, init)
      const path = new URL(request.url).pathname
      if (path === "/api/tasks/batch-preview") return Response.json({ items })
      if (path === "/api/tasks" && request.method === "POST") {
        const body = await request.json() as { input_path: string; output_path: string }
        attempts.push({ input: body.input_path, key: request.headers.get("Idempotency-Key") })
        if (body.input_path === "/media/a.mkv" && !failedOnce) {
          failedOnce = true
          throw new TypeError("connection reset")
        }
        return Response.json(createdTask(body.input_path, body.output_path, attempts.length), { status: 201 })
      }
      return Response.json({ items: [] })
    }
    const apiClient = createApiClient({ fetcher, onUnauthorized: () => undefined })
    await openPreview(apiClient)

    fireEvent.click(screen.getByRole("button", { name: "Create Tasks" }))
    expect(await screen.findByRole("button", { name: "Retry Remaining" })).toBeInTheDocument()

    fireEvent.click(screen.getByRole("button", { name: "Retry Remaining" }))
    expect(await screen.findByRole("button", { name: "Done" })).toBeInTheDocument()
    await waitFor(() => expect(attempts).toHaveLength(3))
    expect(attempts[0]?.input).toBe("/media/a.mkv")
    expect(attempts[1]?.input).toBe("/media/a.mkv")
    expect(attempts[1]?.key).toBe(attempts[0]?.key)
    expect(attempts[2]?.input).toBe("/media/b.mkv")
  })

  it("finishes cleanly when the final remaining failed row is removed", async () => {
    const items = [
      previewItem("/media/a.mkv", "/media/a.AI.mkv"),
      previewItem("/media/b.mkv", "/media/b.AI.mkv"),
    ]
    const fetcher: typeof fetch = async (input, init) => {
      const request = new Request(input, init)
      const path = new URL(request.url).pathname
      if (path === "/api/tasks/batch-preview") return Response.json({ items })
      if (path === "/api/tasks" && request.method === "POST") {
        const body = await request.json() as { input_path: string; output_path: string }
        if (body.input_path === "/media/b.mkv") {
          return Response.json(
            { error: { code: "invalid_request", message: "output exists", retryable: false, field_errors: [] } },
            { status: 400 },
          )
        }
        return Response.json(createdTask(body.input_path, body.output_path, 1), { status: 201 })
      }
      return Response.json({ items: [] })
    }
    const apiClient = createApiClient({ fetcher, onUnauthorized: () => undefined })
    await openPreview(apiClient)

    fireEvent.click(screen.getByRole("button", { name: "Create Tasks" }))
    expect(await screen.findByText("output exists")).toBeInTheDocument()

    fireEvent.click(screen.getByRole("button", { name: "Remove task /media/b.mkv" }))
    expect(screen.getByRole("button", { name: "Done" })).toBeInTheDocument()
    expect(screen.queryByRole("alert")).not.toBeInTheDocument()
  })
})
