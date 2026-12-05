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
