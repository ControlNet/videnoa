import { act, renderHook, waitFor } from "@testing-library/react"
import { describe, expect, it } from "vitest"

import { appTaskUpdateStore } from "../events/taskUpdates"
import { createApiClient } from "../api/client"
import { parseTaskQuery } from "./query"
import { useTasksData } from "./useTasksData"

const initialTask = {
  id: "550e8400-e29b-41d4-a716-446655440000",
  version: 1,
  status: "processing",
  input_path: "/media/old-query.mkv",
  output_path: "/output/old-query.mp4",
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

const emptyCounts = {
  items: [
    "queued", "reserved", "uploading", "staged", "submitting", "processing", "remote_completed",
    "downloading", "verifying", "publishing", "remote_cleanup", "completed", "failed", "cancelled",
  ].map((status) => ({ status, count: 0 })),
  total: 0,
}

describe("task data requests", () => {
  it("does not retain rows when the current query fails", async () => {
    // Given: a loaded page followed by a different URL query that fails.
    const fetcher: typeof fetch = async (input, init) => {
      const request = new Request(input, init)
      const url = new URL(request.url)
      if (url.pathname === "/api/status-counts") {
        return Response.json(emptyCounts)
      }
      if (url.searchParams.get("search") === "new-query") {
        return Response.json({ error: { code: "unavailable", message: "busy", retryable: true, field_errors: [] } }, { status: 503 })
      }
      return Response.json({ items: [initialTask], total: 1, limit: 50, offset: 0 })
    }
    const apiClient = createApiClient({ fetcher, onUnauthorized: () => undefined })
    const initialQuery = parseTaskQuery(new URLSearchParams())
    const { result, rerender } = renderHook(
      ({ query }) => useTasksData(apiClient, query),
      { initialProps: { query: initialQuery } },
    )
    await waitFor(() => expect(result.current.page?.items[0]?.input_path).toBe("/media/old-query.mkv"))

    // When: the request generation represented by the new query fails.
    rerender({ query: parseTaskQuery(new URLSearchParams("search=new-query")) })
    await waitFor(() => expect(result.current.error).toBe("Controller could not load task history."))

    // Then: the previous query's rows cannot render under the new URL.
    expect(result.current.page).toBeNull()
  })

  it("shows a page that needs a refetch for deltas that arrived while it loaded", async () => {
    // Given: a duration-sorted list whose first GET is still in flight.
    const pageRequests: ((body: unknown) => void)[] = []
    const fetcher: typeof fetch = async (input, init) => {
      const url = new URL(new Request(input, init).url)
      if (url.pathname === "/api/status-counts") return Response.json(emptyCounts)
      return new Promise<Response>((resolve) => {
        pageRequests.push((body) => resolve(Response.json(body)))
      })
    }
    const apiClient = createApiClient({ fetcher, onUnauthorized: () => undefined })
    const { result } = renderHook(() => useTasksData(apiClient, parseTaskQuery(new URLSearchParams("sort=duration"))))
    await waitFor(() => expect(pageRequests).toHaveLength(1))

    // When: progress for a listed task lands before the GET answers.
    act(() => appTaskUpdateStore.publish({ ...initialTask, version: 2, allowed_actions: [] }))
    await act(async () => {
      pageRequests[0]?.({ items: [initialTask], total: 1, limit: 50, offset: 0 })
      await Promise.resolve()
    })

    // Then: the rows show at once and one trailing GET picks up the newer version.
    await waitFor(() => expect(pageRequests).toHaveLength(2))
    expect(result.current.page?.items[0]?.id).toBe(initialTask.id)
  })
})

// Synthetic events model a transition that is outside the active page filter.
it("refreshes global counts for off-filter events and coalesces a burst", async () => {
  let total = 1;
  let countReads = 0;
  let pageReads = 0;
  const fetcher: typeof fetch = async (input, init) => {
    if (new URL(new Request(input, init).url).pathname === "/api/status-counts") {
      countReads += 1;
      return Response.json({ ...emptyCounts, total });
    }
    pageReads += 1;
    return Response.json({ items: [initialTask], total: 1, limit: 50, offset: 0 });
  };
  const apiClient = createApiClient({ fetcher, onUnauthorized: () => undefined });
  const query = parseTaskQuery(new URLSearchParams("status=processing"));
  const { result, unmount } = renderHook(() => useTasksData(apiClient, query));
  await waitFor(() => expect(result.current.counts?.total).toBe(1));
  total = 2;
  act(() => {
    for (let version = 2; version < 102; version++) {
      appTaskUpdateStore.publish({ ...initialTask, id: "550e8400-e29b-41d4-a716-446655440099", version, status: "queued" });
    }
  });
  await waitFor(() => expect(result.current.counts?.total).toBe(2), { timeout: 2500 });
  expect(countReads).toBe(2);
  expect(pageReads).toBe(1);
  unmount();
});

it("finishes a slow counts read before refreshing events received in flight", async () => {
  let finish!: (response: Response) => void;
  let reads = 0;
  const fetcher: typeof fetch = async (input, init) => {
    if (new URL(new Request(input, init).url).pathname === "/api/status-counts") {
      reads += 1;
      if (reads === 1) return new Promise((resolve) => { finish = resolve; });
      return Response.json({ ...emptyCounts, total: 2 });
    }
    return Response.json({ items: [], total: 0, limit: 50, offset: 0 });
  };
  const apiClient = createApiClient({ fetcher, onUnauthorized: () => undefined });
  const query = parseTaskQuery(new URLSearchParams("status=processing"));
  const { result, unmount } = renderHook(() => useTasksData(apiClient, query));
  await waitFor(() => expect(reads).toBe(1));
  act(() => appTaskUpdateStore.publish({ ...initialTask, status: "queued" }));
  await act(async () => { await new Promise((resolve) => setTimeout(resolve, 1100)); });
  expect(reads).toBe(1);
  await act(async () => finish(Response.json({ ...emptyCounts, total: 1 })));
  await waitFor(() => expect(result.current.counts?.total).toBe(1));
  await waitFor(() => expect(result.current.counts?.total).toBe(2), { timeout: 2500 });
  expect(reads).toBe(2);
  unmount();
});

it("applies every task update that arrives in one batch", async () => {
  // Given: a page with two tasks at version 1.
  const otherTask = { ...initialTask, id: "550e8400-e29b-41d4-a716-446655440077", input_path: "/media/other.mkv" }
  let pageReads = 0
  const fetcher: typeof fetch = async (input, init) => {
    const url = new URL(new Request(input, init).url)
    if (url.pathname === "/api/status-counts") return Response.json(emptyCounts)
    pageReads += 1
    return Response.json({ items: [initialTask, otherTask], total: 2, limit: 50, offset: 0 })
  }
  const apiClient = createApiClient({ fetcher, onUnauthorized: () => undefined })
  const { result } = renderHook(() => useTasksData(apiClient, parseTaskQuery(new URLSearchParams())))
  await waitFor(() => expect(result.current.page?.items).toHaveLength(2))
  const readsBefore = pageReads

  // When: both tasks change before the hook re-renders.
  act(() => {
    appTaskUpdateStore.publish({ ...initialTask, version: 2, progress: { ...initialTask.progress, percent: 40 } })
    appTaskUpdateStore.publish({ ...otherTask, version: 2, progress: { ...otherTask.progress, percent: 50 } })
  })

  // Then: both rows show their new version, without a refetch.
  await waitFor(() => expect(result.current.page?.items.map((task) => task.version)).toEqual([2, 2]))
  expect(result.current.page?.items.map((task) => task.progress?.percent)).toEqual([40, 50])
  expect(pageReads).toBe(readsBefore)
})

it("reconciles an off-filter status transition that arrives while a filtered page read is in flight", async () => {
  // Given: a processing-filtered page read in flight that captured the task before completion.
  let finishFirstPageRead!: (response: Response) => void
  let pageReads = 0
  const fetcher: typeof fetch = async (input, init) => {
    const url = new URL(new Request(input, init).url)
    if (url.pathname === "/api/status-counts") {
      return Response.json(emptyCounts)
    }
    pageReads += 1
    if (pageReads === 1) {
      return new Promise((resolve) => {
        finishFirstPageRead = resolve
      })
    }
    return Response.json({ items: [], total: 0, limit: 50, offset: 0 })
  }
  const apiClient = createApiClient({ fetcher, onUnauthorized: () => undefined })
  const query = parseTaskQuery(new URLSearchParams("status=processing"))
  const { result, unmount } = renderHook(() => useTasksData(apiClient, query))
  await waitFor(() => expect(pageReads).toBe(1))

  // When: an SSE update marks the task completed while the first GET is still pending,
  // and the stale first GET subsequently resolves with the old processing row.
  act(() => {
    appTaskUpdateStore.publish({
      ...initialTask,
      version: 2,
      status: "completed",
      completed_at: "2030-01-01T00:02:00Z",
    })
  })
  await act(async () => {
    finishFirstPageRead(Response.json({ items: [initialTask], total: 1, limit: 50, offset: 0 }))
  })

  // Then: the hook coalesces a single refresh and never leaves the completed task stuck as processing.
  await waitFor(() => expect(result.current.loading || result.current.refreshing).toBe(false))
  expect(pageReads).toBe(2)
  expect(result.current.page?.items).toEqual([])
  unmount()
})

it("merges an in-filter progress update received during an in-flight page read without refetching", async () => {
  let finishPageRead!: (response: Response) => void
  let pageReads = 0
  const fetcher: typeof fetch = async (input, init) => {
    const url = new URL(new Request(input, init).url)
    if (url.pathname === "/api/status-counts") {
      return Response.json(emptyCounts)
    }
    pageReads += 1
    return new Promise((resolve) => {
      finishPageRead = resolve
    })
  }
  const apiClient = createApiClient({ fetcher, onUnauthorized: () => undefined })
  const query = parseTaskQuery(new URLSearchParams("status=processing"))
  const { result, unmount } = renderHook(() => useTasksData(apiClient, query))
  await waitFor(() => expect(pageReads).toBe(1))

  act(() => {
    appTaskUpdateStore.publish({
      ...initialTask,
      version: 2,
      progress: { ...initialTask.progress, percent: 75 },
    })
  })
  await act(async () => {
    finishPageRead(Response.json({ items: [initialTask], total: 1, limit: 50, offset: 0 }))
  })

  await waitFor(() => expect(result.current.loading).toBe(false))
  expect(pageReads).toBe(1)
  expect(result.current.page?.items[0]?.version).toBe(2)
  expect(result.current.page?.items[0]?.status).toBe("processing")
  expect(result.current.page?.items[0]?.progress?.percent).toBe(75)
  unmount()
})

it("refetches a later page when an off-page task leaves the filter", async () => {
  // Given: page 2 of a queued filter with 51 matches; only one row is on this page.
  const page2Task = { ...initialTask, status: "queued", worker_id: null, progress: null }
  let pageReads = 0
  const fetcher: typeof fetch = async (input, init) => {
    const url = new URL(new Request(input, init).url)
    if (url.pathname === "/api/status-counts") return Response.json(emptyCounts)
    pageReads += 1
    return pageReads === 1
      ? Response.json({ items: [page2Task], total: 51, limit: 50, offset: 50 })
      : Response.json({ items: [], total: 50, limit: 50, offset: 50 })
  }
  const apiClient = createApiClient({ fetcher, onUnauthorized: () => undefined })
  const query = parseTaskQuery(new URLSearchParams("status=queued&offset=50"))
  const { result, unmount } = renderHook(() => useTasksData(apiClient, query))
  await waitFor(() => expect(result.current.page?.total).toBe(51))
  await waitFor(() => expect(result.current.loading || result.current.refreshing).toBe(false))

  // When: a task from page 1 starts processing and so leaves the queued filter.
  act(() => {
    appTaskUpdateStore.publish({ ...initialTask, id: "550e8400-e29b-41d4-a716-446655440088", version: 2, status: "processing" })
  })

  // Then: one refetch picks up the smaller total.
  await waitFor(() => expect(result.current.page?.total).toBe(50))
  expect(pageReads).toBe(2)
  unmount()
})
