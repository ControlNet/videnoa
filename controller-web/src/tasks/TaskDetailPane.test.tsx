import { fireEvent, render, screen, waitFor } from "@testing-library/react"
import { describe, expect, it } from "vitest"

import { createApiClient } from "../api/client"
import type { Task, TaskDetail } from "../api/taskSchemas"
import { TaskDetailPane } from "./TaskDetailPane"

type PendingRequest = {
  readonly url: URL
  readonly method: string
  readonly body: Promise<unknown>
  readonly respond: (body: unknown, status?: number) => void
}

const taskAId = "00000000-0000-4000-8000-000000000031"
const taskBId = "00000000-0000-4000-8000-000000000032"

describe("task detail pane selection", () => {
  it("does not carry an open cancel confirmation over to another task", async () => {
    // Given: the operator opened the cancel confirmation for task A.
    const { apiClient, requests } = controlledApiClient()
    const props = { apiClient, onClose: () => undefined, onChanged: () => undefined }
    const { rerender } = render(<TaskDetailPane {...props} taskId={taskAId} />)
    await respondTo(requests, taskAId, detail(task(taskAId, "/media/task-a.mkv")))
    fireEvent.click(await screen.findByRole("button", { name: "Cancel Task" }))
    expect(screen.getByRole("alertdialog", { name: "Confirm Task Cancellation" })).toBeInTheDocument()

    // When: task B is selected in the table while that confirmation is open.
    rerender(<TaskDetailPane {...props} taskId={taskBId} />)
    await respondTo(requests, taskBId, detail(task(taskBId, "/media/task-b.mkv")))
    await screen.findByRole("heading", { name: /task-b\.mkv/ })

    // Then: task B shows no confirmation it was never given, and nothing was cancelled.
    expect(screen.queryByRole("alertdialog")).not.toBeInTheDocument()
    expect(requests.filter((request) => request.method === "POST")).toHaveLength(0)
  })

  it("extracts the filename from Windows backslash paths in the header", async () => {
    const { apiClient, requests } = controlledApiClient()
    render(<TaskDetailPane apiClient={apiClient} taskId={taskAId} onClose={() => undefined} onChanged={() => undefined} />)
    await respondTo(requests, taskAId, detail(task(taskAId, "C:\\Media\\Shows\\episode-01.mkv")))

    expect(await screen.findByRole("heading", { name: "Processing · episode-01.mkv" })).toBeInTheDocument()
  })
})

