import { act, renderHook, waitFor } from "@testing-library/react"
import { describe, expect, it } from "vitest"

import { createApiClient } from "../api/client"
import { useSettingsData } from "./useSettingsData"

const testOnlySettings = {
  version: 3,
  paths: { data_root: "/synthetic/data", cache_root: "/synthetic/cache" },
  restart_required: false,
  server: { host: "127.0.0.1", port: 3001 },
  secure_cookie: true,
  session_absolute_seconds: 86_400,
  session_idle_seconds: 3_600,
  scheduler: { paused: false, default_compute_slots: 2, prefetch_per_worker: 1, max_concurrent_uploads: 2, max_concurrent_downloads: 3 },
  timeouts: { health_seconds: 15, poll_seconds: 5, transfer_seconds: 300 },
  retry: { initial_seconds: 2, maximum_seconds: 30, max_attempts: 4 },
  iroh: { relay_urls: [], use_public_relays: false, restart_required: false },
} as const

describe("settings data requests", () => {
  it("submits the displayed version and refetches after a stale pause", async () => {
    // Given: loaded settings whose pause mutation conflicts.
    const requests: Request[] = []
    const fetcher: typeof fetch = async (input, init) => {
      const request = new Request(input, init)
      requests.push(request)
      if (request.method === "POST") {
        return Response.json({ error: { code: "conflict", message: "settings changed since they were read", retryable: false, field_errors: [] } }, { status: 409 })
      }
      if (new URL(request.url).pathname === "/api/readiness") return Response.json({ status: "ready", checks: [] })
      return Response.json(testOnlySettings)
    }
    const apiClient = createApiClient({ fetcher, onUnauthorized: () => undefined })
    const { result } = renderHook(() => useSettingsData(apiClient))
    await waitFor(() => expect(result.current.settings?.version).toBe(3))

    // When: the operator pauses scheduling.
    await act(async () => result.current.setPaused(true))

    // Then: the version is submitted and authoritative settings refresh.
    await waitFor(() => expect(requests.filter((request) => request.method === "GET")).toHaveLength(2))
    expect(await requests.find((request) => request.method === "POST")?.json()).toEqual({ version: 3 })
    expect(result.current.actionError?.code).toBe("conflict")
  })

  it("refetches authoritative settings when a committed projection needs repair", async () => {
    // Given: a save commits version four but reports a retryable projection failure.
    const requests: Request[] = []
    let settingsCommitted = false
    const fetcher: typeof fetch = async (input, init) => {
      const request = new Request(input, init)
      requests.push(request)
      if (request.method === "PUT") {
        settingsCommitted = true
        return Response.json({
          error: {
            code: "unavailable",
            message: "settings committed and applied; configuration projection repair is pending",
            retryable: true,
            field_errors: [],
          },
        }, { status: 503 })
      }
      if (new URL(request.url).pathname === "/api/readiness") return Response.json({ status: "ready", checks: [] })
      return Response.json(settingsCommitted
        ? { ...testOnlySettings, version: 4, server: { ...testOnlySettings.server, port: 4555 } }
        : testOnlySettings)
    }
    const apiClient = createApiClient({ fetcher, onUnauthorized: () => undefined })
    const { result } = renderHook(() => useSettingsData(apiClient))
    await waitFor(() => expect(result.current.settings?.version).toBe(3))

    // When: the operator saves the new listener address.
    await act(async () => result.current.save({
      version: 3,
      paths: testOnlySettings.paths,
      server: { host: "127.0.0.1", port: 4555 },
      auth: { secure_cookie: true, session_absolute_seconds: 86_400, session_idle_seconds: 3_600 },
      scheduler: testOnlySettings.scheduler,
      timeouts: testOnlySettings.timeouts,
      retry: testOnlySettings.retry,
    }))

    // Then: the committed version replaces the stale form while the degradation remains visible.
    await waitFor(() => expect(result.current.settings?.version).toBe(4))
    expect(result.current.settings?.server.port).toBe(4555)
    expect(result.current.actionError?.code).toBe("unavailable")
    expect(result.current.actionError?.retryable).toBe(true)
    expect(requests.filter((request) => request.method === "GET")).toHaveLength(2)
  })

  it("does not let an older read overwrite the settings a save returned", async () => {
    // Given: loaded settings and a second read that is still in flight.
    const pendingReads: ((body: unknown) => void)[] = []
    let reads = 0
    const fetcher: typeof fetch = async (input, init) => {
      const request = new Request(input, init)
      if (request.method === "PUT") return Response.json({ ...testOnlySettings, version: 4 })
      reads += 1
      if (reads === 1) return Response.json(testOnlySettings)
      return new Promise<Response>((resolve) => {
        pendingReads.push((body) => resolve(Response.json(body)))
      })
    }
    const apiClient = createApiClient({ fetcher, onUnauthorized: () => undefined })
    const { result } = renderHook(() => useSettingsData(apiClient))
    await waitFor(() => expect(result.current.settings?.version).toBe(3))
    act(() => result.current.retry())
    await waitFor(() => expect(pendingReads).toHaveLength(1))

    // When: a save commits version four, then the older read answers with version three.
    await act(async () => result.current.save({
      version: 3,
      paths: testOnlySettings.paths,
      server: testOnlySettings.server,
      auth: { secure_cookie: true, session_absolute_seconds: 86_400, session_idle_seconds: 3_600 },
      scheduler: testOnlySettings.scheduler,
      timeouts: testOnlySettings.timeouts,
      retry: testOnlySettings.retry,
    }))
    await act(async () => {
      pendingReads[0]?.(testOnlySettings)
      await Promise.resolve()
    })

    // Then: the saved version stays, so the next save does not answer 409.
    await waitFor(() => expect(result.current.loading).toBe(false))
    expect(result.current.settings?.version).toBe(4)
  })

  it("accepts a lower version from a restarted Controller", async () => {
    // Given: loaded settings at version 3.
    let remote: unknown = testOnlySettings
    const fetcher: typeof fetch = async () => Response.json(remote)
    const apiClient = createApiClient({ fetcher, onUnauthorized: () => undefined })
    const { result } = renderHook(() => useSettingsData(apiClient))
    await waitFor(() => expect(result.current.settings?.version).toBe(3))

    // When: the Controller restarts and its next read reports version 0.
    remote = { ...testOnlySettings, version: 0, timeouts: { ...testOnlySettings.timeouts, health_seconds: 20 } }
    act(() => result.current.retry())

    // Then: the newer read wins although its version is lower.
    await waitFor(() => expect(result.current.settings?.version).toBe(0))
    expect(result.current.settings?.timeouts.health_seconds).toBe(20)
  })

  it("reads again when a read that started after a save answered first", async () => {
    // Given: a save in flight, then a read that starts after it.
    let finishPut!: (response: Response) => void
    let reads = 0
    const fetcher: typeof fetch = async (input, init) => {
      if (new Request(input, init).method === "PUT") return new Promise<Response>((resolve) => { finishPut = resolve })
      reads += 1
      return Response.json(reads === 3 ? { ...testOnlySettings, version: 4 } : testOnlySettings)
    }
    const apiClient = createApiClient({ fetcher, onUnauthorized: () => undefined })
    const { result } = renderHook(() => useSettingsData(apiClient))
    await waitFor(() => expect(result.current.settings?.version).toBe(3))
    let saved!: Promise<unknown>
    act(() => {
      saved = result.current.save({
        version: 3,
        paths: testOnlySettings.paths,
        server: testOnlySettings.server,
        auth: { secure_cookie: true, session_absolute_seconds: 86_400, session_idle_seconds: 3_600 },
        scheduler: testOnlySettings.scheduler,
        timeouts: testOnlySettings.timeouts,
        retry: testOnlySettings.retry,
      })
    })
    act(() => result.current.retry())
    await waitFor(() => expect(reads).toBe(2))
    await waitFor(() => expect(result.current.loading).toBe(false))

    // When: the save answers after that read, which may have missed its commit.
    await act(async () => {
      finishPut(Response.json({ ...testOnlySettings, version: 4 }))
      await saved
    })

    // Then: the hook reads once more and settles on the committed settings.
    await waitFor(() => expect(reads).toBe(3))
    await waitFor(() => expect(result.current.settings?.version).toBe(4))
  })
})
