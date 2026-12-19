import { act, fireEvent, render, screen, waitFor } from "@testing-library/react"
import { MemoryRouter } from "react-router"
import { afterEach, describe, expect, it, vi } from "vitest"

import { createApiClient } from "../api/client"
import { appTaskUpdateStore } from "../events/taskUpdates"
import { TasksPage } from "./TasksPage"

const emptyCounts = {
  items: [
    "queued", "reserved", "uploading", "staged", "submitting", "processing", "remote_completed",
    "downloading", "verifying", "publishing", "remote_cleanup", "completed", "failed", "cancelled",
  ].map((status) => ({ status, count: 0 })),
  total: 0,
}

function renderPage() {
  const fetcher: typeof fetch = async (input, init) => {
    const url = new URL(new Request(input, init).url)
    if (url.pathname === "/api/status-counts") return Response.json(emptyCounts)
    if (url.pathname === "/api/workers") return Response.json({ items: [], total: 0 })
    return Response.json({ items: [], total: 0, limit: 50, offset: 0 })
  }
  const apiClient = createApiClient({ fetcher, onUnauthorized: () => undefined })
  return render(
    <MemoryRouter initialEntries={["/tasks"]}>
      <TasksPage apiClient={apiClient} />
    </MemoryRouter>,
  )
}

const processingTask = {
  id: "550e8400-e29b-41d4-a716-446655440000",
  version: 1,
  status: "processing",
  input_path: "/media/episode.mkv",
  output_path: "/output/episode.mp4",
  input_extension: "mkv",
  output_extension: "mp4",
  workflow: "anime-2x",
  priority: 1,
  source: "manual",
  source_reference: null,
  input_size: 1024,
  worker_id: "550e8400-e29b-41d4-a716-446655440001",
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
  allowed_actions: [] as string[],
} as const

afterEach(() => {
  vi.useRealTimers()
  vi.unstubAllGlobals()
  window.localStorage.clear()
})

describe("task search", () => {
  it("keeps a keystroke typed right after the debounce commits", async () => {
    vi.useFakeTimers()
    vi.stubGlobal("ResizeObserver", class {
      observe() {}
      unobserve() {}
      disconnect() {}
    })
    renderPage()
    const input = screen.getByLabelText("Search task paths")

    // The debounce commits "foo" to the query.
    fireEvent.change(input, { target: { value: "foo" } })
    await act(async () => {
      await vi.advanceTimersByTimeAsync(300)
    })

    // The next keystroke lands before any zero-delay timer runs.
    fireEvent.change(input, { target: { value: "foob" } })
    await act(async () => {
      await vi.runOnlyPendingTimersAsync()
    })

    expect(input).toHaveValue("foob")
  })
})

describe("task view storage", () => {
  it("renders with in-memory defaults when the browser blocks localStorage", async () => {
    vi.stubGlobal("ResizeObserver", class {
      observe() {}
      unobserve() {}
      disconnect() {}
    })
    const descriptor = Object.getOwnPropertyDescriptor(window, "localStorage")
    Object.defineProperty(window, "localStorage", {
      configurable: true,
      get() {
        throw new DOMException("blocked", "SecurityError")
      },
    })
    try {
      renderPage()
      expect(await screen.findByRole("heading", { name: "Tasks" })).toBeInTheDocument()
      // Changing the view still works; persisting it is silently skipped.
      fireEvent.change(screen.getByLabelText("Search task paths"), { target: { value: "clip" } })
      expect(screen.getByLabelText("Search task paths")).toHaveValue("clip")
    } finally {
      if (descriptor !== undefined) Object.defineProperty(window, "localStorage", descriptor)
    }
  })
})

describe("task pagination", () => {
  it("keeps Previous and Next enabled while progress refreshes a duration-sorted page", async () => {
    vi.stubGlobal("ResizeObserver", class {
      observe() {}
      unobserve() {}
      disconnect() {}
    })
    // Given: page 2 of a duration-sorted list; every read after the first stays in flight.
    let pageReads = 0
    const fetcher: typeof fetch = async (input, init) => {
      const url = new URL(new Request(input, init).url)
      if (url.pathname === "/api/status-counts") return Response.json(emptyCounts)
      if (url.pathname === "/api/workers") return Response.json({ items: [], total: 0 })
      pageReads += 1
      if (pageReads > 1) return new Promise<Response>(() => undefined)
      return Response.json({ items: [processingTask], total: 120, limit: 50, offset: 50 })
    }
    const apiClient = createApiClient({ fetcher, onUnauthorized: () => undefined })
    render(
      <MemoryRouter initialEntries={["/tasks?sort=duration&offset=50"]}>
        <TasksPage apiClient={apiClient} />
      </MemoryRouter>,
    )
    await waitFor(() => expect(screen.getByRole("button", { name: "Next" })).toBeEnabled())

    // When: progress arrives, which a duration sort can only reconcile by refetching.
    act(() => appTaskUpdateStore.publish({ ...processingTask, version: 2 }))
    await waitFor(() => expect(pageReads).toBe(2))

    // Then: the shown page stays navigable while the background read runs.
    expect(screen.getByRole("button", { name: "Previous" })).toBeEnabled()
    expect(screen.getByRole("button", { name: "Next" })).toBeEnabled()
  })
})