describe("task detail pane actions", () => {
  it("abandons a cancellation that waits for the Worker only after confirmation", async () => {
    // Given: a processing task whose cancellation waits and that the Controller lets the operator abandon.
    const { apiClient, requests } = controlledApiClient()
    const waiting = {
      ...task(taskAId, "/media/task-a.mkv"),
      version: 7,
      cancel_requested_at: "2030-01-01T00:02:00Z",
      allowed_actions: ["abandon"],
    }
    render(<TaskDetailPane apiClient={apiClient} taskId={taskAId} onClose={() => undefined} onChanged={() => undefined} />)
    await respondTo(requests, taskAId, detail(waiting))

    // When: the operator asks to abandon, then confirms.
    fireEvent.click(await screen.findByRole("button", { name: "Abandon Task" }))
    expect(screen.queryByRole("button", { name: "Cancel Task" })).not.toBeInTheDocument()
    expect(requests.filter((request) => request.method === "POST")).toHaveLength(0)
    expect(screen.getByRole("alertdialog", { name: "Confirm Task Abandon" })).toHaveTextContent("not confirmed")
    fireEvent.click(screen.getByRole("button", { name: "Confirm Abandon" }))

    // Then: the abandon is sent with the version the operator saw, and its outcome is reported.
    const post = await pendingPost(requests, `/api/tasks/${taskAId}/abandon`)
    expect(await post.body).toEqual({ version: 7 })
    post.respond({ task_id: taskAId, status: "failed" })
    expect(await screen.findByText(/Task abandoned/)).toBeInTheDocument()
  })

  it("discards a failed task only after confirmation and says when the Worker folder was kept", async () => {
    // Given: a failed task the Controller lets the operator discard but not retry.
    const { apiClient, requests } = controlledApiClient()
    const failed = {
      ...task(taskAId, "/media/task-a.mkv"),
      status: "failed" as const,
      failure: { failure_stage: "publication" as const, failure_code: "output_exists" as const, message: "output exists", retryable: false },
      allowed_actions: ["discard"],
    }
    render(<TaskDetailPane apiClient={apiClient} taskId={taskAId} onClose={() => undefined} onChanged={() => undefined} />)
    await respondTo(requests, taskAId, detail(failed))

    // When: the operator backs out once, then discards.
    fireEvent.click(await screen.findByRole("button", { name: "Discard Task" }))
    expect(screen.queryByRole("button", { name: "Retry" })).not.toBeInTheDocument()
    fireEvent.click(screen.getByRole("button", { name: "Keep Task" }))
    expect(screen.queryByRole("alertdialog")).not.toBeInTheDocument()
    fireEvent.click(screen.getByRole("button", { name: "Discard Task" }))
    fireEvent.click(screen.getByRole("button", { name: "Confirm Discard" }))

    // Then: one discard is sent, and the kept Worker folder is reported.
    const post = await pendingPost(requests, `/api/tasks/${taskAId}/discard`)
    expect(await post.body).toEqual({ version: 1 })
    post.respond({ task_id: taskAId, status: "failed", worker_folder_deleted: false })
    expect(await screen.findByText(/Worker folder was kept/)).toBeInTheDocument()
    expect(requests.filter((request) => request.method === "POST")).toHaveLength(1)
  })

  it.each([
    [{ local_workspace_deleted: true, worker_folder_deleted: true }, "Task discarded. Its temporary files and Worker folder were deleted."],
    [{ worker_folder_deleted: true }, "Task discarded. Its temporary files and Worker folder were deleted."],
    [
      { local_workspace_deleted: true, worker_folder_deleted: false },
      "Task discarded. Its temporary files were deleted; its Worker folder was kept because the Worker could not confirm that the job ended.",
    ],
    [
      { local_workspace_deleted: false, worker_folder_deleted: true },
      "Task discarded. Its Worker folder was deleted, but its temporary files on the Controller could not be deleted; the Controller log has the reason.",
    ],
    [
      { local_workspace_deleted: false, worker_folder_deleted: false },
      "Task discarded. Its temporary files on the Controller could not be deleted (the Controller log has the reason), and its Worker folder was kept because the Worker could not confirm that the job ended.",
    ],
  ])("reports what a discard deleted for %o", async (cleanup, expected) => {
    // Given: a failed task the operator discards.
    const { apiClient, requests } = controlledApiClient()
    render(<TaskDetailPane apiClient={apiClient} taskId={taskAId} onClose={() => undefined} onChanged={() => undefined} />)
    await respondTo(requests, taskAId, detail(discardable(taskAId)))
    fireEvent.click(await screen.findByRole("button", { name: "Discard Task" }))
    fireEvent.click(screen.getByRole("button", { name: "Confirm Discard" }))

    // When: the Controller reports which files it removed.
    const post = await pendingPost(requests, `/api/tasks/${taskAId}/discard`)
    post.respond({ task_id: taskAId, status: "failed", ...cleanup })

    // Then: the message claims only the deletions that happened.
    expect(await screen.findByText(expected)).toBeInTheDocument()
  })
})

function controlledApiClient() {
  const requests: PendingRequest[] = []
  const fetcher: typeof fetch = (input, init) => {
    const request = new Request(input, init)
    return new Promise<Response>((resolve) => {
      requests.push({
        url: new URL(request.url),
        method: request.method,
        body: request.method === "POST" ? request.clone().json() : Promise.resolve(null),
        respond: (body, status = 200) => resolve(Response.json(body, { status })),
      })
    })
  }
  return {
    apiClient: createApiClient({ fetcher, onUnauthorized: () => undefined }),
    requests,
  }
}

