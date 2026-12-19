import { act, renderHook, waitFor } from "@testing-library/react"
import { afterEach, describe, expect, it, vi } from "vitest"

import { setupRequestSchema } from "../api/schemas"
import { useSessionController } from "./useSessionController"

const setupRaceNotice = "Controller setup was completed elsewhere. Sign in with the administrator password."

function response(body: unknown, status = 200): Response {
  return new Response(JSON.stringify(body), {
    status,
    headers: { "content-type": "application/json" },
  })
}

describe("setup race recovery", () => {
  afterEach(() => vi.unstubAllGlobals())

  it("returns an unauthenticated result when another client completes setup first", async () => {
    // Given: setup is initially available, then another synthetic test-only client wins the race.
    let setupChecks = 0
    vi.stubGlobal("fetch", vi.fn<typeof fetch>((input, init) => {
      const request = new Request(input, init)
      const path = new URL(request.url).pathname
      if (path === "/api/auth/setup" && request.method === "GET") {
        setupChecks += 1
        return Promise.resolve(response({ initialized: setupChecks > 1 }))
      }
      if (path === "/api/auth/setup" && request.method === "POST") {
        return Promise.resolve(response({ error: "conflict" }, 409))
      }
      if (path === "/api/auth/session") {
        return Promise.resolve(response({ error: "unauthorized" }, 401))
      }
      return Promise.resolve(response({ error: "internal" }, 500))
    }))
    const { result } = renderHook(() => useSessionController())
    await waitFor(() => expect(result.current.state.kind).toBe("setup_required"))

    // When: this client submits after setup completed elsewhere.
    const setupResult = await act(() => result.current.setup(setupRequestSchema.parse(Object.fromEntries([
      ["password", "synthetic-passphrase"],
      ["password_confirmation", "synthetic-passphrase"],
    ]))))

    // Then: the callback and controller state both report login-required recovery, not setup success.
    expect(setupResult).toEqual({ ok: false, message: setupRaceNotice })
    expect(result.current.state).toEqual({ kind: "unauthenticated", notice: setupRaceNotice })
  })
})

describe("unexpected failures", () => {
  afterEach(() => vi.unstubAllGlobals())

  it("ends startup with a bootstrap error instead of checking forever", async () => {
    // Given: the request layer fails with an error the API client does not classify.
    vi.stubGlobal("fetch", vi.fn<typeof fetch>(() => Promise.reject(new Error("synthetic failure"))))

    // When: the controller checks the bootstrap state.
    const { result } = renderHook(() => useSessionController())

    // Then: the operator gets an error screen rather than an endless check.
    await waitFor(() => expect(result.current.state.kind).toBe("bootstrap_error"))
  })

  it("reports a failed sign-in instead of rejecting", async () => {
    // Given: setup is done and the session check answers, but sign-in fails unexpectedly.
    vi.stubGlobal("fetch", vi.fn<typeof fetch>((input, init) => {
      const request = new Request(input, init)
      const path = new URL(request.url).pathname
      if (path === "/api/auth/setup") return Promise.resolve(response({ initialized: true }))
      if (path === "/api/auth/session") return Promise.resolve(response({ error: "unauthorized" }, 401))
      return Promise.reject(new Error("synthetic failure"))
    }))
    const { result } = renderHook(() => useSessionController())
    await waitFor(() => expect(result.current.state.kind).toBe("unauthenticated"))

    // When: the operator signs in.
    const loginResult = await act(() => result.current.login("synthetic-passphrase"))

    // Then: the page gets a result it can show, so its submit button is released.
    expect(loginResult).toMatchObject({ ok: false, kind: "recovery" })
  })
})

describe("session boundaries", () => {
  afterEach(() => vi.unstubAllGlobals())

  const sessionA = {
    id: "550e8400-e29b-41d4-a716-446655440000",
    authenticated: true,
    method: "session",
    expires_at: "2030-01-01T00:00:00Z",
    idle_expires_at: "2030-01-01T00:00:00Z",
  }
  const sessionB = { ...sessionA, id: "550e8400-e29b-41d4-a716-446655440001" }

  // A Controller whose `/api/settings` answers stay pending until the test releases them.
  function controllerWithPendingSettings() {
    const sent: { readonly method: string; readonly path: string; readonly proof: string | null }[] = []
    const pending: ((response: Response) => void)[] = []
    vi.stubGlobal("fetch", vi.fn<typeof fetch>((input, init) => {
      const request = new Request(input, init)
      const path = new URL(request.url).pathname
      sent.push({ method: request.method, path, proof: request.headers.get("x-csrf-token") })
      const json = (body: unknown, proof: string) => Promise.resolve(new Response(JSON.stringify(body), { headers: { "content-type": "application/json", "x-csrf-token": proof } }))
      if (path === "/api/auth/setup") return Promise.resolve(response({ initialized: true }))
      if (path === "/api/auth/session") return json(sessionA, "proof-a")
      if (path === "/api/auth/logout") return Promise.resolve(response({ logged_out: true }))
      if (path === "/api/auth/login") return json({ session: sessionB }, "proof-b")
      return new Promise<Response>((resolve) => { pending.push(resolve) })
    }))
    return { sent, pending }
  }

  async function signOutAndIn(result: { readonly current: ReturnType<typeof useSessionController> }): Promise<void> {
    await act(async () => { await result.current.logout() })
    expect(result.current.state.kind).toBe("unauthenticated")
    await act(async () => { await result.current.login("synthetic-passphrase") })
    expect(result.current.state).toMatchObject({ kind: "authenticated", session: { id: sessionB.id } })
  }

  it("keeps a new session signed in when a request of the old one answers 401 late", async () => {
    // Given: session A with a read still in flight.
    const { pending } = controllerWithPendingSettings()
    const { result } = renderHook(() => useSessionController())
    await waitFor(() => expect(result.current.state.kind).toBe("authenticated"))
    const oldRead = result.current.apiClient.request("api/settings", { schema: setupRequestSchema })
    await waitFor(() => expect(pending).toHaveLength(1))

    // When: the operator signs out and in again, then the old read answers 401.
    await signOutAndIn(result)
    await act(async () => {
      pending[0]?.(response({ error: "unauthorized" }, 401))
      await expect(oldRead).rejects.toMatchObject({ code: "unauthorized" })
    })

    // Then: session B stays signed in with its proof.
    expect(result.current.state).toMatchObject({ kind: "authenticated", session: { id: sessionB.id } })
    expect(result.current.apiClient.csrfProof()).toBe("proof-b")
  })

  it("does not replay an old session's mutation under a new session", async () => {
    // Given: session A with a mutation still in flight.
    const { sent, pending } = controllerWithPendingSettings()
    const { result } = renderHook(() => useSessionController())
    await waitFor(() => expect(result.current.state.kind).toBe("authenticated"))
    const oldMutation = result.current.apiClient.request("api/settings", { method: "PUT", json: {}, schema: setupRequestSchema })
    await waitFor(() => expect(pending).toHaveLength(1))

    // When: the operator signs out and in again, then the mutation is rejected for its stale proof.
    await signOutAndIn(result)
    await act(async () => {
      pending[0]?.(response({ error: { code: "forbidden", message: "request proof is invalid", retryable: false, field_errors: [] } }, 403))
      await expect(oldMutation).rejects.toMatchObject({ code: "forbidden" })
    })

    // Then: it was sent once, with session A's proof, and never again with session B's.
    expect(sent.filter((entry) => entry.path === "/api/settings")).toEqual([{ method: "PUT", path: "/api/settings", proof: "proof-a" }])
  })
})
