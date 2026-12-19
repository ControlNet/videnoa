import ky, { TimeoutError } from "ky"
import type { ZodType } from "zod"

import { apiErrorSchema, type FieldErrorCode, type ServerApiErrorCode, sessionSchema } from "./schemas"

export type ApiErrorCode = ServerApiErrorCode | "http_error" | "malformed_response" | "network_failure"

const defaultErrorMessages: Readonly<Record<ApiErrorCode, string>> = {
  network_failure: "Controller could not be reached.",
  malformed_response: "Controller returned an invalid response.",
  http_error: "Controller returned an unexpected error.",
  unauthorized: "The Controller session expired. Sign in again.",
  forbidden: "Controller rejected the request.",
  invalid_request: "Controller rejected the request values.",
  not_found: "The requested item could not be found.",
  conflict: "The state changed on the Controller. Refresh and try again.",
  rate_limited: "Too many requests. Try again shortly.",
  remote_state_ambiguous: "Remote state is ambiguous. Verify the worker manually before retrying.",
  publication_ambiguous: "Publication state is ambiguous. Inspect the output paths before retrying.",
  unavailable: "Controller is temporarily unavailable. Try again shortly.",
  internal: "Controller encountered an internal error.",
  internal_error: "Controller encountered an internal error.",
}

export class ApiClientError extends Error {
  readonly name = "ApiClientError"
  readonly code: ApiErrorCode
  readonly status: number | null
  readonly retryable: boolean
  readonly fieldErrors: readonly ApiFieldError[]

  constructor(
    code: ApiErrorCode,
    status: number | null = null,
    message: string = defaultErrorMessages[code],
    retryable = false,
    fieldErrors: readonly ApiFieldError[] = [],
  ) {
    super(message)
    this.code = code
    this.status = status
    this.retryable = retryable
    this.fieldErrors = fieldErrors
  }
}

export type ApiFieldError = {
  readonly field: string
  readonly code: FieldErrorCode
  readonly message: string
}

type ClientOptions = {
  readonly fetcher: typeof fetch
  readonly onUnauthorized: () => void
}

type RequestMethod = "DELETE" | "GET" | "PATCH" | "POST" | "PUT"

type TransportOptions = {
  readonly json?: unknown
  readonly headers?: Readonly<Record<string, string>>
  readonly signal?: AbortSignal
}

type RequestOptions<T> = TransportOptions & {
  readonly schema: ZodType<T>
  readonly method?: RequestMethod
}

export type ApiClient = {
  readonly clearCsrfProof: () => void
  readonly csrfProof: () => string | null
  /** Names the signed-in session, or null when none is; a change ends the previous one's requests. */
  readonly setSession: (id: string | null) => void
  readonly request: <T>(path: string, options: RequestOptions<T>) => Promise<T>
}

