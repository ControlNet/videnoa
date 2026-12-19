import { describe, expect, it, vi } from "vitest"

import { ApiClientError, type ApiErrorCode, createApiClient } from "./client"
import { apiErrorSchema, sessionSchema } from "./schemas"

const session = {
  id: "550e8400-e29b-41d4-a716-446655440000",
  authenticated: true,
  method: "session",
  expires_at: "2030-01-01T00:00:00Z",
  idle_expires_at: "2030-01-01T00:00:00Z",
} as const

describe("same-origin API client", () => {
  it("preserves the fetch receiver required by browser-native fetch", async () => {
    // Given: a fetch implementation with the browser-native receiver contract.
    const fetcher: typeof fetch = function (this: unknown): Promise<Response> {
      if (this !== globalThis) return Promise.reject(new TypeError("invalid fetch receiver"))
      return Promise.resolve(new Response(JSON.stringify(session), { headers: { "content-type": "application/json" } }))
    }
    const client = createApiClient({ fetcher, onUnauthorized: vi.fn() })

    // When: Ky delegates the session request to the injected fetch implementation.
    const result = await client.request("api/auth/session", { schema: sessionSchema })

    // Then: the typed session crosses the boundary without a receiver failure.
    expect(result).toEqual(session)
  })

  it("parses a successful response and captures rotated CSRF proof", async () => {
    // Given: a valid same-origin session response with a rotated proof.
    const fetcher = vi.fn<typeof fetch>().mockResolvedValue(
      new Response(JSON.stringify(session), {
        headers: { "content-type": "application/json", "x-csrf-token": "rotated-proof" },
      }),
    )
    const client = createApiClient({ fetcher, onUnauthorized: vi.fn() })

    // When: the session boundary is requested.
    const result = await client.request("api/auth/session", { schema: sessionSchema })

    // Then: the typed value is returned and the proof stays in client memory.
    expect(result).toEqual(session)
    expect(client.csrfProof()).toBe("rotated-proof")
    expect(fetcher).toHaveBeenCalledWith(expect.objectContaining({ credentials: "same-origin", url: "http://localhost:3000/api/auth/session" }))
  })

  it("attaches CSRF only to same-origin cookie mutations", async () => {
    // Given: a client that received a CSRF proof.
    const requests: Request[] = []
    const fetcher = vi.fn<typeof fetch>().mockImplementation(async (request) => {
      requests.push(request instanceof Request ? request : new Request(request))
      return new Response(JSON.stringify(session), {
        headers: { "content-type": "application/json", "x-csrf-token": "proof" },
      })
    })
    const client = createApiClient({ fetcher, onUnauthorized: vi.fn() })
    await client.request("api/auth/session", { schema: sessionSchema })

    // When: a cookie-authenticated mutation is sent.
    await client.request("api/settings", { method: "PUT", json: {}, schema: sessionSchema })

    // Then: only the mutation carries the in-memory proof and same-origin credentials.
    expect(requests[0]?.headers.has("x-csrf-token")).toBe(false)
    expect(requests[1]?.headers.get("x-csrf-token")).toBe("proof")
    expect(requests[1]?.credentials).toBe("same-origin")
  })

  it("attaches explicit request headers without persisting them", async () => {
    // Given: a successful task mutation and one request-scoped idempotency key.
    const requests: Request[] = []
    const fetcher = vi.fn<typeof fetch>().mockImplementation(async (request) => {
      requests.push(request instanceof Request ? request : new Request(request))
      return new Response(JSON.stringify(session), { headers: { "content-type": "application/json" } })
    })
    const client = createApiClient({ fetcher, onUnauthorized: vi.fn() })

    // When: the caller supplies the task-ingress header for one request.
    await client.request("api/tasks", {
      method: "POST",
      json: {},
      headers: { "Idempotency-Key": "550e8400-e29b-41d4-a716-446655440001" },
      schema: sessionSchema,
    })

    // Then: the key reaches only the emitted request.
    expect(requests[0]?.headers.get("idempotency-key")).toBe("550e8400-e29b-41d4-a716-446655440001")
    expect(client.csrfProof()).toBeNull()
  })

  it.each([
    [
      "malformed success",
      new Response("not-json", { status: 200, headers: { "content-type": "application/json" } }),
      "malformed_response",
      "Controller returned an invalid response.",
    ],
    [
      "flat auth",
      new Response(JSON.stringify({ error: "forbidden" }), { status: 403, headers: { "content-type": "application/json" } }),
      "forbidden",
      "Controller rejected the request.",
    ],
    [
      "nested operation",
      new Response(JSON.stringify({ error: { code: "unavailable", message: "remote worker is unavailable", retryable: true, field_errors: [] } }), {
        status: 503,
        headers: { "content-type": "application/json" },
      }),
      "unavailable",
      "remote worker is unavailable",
    ],
    [
      "malformed operation",
      new Response(JSON.stringify({ error: { code: "unavailable" } }), { status: 503, headers: { "content-type": "application/json" } }),
      "malformed_response",
      "Controller returned an invalid response.",
    ],
  ])("returns a recoverable %s error", async (_name, response, code, message) => {
    // Given: an invalid API response.
    const client = createApiClient({ fetcher: vi.fn<typeof fetch>().mockResolvedValue(response), onUnauthorized: vi.fn() })

    // When/Then: the boundary rejects it with a typed recoverable error.
    await expect(client.request("api/auth/session", { schema: sessionSchema })).rejects.toMatchObject({ code, message })
  })

  it("classifies network failure without leaking the low-level message or raw code", async () => {
    // Given: a failed network request.
    const client = createApiClient({
      fetcher: vi.fn<typeof fetch>().mockRejectedValue(new TypeError("secret upstream detail")),
      onUnauthorized: vi.fn(),
    })

    // When/Then: the UI receives the stable network classification with a readable message.
    await expect(client.request("api/auth/session", { schema: sessionSchema })).rejects.toMatchObject({
      code: "network_failure",
      message: "Controller could not be reached.",
    })
  })

  it.each([
    ["TypeError", new TypeError("body stream truncated")],
    ["DOMException", new DOMException("The operation was aborted.", "AbortError")],
  ])("classifies a %s from response.json() as a network failure", async (_name, bodyError) => {
    // Given: a response whose headers arrived but whose JSON body read fails.
    const response = new Response(null, { status: 200, headers: { "content-type": "application/json" } })
    vi.spyOn(response, "json").mockRejectedValue(bodyError)
    const client = createApiClient({
      fetcher: vi.fn<typeof fetch>().mockResolvedValue(response),
      onUnauthorized: vi.fn(),
    })

    // When/Then: the body read failure maps to ApiClientError("network_failure", null).
    await expect(client.request("api/auth/session", { schema: sessionSchema })).rejects.toMatchObject({
      name: "ApiClientError",
      code: "network_failure",
      status: null,
    })
  })

  it("maps every ApiErrorCode to a human-readable default message", () => {
    const codes: readonly ApiErrorCode[] = [
      "network_failure",
      "malformed_response",
      "http_error",
      "unauthorized",
      "forbidden",
      "invalid_request",
      "not_found",
      "conflict",
      "rate_limited",
      "remote_state_ambiguous",
      "publication_ambiguous",
      "unavailable",
      "internal",
      "internal_error",
    ]

    for (const code of codes) {
      const error = new ApiClientError(code)
      expect(error.message).not.toBe(code)
      expect(error.message).not.toContain("_")
      expect(error.message.endsWith(".")).toBe(true)
    }
  })

  it("classifies a stalled request that hits the client timeout as a network failure", async () => {
    // Given: a connection that never answers.
    vi.useFakeTimers()
    try {
      const client = createApiClient({ fetcher: vi.fn<typeof fetch>().mockReturnValue(new Promise<Response>(() => {})), onUnauthorized: vi.fn() })

      // When: the client timeout elapses.
      const pending = client.request("api/tasks", { method: "POST", json: {}, schema: sessionSchema })
      const outcome = expect(pending).rejects.toEqual(expect.objectContaining({ code: "network_failure" }))
      await vi.advanceTimersByTimeAsync(15_001)

      // Then: callers get the same typed classification as any other lost request.
      await outcome
    } finally {
      vi.useRealTimers()
    }
  })

  it.each(["required", "invalid_value", "unknown_value", "out_of_range", "conflict"] as const)("accepts the Rust %s field error code", (code) => {
    // Given: one exact Rust field error variant.
    const response = { error: { code: "invalid_request", message: "request validation failed", retryable: false, field_errors: [{ field: "output_path", code, message: "invalid" }] } }

    // When: the nested operation error crosses the boundary.
    const parsed = apiErrorSchema.safeParse(response)

    // Then: every closed enum variant is accepted.
    expect(parsed.success).toBe(true)
  })

  it("reads a rate-limited operation error", () => {
    // Given: the Controller's 429 for an operations route.
    const response = { error: { code: "rate_limited", message: "too many requests", retryable: true, field_errors: [] } }

    // When: the nested operation error crosses the boundary.
    const parsed = apiErrorSchema.safeParse(response)

    // Then: the UI gets the typed code instead of a parse failure.
    expect(parsed.success && parsed.data.code).toBe("rate_limited")
  })

  it("rejects a field error code outside the Rust enum", () => {
    // Given: a plausible but unsupported field error code.
    const response = { error: { code: "invalid_request", message: "request validation failed", retryable: false, field_errors: [{ field: "output_path", code: "outside_root", message: "invalid" }] } }

    // When: the nested operation error crosses the boundary.
    const parsed = apiErrorSchema.safeParse(response)

    // Then: the strict boundary rejects the invented variant.
    expect(parsed.success).toBe(false)
  })

  describe("CSRF proof rotated by another tab", () => {
    const proofRejected = () =>
      new Response(JSON.stringify({ error: { code: "forbidden", message: "request proof is invalid", retryable: false, field_errors: [] } }), {
        status: 403,
        headers: { "content-type": "application/json" },
      })
    const sessionWithProof = (proof: string) =>
      new Response(JSON.stringify(session), { headers: { "content-type": "application/json", "x-csrf-token": proof } })
    const ok = () => new Response(JSON.stringify(session), { headers: { "content-type": "application/json" } })

    type Sent = { readonly method: string; readonly path: string; readonly proof: string | null }
    function recorder(route: (sent: Sent, index: number) => Promise<Response> | Response) {
      const sent: Sent[] = []
      let calls = 0
      const fetcher = vi.fn<typeof fetch>().mockImplementation(async (input) => {
        const request = input instanceof Request ? input : new Request(input)
        const entry = { method: request.method, path: new URL(request.url).pathname, proof: request.headers.get("x-csrf-token") }
        sent.push(entry)
        return route(entry, calls++)
      })
      return { fetcher, sent }
    }

    async function primedClient(route: (sent: Sent, index: number) => Promise<Response> | Response, onUnauthorized = vi.fn()) {
      const { fetcher, sent } = recorder((entry, index) => (index === 0 ? sessionWithProof("stale") : route(entry, index)))
      const client = createApiClient({ fetcher, onUnauthorized })
      await client.request("api/auth/session", { schema: sessionSchema })
      sent.length = 0
      return { client, sent }
    }

    it("refreshes the proof once and retries a rejected mutation", async () => {
      // Given: a client whose proof was rotated by another tab's session bootstrap.
      const { client, sent } = await primedClient((entry) => {
        if (entry.path === "/api/auth/session") return sessionWithProof("fresh")
        return entry.proof === "fresh" ? ok() : proofRejected()
      })

      // When: the next mutation is rejected with the Controller's proof error.
      const result = await client.request("api/settings", { method: "PUT", json: { a: 1 }, schema: sessionSchema })

      // Then: one session refetch supplies the fresh proof and the retry succeeds transparently.
      expect(result).toEqual(session)
      expect(sent).toEqual([
        { method: "PUT", path: "/api/settings", proof: "stale" },
        { method: "GET", path: "/api/auth/session", proof: null },
        { method: "PUT", path: "/api/settings", proof: "fresh" },
      ])
      expect(client.csrfProof()).toBe("fresh")
    })

    it("surfaces the rejection when the retry is rejected as well", async () => {
      // Given: a Controller that rejects the proof even after a refresh.
      const { client, sent } = await primedClient((entry) => (entry.path === "/api/auth/session" ? sessionWithProof("fresh") : proofRejected()))

      // When/Then: the second rejection reaches the caller and no further retry is attempted.
      await expect(client.request("api/workers/1", { method: "DELETE", schema: sessionSchema })).rejects.toMatchObject({ code: "forbidden", status: 403 })
      expect(sent.map((entry) => entry.method)).toEqual(["DELETE", "GET", "DELETE"])
    })

    it.each([
      ["a read, which carries no proof", "GET", proofRejected],
      [
        "a mutation rejected for another reason",
        "POST",
        () => new Response(JSON.stringify({ error: { code: "not_found", message: "task is gone", retryable: false, field_errors: [] } }), { status: 403, headers: { "content-type": "application/json" } }),
      ],
    ] as const)("does not retry %s", async (_name, method, response) => {
      // Given: a 403 that is not a stale-proof rejection of a mutation.
      const { client, sent } = await primedClient(() => response())

      // When/Then: the error surfaces directly without a session refetch.
      await expect(client.request("api/tasks", { method, schema: sessionSchema })).rejects.toMatchObject({ status: 403 })
      expect(sent).toHaveLength(1)
    })

    it("does not refetch the session when the rejected mutation carried no proof", async () => {
      // Given: a fresh client, such as the first-run setup page, that holds no proof yet.
      const onUnauthorized = vi.fn()
      const { fetcher, sent } = recorder((entry) =>
        entry.path === "/api/auth/session"
          ? new Response(JSON.stringify({ error: "unauthorized" }), { status: 401, headers: { "content-type": "application/json" } })
          : new Response(JSON.stringify({ error: "forbidden" }), { status: 403, headers: { "content-type": "application/json" } }),
      )
      const client = createApiClient({ fetcher, onUnauthorized })

      // When/Then: the Controller's 403 reaches the caller as is.
      await expect(client.request("api/auth/setup", { method: "POST", json: {}, schema: sessionSchema })).rejects.toMatchObject({ code: "forbidden", status: 403 })
      expect(sent).toEqual([{ method: "POST", path: "/api/auth/setup", proof: null }])
      expect(onUnauthorized).not.toHaveBeenCalled()
    })

    it("shares one session refetch between concurrent rejected mutations", async () => {
      // Given: a session refetch that stays pending while a second mutation is rejected.
      let releaseSession: (response: Response) => void = () => {}
      const pendingSession = new Promise<Response>((resolve) => { releaseSession = resolve })
      const { client, sent } = await primedClient((entry) => {
        if (entry.path === "/api/auth/session") return pendingSession
        return entry.proof === "fresh" ? ok() : proofRejected()
      })

      // When: two mutations are rejected while in flight together.
      const first = client.request("api/settings", { method: "PUT", json: {}, schema: sessionSchema })
      const second = client.request("api/workers/1", { method: "DELETE", schema: sessionSchema })
      await vi.waitFor(() => expect(sent.filter((entry) => entry.path === "/api/auth/session")).toHaveLength(1))
      releaseSession(sessionWithProof("fresh"))

      // Then: both retries reuse the single fresh proof.
      await expect(Promise.all([first, second])).resolves.toEqual([session, session])
      expect(sent.filter((entry) => entry.path === "/api/auth/session")).toHaveLength(1)
      expect(sent.filter((entry) => entry.proof === "fresh").map((entry) => entry.method).sort()).toEqual(["DELETE", "PUT"])
    })

    it("reuses an already refreshed proof when a second staggered 403 arrives after refresh finishes", async () => {
      // Given: two mutations start with proof "stale"; the second 403 arrives after the first finished refreshing to "fresh".
      let releaseSecondRejection: (response: Response) => void = () => {}
      const pendingSecondRejection = new Promise<Response>((resolve) => {
        releaseSecondRejection = resolve
      })
      const { client, sent } = await primedClient((entry) => {
        if (entry.path === "/api/auth/session") return sessionWithProof("fresh")
        if (entry.method === "DELETE" && entry.proof === "stale") return pendingSecondRejection
        return entry.proof === "fresh" ? ok() : proofRejected()
      })

      // When: the first mutation hits 403, refreshes to "fresh", and retries before the second mutation's 403 settles.
      const first = client.request("api/settings", { method: "PUT", json: {}, schema: sessionSchema })
      const second = client.request("api/workers/1", { method: "DELETE", schema: sessionSchema })
      await expect(first).resolves.toEqual(session)
      releaseSecondRejection(proofRejected())

      // Then: the second mutation retries directly with "fresh" without a second session refresh.
      await expect(second).resolves.toEqual(session)
      expect(sent.filter((entry) => entry.path === "/api/auth/session")).toHaveLength(1)
      expect(sent.filter((entry) => entry.proof === "fresh").map((entry) => entry.method)).toEqual(["PUT", "DELETE"])
    })

    it("treats an expired session discovered during the refresh as unauthorized", async () => {
      // Given: the session itself expired between the rejection and the refresh.
      const onUnauthorized = vi.fn()
      const { client, sent } = await primedClient(
        (entry) =>
          entry.path === "/api/auth/session"
            ? new Response(JSON.stringify({ error: "unauthorized" }), { status: 401, headers: { "content-type": "application/json" } })
            : proofRejected(),
        onUnauthorized,
      )

      // When/Then: the caller sees expiry, the auth owner is told once, and nothing is retried.
      await expect(client.request("api/settings", { method: "PUT", json: {}, schema: sessionSchema })).rejects.toMatchObject({ code: "unauthorized" })
      expect(onUnauthorized).toHaveBeenCalledOnce()
      expect(client.csrfProof()).toBeNull()
      expect(sent.map((entry) => entry.method)).toEqual(["PUT", "GET"])
    })

    it("does not retry a mutation when the proof refresh finds a different session", async () => {
      // Given: a client in session A whose mutation is rejected after another tab signed out and in again.
      const rotated = { ...session, id: "550e8400-e29b-41d4-a716-446655440001" }
      const { client, sent } = await primedClient((entry) => {
        if (entry.path === "/api/auth/session") {
          return new Response(JSON.stringify(rotated), { headers: { "content-type": "application/json", "x-csrf-token": "fresh" } })
        }
        return entry.proof === "fresh" ? ok() : proofRejected()
      })
      client.setSession(session.id)

      // When/Then: the refresh shows session B, so the mutation of session A is not replayed in it.
      await expect(client.request("api/settings", { method: "PUT", json: {}, schema: sessionSchema })).rejects.toMatchObject({ code: "forbidden" })
      expect(sent.map((entry) => entry.method)).toEqual(["PUT", "GET"])
      // The next mutation of session B carries its proof.
      await expect(client.request("api/settings", { method: "PUT", json: {}, schema: sessionSchema })).resolves.toEqual(session)
    })

    it("does not retry an old session's rejected mutation under a new session", async () => {
      // Given: a mutation of session A still in flight.
      let rejectOldMutation: (response: Response) => void = () => {}
      const { client, sent } = await primedClient((entry) => {
        if (entry.path === "/api/auth/session") return sessionWithProof("fresh")
        if (entry.proof === "stale") return new Promise<Response>((resolve) => { rejectOldMutation = resolve })
        return ok()
      })
      client.setSession(session.id)
      const oldMutation = client.request("api/settings", { method: "PUT", json: {}, schema: sessionSchema })
      await vi.waitFor(() => expect(sent).toHaveLength(1))

      // When: the operator signs out and in again, then the old mutation's stale-proof rejection arrives.
      client.setSession(null)
      client.setSession("550e8400-e29b-41d4-a716-446655440001")
      rejectOldMutation(proofRejected())

      // Then: it reaches its caller without a proof refresh or a replay in the new session.
      await expect(oldMutation).rejects.toMatchObject({ code: "forbidden" })
      expect(sent).toEqual([{ method: "PUT", path: "/api/settings", proof: "stale" }])
    })

    /** A session read whose headers arrive at once and whose body waits for `finish`. */
    function heldSessionRead(proof: string) {
      let finish: (body: unknown) => void = () => {}
      const body = new ReadableStream<Uint8Array>({
        start(controller) {
          finish = (value) => {
            controller.enqueue(new TextEncoder().encode(JSON.stringify(value)))
            controller.close()
          }
        },
      })
      const response = new Response(body, { headers: { "content-type": "application/json", "x-csrf-token": proof } })
      return { response, finish: (value: unknown) => finish(value) }
    }

    it("does not replay a concurrent mutation under a session the proof refresh is still reading", async () => {
      // Given: two mutations of session A rejected for a stale proof, the second one later,
      // while the proof refresh has received session B's headers but not yet its body.
      const rotated = { ...session, id: "550e8400-e29b-41d4-a716-446655440001" }
      const held = heldSessionRead("fresh")
      let rejectSecond: (response: Response) => void = () => {}
      const { client, sent } = await primedClient((entry) => {
        if (entry.path === "/api/auth/session") return held.response
        if (entry.method === "DELETE" && entry.proof === "stale") return new Promise<Response>((resolve) => { rejectSecond = resolve })
        return entry.proof === "fresh" ? ok() : proofRejected()
      })
      client.setSession(session.id)
      const first = client.request("api/settings", { method: "PUT", json: {}, schema: sessionSchema })
      const second = client.request("api/workers/1", { method: "DELETE", schema: sessionSchema })
      await vi.waitFor(() => expect(sent.filter((entry) => entry.path === "/api/auth/session")).toHaveLength(1))
      await new Promise((resolve) => setTimeout(resolve, 0))

      // When: the second rejection arrives, then the refresh reads that the session is B.
      rejectSecond(proofRejected())
      await new Promise((resolve) => setTimeout(resolve, 0))
      held.finish(rotated)

      // Then: neither mutation of session A is replayed with session B's proof.
      await expect(first).rejects.toMatchObject({ code: "forbidden" })
      await expect(second).rejects.toMatchObject({ code: "forbidden" })
      expect(sent.filter((entry) => entry.proof === "fresh")).toEqual([])
    })

    it("keeps the new session when a refresh from the old one finishes reading after a sign-in", async () => {
      // Given: a stale-proof rejection in session A whose proof refresh is still reading its body.
      const onUnauthorized = vi.fn()
      const sessionB = "550e8400-e29b-41d4-a716-446655440001"
      const held = heldSessionRead("old-session")
      let expireLater: (response: Response) => void = () => {}
      const { client, sent } = await primedClient((entry) => {
        if (entry.path === "/api/auth/session") return held.response
        if (entry.path === "/api/workers") return new Promise<Response>((resolve) => { expireLater = resolve })
        return proofRejected()
      }, onUnauthorized)
      client.setSession(session.id)
      const mutation = client.request("api/settings", { method: "PUT", json: {}, schema: sessionSchema })
      await vi.waitFor(() => expect(sent.filter((entry) => entry.path === "/api/auth/session")).toHaveLength(1))

      // When: the operator signs out and into session B, then the old read shows session A.
      client.setSession(null)
      client.setSession(sessionB)
      held.finish(session)
      await expect(mutation).rejects.toMatchObject({ code: "forbidden" })

      // Then: the client still names session B, so session B's own 401 signs it out.
      const request = client.request("api/workers", { schema: sessionSchema })
      await vi.waitFor(() => expect(sent.filter((entry) => entry.path === "/api/workers")).toHaveLength(1))
      client.setSession(sessionB)
      expireLater(new Response(JSON.stringify({ error: "unauthorized" }), { status: 401, headers: { "content-type": "application/json" } }))
      await expect(request).rejects.toMatchObject({ code: "unauthorized" })
      expect(onUnauthorized).toHaveBeenCalledOnce()
      expect(client.csrfProof()).toBeNull()
    })

    it("ignores a 401 from a request sent before the session changed", async () => {
      // Given: a request of session A still in flight.
      const onUnauthorized = vi.fn()
      let expireOldRequest: (response: Response) => void = () => {}
      const { client, sent } = await primedClient(
        () => new Promise<Response>((resolve) => { expireOldRequest = resolve }),
        onUnauthorized,
      )
      client.setSession(session.id)
      const oldRequest = client.request("api/workers", { schema: sessionSchema })
      await vi.waitFor(() => expect(sent).toHaveLength(1))

      // When: session B starts, then the old request answers 401.
      client.setSession("550e8400-e29b-41d4-a716-446655440001")
      expireOldRequest(new Response(JSON.stringify({ error: "unauthorized" }), { status: 401, headers: { "content-type": "application/json" } }))

      // Then: its caller sees the 401, but session B is neither signed out nor stripped of its proof.
      await expect(oldRequest).rejects.toMatchObject({ code: "unauthorized" })
      expect(onUnauthorized).not.toHaveBeenCalled()
      expect(client.csrfProof()).toBe("stale")
    })
  })

  it("clears CSRF and signals expiry on unauthorized responses", async () => {
    // Given: an authenticated client whose next request expires.
    const onUnauthorized = vi.fn()
    const fetcher = vi
      .fn<typeof fetch>()
      .mockResolvedValueOnce(new Response(JSON.stringify(session), { headers: { "content-type": "application/json", "x-csrf-token": "proof" } }))
      .mockResolvedValueOnce(new Response(JSON.stringify({ error: "unauthorized" }), { status: 401, headers: { "content-type": "application/json" } }))
    const client = createApiClient({ fetcher, onUnauthorized })
    await client.request("api/auth/session", { schema: sessionSchema })

    // When: the server rejects the session.
    await expect(client.request("api/workers", { schema: sessionSchema })).rejects.toMatchObject({ code: "unauthorized" })

    // Then: no proof remains and the auth owner is notified.
    expect(client.csrfProof()).toBeNull()
    expect(onUnauthorized).toHaveBeenCalledOnce()
  })
})