async function respondTo(requests: readonly PendingRequest[], taskId: string, body: TaskDetail): Promise<void> {
  const isDetail = (request: PendingRequest) => request.method === "GET" && request.url.pathname === `/api/tasks/${taskId}`
  await waitFor(() => expect(requests.some(isDetail)).toBe(true))
  requests.filter(isDetail).at(-1)?.respond(body)
}

async function pendingPost(requests: readonly PendingRequest[], path: string): Promise<PendingRequest> {
  const isPost = (request: PendingRequest) => request.method === "POST" && request.url.pathname === path
  await waitFor(() => expect(requests.some(isPost)).toBe(true))
  const post = requests.find(isPost)
  if (post === undefined) throw new Error(`no POST to ${path}`)
  return post
}

function detail(taskValue: Task): TaskDetail {
  return { task: taskValue, attempts: [], total: 0, limit: 100, offset: 0 }
}

describe("task detail pane ambiguity", () => {
  it.each([
    ["remote_state_ambiguous", "Remote state is ambiguous. Verify the remote terminal state and task workspace manually; retry remains blocked."],
    ["publication_ambiguous", "Publication is ambiguous. Inspect the final and staging paths before further action; retry remains blocked."],
  ])("shows the recovery steps for a 409 %s and refetches", async (code, expected) => {
    // Given: a failed task the operator retries.
    const { apiClient, requests } = controlledApiClient()
    let changed = 0
    render(<TaskDetailPane apiClient={apiClient} taskId={taskAId} onClose={() => undefined} onChanged={() => { changed += 1 }} />)
    await respondTo(requests, taskAId, detail({ ...discardable(taskAId), allowed_actions: ["retry"] }))
    fireEvent.click(await screen.findByRole("button", { name: "Retry" }))

    // When: the Controller refuses it with the ambiguity code, as a 409.
    const post = await pendingPost(requests, `/api/tasks/${taskAId}/retry`)
    post.respond({ error: { code, message: "ambiguous", retryable: false, field_errors: [] } }, 409)

    // Then: the operator gets that code's recovery steps, and the detail and page are refetched.
    expect(await screen.findByText(expected)).toBeInTheDocument()
    const isDetailRead = (request: PendingRequest) => request.method === "GET" && request.url.pathname === `/api/tasks/${taskAId}`
    await waitFor(() => expect(requests.filter(isDetailRead)).toHaveLength(2))
    expect(changed).toBe(1)
  })
})

function discardable(id: string): Task {
  return {
    ...task(id, "/media/task-a.mkv"),
    status: "failed",
    failure: { failure_stage: "publication", failure_code: "output_exists", message: "output exists", retryable: false },
    allowed_actions: ["discard"],
  }
}

function task(id: string, inputPath: string): Task {
  return {
    id,
    version: 1,
    status: "processing",
    input_path: inputPath,
    output_path: inputPath.replace("/media/", "/output/").replace(".mkv", ".mp4"),
    input_extension: "mkv",
    output_extension: "mp4",
    workflow: "anime-2x",
    priority: 1,
    source: "manual",
    source_reference: null,
    input_size: 1024,
    worker_id: "00000000-0000-4000-8000-000000000033",
    requested_worker_id: null,
    remote_job_id: null,
    progress: {
      percent: 30,
      processed_frames: 300,
      total_frames: 1000,
      frames_per_second: 24,
      eta_seconds: 30,
      bytes_transferred: null,
      bytes_total: null,
    },
    attempt_count: 1,
    failure: null,
    cancel_requested_at: null,
    created_at: "2030-01-01T00:00:00Z",
    updated_at: "2030-01-01T00:01:00Z",
    completed_at: null,
    allowed_actions: ["cancel"],
  }
}