export function createApiClient(options: ClientOptions): ApiClient {
  let csrfProof: string | null = null
  /*
   * Advanced by every sign-in, sign-out, expiry and session rotation. A request
   * remembers the generation it was sent in; once that session is over, its 401
   * or stale-proof 403 says nothing about the current one, so it neither signs
   * the operator out, nor touches the proof, nor retries with the new session's.
   */
  let authGeneration = 0
  let sessionId: string | null = null
  let proofRefresh: { readonly generation: number; readonly promise: Promise<string | null> } | null = null

  function setSession(id: string | null): void {
    if (id === sessionId) return
    sessionId = id
    authGeneration += 1
  }
  const transport = ky.create({
    credentials: "same-origin",
    fetch: (request) => Reflect.apply(options.fetcher, globalThis, [request]),
    prefixUrl: window.location.origin,
    retry: 0,
    throwHttpErrors: false,
    timeout: 15_000,
  })

  async function send(
    path: string,
    method: RequestMethod,
    requestOptions: TransportOptions,
    generation: number,
    installProof = true,
  ): Promise<Response> {
    const headers = new Headers()
    for (const [name, value] of Object.entries(requestOptions.headers ?? {})) headers.set(name, value)
    if (method !== "GET" && csrfProof !== null) {
      headers.set("x-csrf-token", csrfProof)
    }

    let response: Response
    try {
      response = await transport(path, {
        headers,
        json: requestOptions.json,
        method,
        ...(requestOptions.signal === undefined ? {} : { signal: requestOptions.signal }),
      })
    } catch (error) {
      if (error instanceof TypeError || error instanceof DOMException || error instanceof TimeoutError) {
        throw new ApiClientError("network_failure", null)
      }
      throw error
    }

    const rotatedProof = response.headers.get("x-csrf-token")
    if (installProof && rotatedProof !== null && generation === authGeneration) csrfProof = rotatedProof
    return response
  }

  async function failure(response: Response, generation: number): Promise<ApiClientError> {
    if (response.status === 401) {
      if (generation === authGeneration) {
        csrfProof = null
        setSession(null)
        options.onUnauthorized()
      }
      return new ApiClientError("unauthorized", response.status)
    }
    const parsedError = apiErrorSchema.safeParse(await readJson(response))
    if (!parsedError.success) return new ApiClientError("malformed_response", response.status)
    return new ApiClientError(parsedError.data.code, response.status, parsedError.data.message, parsedError.data.retryable, parsedError.data.fieldErrors)
  }

  /*
   * The Controller keeps one CSRF digest per session and rotates it on every
   * `GET /api/auth/session`. All tabs of one browser share the session cookie,
   * so a second tab bootstrapping silently invalidates the proof this tab
   * holds and its next mutation is rejected with 403 `forbidden`. Recover by
   * fetching a fresh proof -- one refetch shared by every mutation rejected
   * while it is in flight -- so the caller can retry exactly once. A session
   * other than the known one means another tab signed out and in again: that
   * ends this session's requests instead of replaying them in the new one.
   */
  function refreshProof(): Promise<string | null> {
    if (proofRefresh?.generation === authGeneration) return proofRefresh.promise
    const generation = authGeneration
    const promise = (async () => {
      // The proof is installed only once the body says whose session it is:
      // a mutation rejected meanwhile must wait for this answer, not retry
      // with a proof that may belong to another session.
      const response = await send("api/auth/session", "GET", {}, generation, false)
      if (response.status === 401) throw await failure(response, generation)
      if (!response.ok || generation !== authGeneration) return null
      const session = sessionSchema.safeParse(await readJson(response))
      // A sign-out or sign-in while the body was read makes this answer stale.
      if (generation !== authGeneration) return null
      const rotatedProof = response.headers.get("x-csrf-token")
      const rotated = session.success && sessionId !== null && session.data.id !== sessionId
      if (rotated) setSession(session.data.id)
      if (rotatedProof !== null) csrfProof = rotatedProof
      return rotated ? null : rotatedProof
    })().finally(() => {
      if (proofRefresh?.promise === promise) proofRefresh = null
    })
    proofRefresh = { generation, promise }
    return promise
  }

  // Only a mutation that carried a proof can have been rejected for a stale one;
  // setup and login never carry one, so their 403 must reach the caller as is.
  function isStaleProofRejection(sentProof: string | null, response: Response, error: ApiClientError) {
    return sentProof !== null && response.status === 403 && error.code === "forbidden"
  }

  return {
    clearCsrfProof: () => {
      csrfProof = null
    },
    csrfProof: () => csrfProof,
    setSession,
    request: async <T>(path: string, requestOptions: RequestOptions<T>): Promise<T> => {
      const method = requestOptions.method ?? "GET"
      const generation = authGeneration
      const sentProof = method === "GET" ? null : csrfProof
      let response = await send(path, method, requestOptions, generation)

      if (!response.ok) {
        const error = await failure(response, generation)
        if (!isStaleProofRejection(sentProof, response, error) || generation !== authGeneration) throw error
        if ((csrfProof === null || csrfProof === sentProof) && (await refreshProof()) === null) throw error
        if (generation !== authGeneration) throw error
        response = await send(path, method, requestOptions, generation)
        if (!response.ok) throw await failure(response, generation)
      }

      const parsed = requestOptions.schema.safeParse(await readJson(response))
      if (!parsed.success) throw new ApiClientError("malformed_response", response.status)
      return parsed.data
    },
  }
}


async function readJson(response: Response): Promise<unknown> {
  try {
    return await response.json()
  } catch (error) {
    if (error instanceof SyntaxError) throw new ApiClientError("malformed_response", response.status)
    if (error instanceof TypeError || error instanceof DOMException) throw new ApiClientError("network_failure", null)
    throw error
  }
}
