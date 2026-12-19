import { act, fireEvent, render, screen } from "@testing-library/react"
import { MemoryRouter } from "react-router"
import { afterEach, describe, expect, it, vi } from "vitest"

import { createApiClient } from "../api/client"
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
