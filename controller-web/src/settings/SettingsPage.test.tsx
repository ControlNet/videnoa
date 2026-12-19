import { act, fireEvent, render, screen, waitFor } from "@testing-library/react"
import { describe, expect, it, vi } from "vitest"

import { createApiClient } from "../api/client"
import { type SettingsResponse, settingsUpdateRequestSchema } from "../api/settingsSchemas"
import { appSchedulerUpdateStore } from "../events/schedulerUpdates"
import { appInvalidationStore } from "../events/store"
import { SettingsPage } from "./SettingsPage"

const testOnlySettings = {
  version: 3,
  paths: { data_root: "/synthetic/data", cache_root: "/synthetic/cache" },
  restart_required: false,
  server: { host: "0.0.0.0", port: 3001 },
  secure_cookie: true,
  session_absolute_seconds: 86_400,
  session_idle_seconds: 3_600,
  scheduler: { paused: false, default_compute_slots: 2, prefetch_per_worker: 1, max_concurrent_uploads: 2, max_concurrent_downloads: 3 },
  timeouts: { health_seconds: 15, poll_seconds: 5, transfer_seconds: 300 },
  retry: { initial_seconds: 2, maximum_seconds: 30, max_attempts: 4 },
  iroh: { relay_urls: [] as string[], use_public_relays: false, restart_required: false },
} as const

describe("Settings page", () => {
  it("edits every public configuration group and reports applied settings", async () => {
    // Given: synthetic test-only settings with a server endpoint that can be changed.
    const requests: Request[] = []
    const fetcher: typeof fetch = async (input, init) => {
      const request = new Request(input, init)
      requests.push(request)
      if (new URL(request.url).pathname === "/api/readiness") return Response.json({ status: "ready", checks: [{ name: "persistence", ready: true, message: null }] })
      if (request.method === "PUT") {
        const update = settingsUpdateRequestSchema.parse(await request.clone().json())
        return Response.json({
          ...testOnlySettings,
          version: update.version + 1,
          paths: update.paths,
          restart_required: update.paths.data_root !== testOnlySettings.paths.data_root
            || update.paths.cache_root !== testOnlySettings.paths.cache_root,
          server: update.server,
          secure_cookie: update.auth.secure_cookie,
          session_absolute_seconds: update.auth.session_absolute_seconds,
          session_idle_seconds: update.auth.session_idle_seconds,
          scheduler: update.scheduler,
          timeouts: update.timeouts,
          retry: update.retry,
        })
      }
      if (request.method === "POST") return Response.json({ ...testOnlySettings, version: 4, scheduler: { ...testOnlySettings.scheduler, paused: true } })
      return Response.json(testOnlySettings)
    }
    const apiClient = createApiClient({ fetcher, onUnauthorized: () => undefined })
    render(<SettingsPage apiClient={apiClient} />)

    // When: paths, server, authentication, and scheduler values are changed and saved.
    expect(await screen.findByLabelText("Default compute slots")).toHaveValue(2)
    expect(screen.getByRole("heading", { name: "Paths" })).toBeInTheDocument()
    fireEvent.click(screen.getByRole("button", { name: "Pause scheduler" }))
    expect(await screen.findByText("Scheduler paused")).toBeInTheDocument()
    fireEvent.change(screen.getByLabelText(/Cache root/), { target: { value: "/media/.videnoa-cache" } })
    fireEvent.change(screen.getByLabelText("Server port"), { target: { value: "4555" } })
    fireEvent.click(screen.getByLabelText("Require secure session cookie"))
    fireEvent.change(screen.getByLabelText("Absolute session seconds"), { target: { value: "31536000" } })
    fireEvent.change(screen.getByLabelText("Idle session seconds"), { target: { value: "2592000" } })
    fireEvent.change(screen.getByLabelText("Concurrent uploads"), { target: { value: "5" } })
    fireEvent.click(screen.getByRole("button", { name: "Save and apply settings" }))

    // Then: the exact nested PUT contract is sent and the applied file plus reconnect link are explicit.
    const updateRequest = await waitFor(() => {
      const request = requests.find((candidate) => candidate.method === "PUT")
      expect(request).toBeDefined()
      return request
    })
    expect(await updateRequest?.json()).toEqual({
      version: 4,
      paths: { ...testOnlySettings.paths, cache_root: "/media/.videnoa-cache" },
      scheduler: { ...testOnlySettings.scheduler, paused: true, max_concurrent_uploads: 5 },
      timeouts: testOnlySettings.timeouts,
      retry: testOnlySettings.retry,
      server: { host: "0.0.0.0", port: 4555 },
      auth: { secure_cookie: false, session_absolute_seconds: 31536000, session_idle_seconds: 2592000 },
      iroh: { relay_urls: [], use_public_relays: false },
    })
    expect(screen.getByLabelText("Absolute session seconds")).toHaveAttribute("max", "3153600000")
    expect(screen.getByLabelText("Idle session seconds")).toHaveAttribute("max", "3153600000")
    expect(screen.getByLabelText("Concurrent uploads")).toHaveAttribute("min", "1")
    expect(screen.getByLabelText("Transfer timeout seconds")).toHaveAttribute("max", "3153600000")
    expect(screen.queryByText("/synthetic/workspace")).not.toBeInTheDocument()
    expect(screen.queryByText("/synthetic/controller.toml")).not.toBeInTheDocument()
    expect(screen.queryByText(/migrations|root_handles/i)).not.toBeInTheDocument()
    expect(await screen.findByRole("status")).toHaveTextContent("restart required")
    expect(screen.getByRole("button", { name: "Resume scheduler" })).toBeDisabled()
    expect(screen.getByText(/scheduler remains paused until restart/i)).toBeInTheDocument()
    expect(screen.getByRole("link", { name: /open Controller at the new address/i })).toHaveAttribute("href", "http://localhost:4555/")
  })

  it("offers reconnect after a committed degraded endpoint change without reporting file persistence", async () => {
    // Given: a listener update commits but its configuration projection needs repair.
    let currentSettings: SettingsResponse = testOnlySettings
    let settingsCommitted = false
    let mutationCount = 0
    const authoritativeRefetchGate: { resolve?: (response: Response) => void } = {}
    const authoritativeRefetch = new Promise<Response>((resolve) => {
      authoritativeRefetchGate.resolve = resolve
    })
    const fetcher: typeof fetch = async (input, init) => {
      const request = new Request(input, init)
      if (new URL(request.url).pathname === "/api/readiness") return Response.json({ status: "ready", checks: [] })
      if (request.method === "PUT") {
        mutationCount += 1
        const update = settingsUpdateRequestSchema.parse(await request.clone().json())
        currentSettings = {
          ...currentSettings,
          version: currentSettings.version + 1,
          paths: update.paths,
          server: update.server,
          secure_cookie: update.auth.secure_cookie,
          session_absolute_seconds: update.auth.session_absolute_seconds,
          session_idle_seconds: update.auth.session_idle_seconds,
          scheduler: update.scheduler,
          timeouts: update.timeouts,
          retry: update.retry,
        }
        settingsCommitted = true
        return Response.json({ error: { code: "unavailable", message: "settings committed and applied; configuration projection repair is pending", retryable: true, field_errors: [] } }, { status: 503 })
      }
      if (request.method === "POST") mutationCount += 1
      if (settingsCommitted) return authoritativeRefetch
      return Response.json(currentSettings)
    }
    const apiClient = createApiClient({ fetcher, onUnauthorized: () => undefined })
    render(<SettingsPage apiClient={apiClient} />)
    const serverPort = await screen.findByLabelText("Server port")
    fireEvent.change(serverPort, { target: { value: "4555" } })

    // When: the operator saves the changed listener address.
    fireEvent.click(screen.getByRole("button", { name: "Save and apply settings" }))

    // Then: the committed endpoint is reachable without a false save receipt.
    expect(await screen.findByRole("alert")).toHaveTextContent("configuration projection repair is pending")
    expect(await screen.findByRole("link", { name: "Open Controller at the new address" })).toHaveAttribute("href", "http://localhost:4555/")
    const pauseButton = screen.getByRole("button", { name: "Pause scheduler" })
    const saveButton = screen.getByRole("button", { name: "Save and apply settings" })
    expect(pauseButton).toBeDisabled()
    expect(saveButton).toBeDisabled()
    fireEvent.click(pauseButton)
    fireEvent.click(saveButton)
    expect(mutationCount).toBe(1)
    if (authoritativeRefetchGate.resolve === undefined) throw new TypeError("Authoritative refetch was not requested")
    authoritativeRefetchGate.resolve(Response.json(currentSettings))
    await waitFor(() => expect(serverPort).toHaveValue(4555))
    expect(screen.getByRole("button", { name: "Save and apply settings" })).toBeEnabled()
    expect(screen.queryByText("Settings saved and applied")).not.toBeInTheDocument()
    expect(screen.queryByText(/Configuration file .* was written/)).not.toBeInTheDocument()
  })

  it("associates numeric errors and focuses the first invalid runtime field", async () => {
    // Given: loaded settings with the first two numeric fields invalid.
    const apiClient = createApiClient({
      fetcher: async (input) => new URL(input instanceof Request ? input.url : input).pathname === "/api/readiness"
        ? Response.json({ status: "ready", checks: [] })
        : Response.json(testOnlySettings),
      onUnauthorized: () => undefined,
    })
    render(<SettingsPage apiClient={apiClient} />)
    const defaultSlots = await screen.findByLabelText("Default compute slots")
    const uploads = screen.getByLabelText("Concurrent uploads")
    fireEvent.change(defaultSlots, { target: { value: "0" } })
    fireEvent.change(uploads, { target: { value: "0" } })
    const saveButton = screen.getByRole("button", { name: "Save and apply settings" })
    const form = saveButton instanceof HTMLButtonElement ? saveButton.form : null
    if (!(form instanceof HTMLFormElement)) throw new TypeError("Settings form was not rendered")

    // When: the invalid form is submitted.
    fireEvent.submit(form)

    // Then: focus moves to the first invalid field and errors are programmatically associated.
    await waitFor(() => expect(defaultSlots).toHaveFocus())
    expect(defaultSlots).toHaveAttribute("aria-describedby", "settings-default_compute_slots-error")
    expect(uploads).toHaveAttribute("aria-describedby", "settings-max_concurrent_uploads-error")
    expect(document.getElementById("settings-default_compute_slots-error")).toHaveAttribute("role", "alert")
  })

  it("focuses the initial retry field for the cross-field backoff error", async () => {
    // Given: loaded settings whose initial retry exceeds its maximum.
    const apiClient = createApiClient({
      fetcher: async (input) => new URL(input instanceof Request ? input.url : input).pathname === "/api/readiness"
        ? Response.json({ status: "ready", checks: [] })
        : Response.json(testOnlySettings),
      onUnauthorized: () => undefined,
    })
    render(<SettingsPage apiClient={apiClient} />)
    const retryInitial = await screen.findByLabelText("Initial retry seconds")
    fireEvent.change(retryInitial, { target: { value: "31" } })
    const saveButton = screen.getByRole("button", { name: "Save and apply settings" })
    const form = saveButton instanceof HTMLButtonElement ? saveButton.form : null
    if (!(form instanceof HTMLFormElement)) throw new TypeError("Settings form was not rendered")

    // When: the cross-field-invalid form is submitted.
    fireEvent.submit(form)

    // Then: the initial retry control owns and receives the cross-field error.
    await waitFor(() => expect(retryInitial).toHaveFocus())
    expect(retryInitial).toHaveAttribute("aria-describedby", "settings-initial_seconds-error")
    expect(screen.getByText("Initial delay must not exceed maximum delay.")).toHaveAttribute("role", "alert")
  })

  it("focuses a field identified by a server validation response", async () => {
    // Given: loaded settings and a server field error for the health timeout.
    const apiClient = createApiClient({
      fetcher: async (input, init) => {
        const request = new Request(input, init)
        if (new URL(request.url).pathname === "/api/readiness") return Response.json({ status: "ready", checks: [] })
        if (request.method === "PUT") return Response.json({ error: { code: "invalid_request", message: "invalid settings", retryable: false, field_errors: [{ field: "health_seconds", code: "out_of_range", message: "Enter a valid health timeout." }] } }, { status: 400 })
        return Response.json(testOnlySettings)
      },
      onUnauthorized: () => undefined,
    })
    render(<SettingsPage apiClient={apiClient} />)
    const healthTimeout = await screen.findByLabelText("Health timeout seconds")

    // When: the valid form receives a field-specific rejection.
    fireEvent.click(screen.getByRole("button", { name: "Save and apply settings" }))

    // Then: the server-invalid field receives focus and owns the response message.
    await waitFor(() => expect(healthTimeout).toHaveFocus())
    expect(healthTimeout).toHaveAttribute("aria-describedby", "settings-health_seconds-error")
    expect(screen.getByText("Enter a valid health timeout.")).toHaveAttribute("role", "alert")
  })

  it("loads settings whose transfer timeout and retry attempts exceed update caps", async () => {
    // Given: startup-valid settings from controller.toml above the API update caps.
    const startupSettings = {
      ...testOnlySettings,
      timeouts: { ...testOnlySettings.timeouts, transfer_seconds: 1_000_000 },
      retry: { ...testOnlySettings.retry, max_attempts: 500 },
    }
    const apiClient = createApiClient({
      fetcher: async (input) => new URL(input instanceof Request ? input.url : input).pathname === "/api/readiness"
        ? Response.json({ status: "ready", checks: [] })
        : Response.json(startupSettings),
      onUnauthorized: () => undefined,
    })

    // When: the Settings page loads.
    render(<SettingsPage apiClient={apiClient} />)

    // Then: the page renders the startup-valid values instead of failing to load.
    expect(await screen.findByLabelText("Transfer timeout seconds")).toHaveValue(1_000_000)
    expect(screen.getByLabelText("Maximum retry attempts")).toHaveValue(500)
  })

  it("refuses enabling secure session cookie over plain HTTP with a field validation error", async () => {
    // Given: settings loaded over plain HTTP with secure_cookie disabled.
    const updates: unknown[] = []
    const httpSettings = { ...testOnlySettings, secure_cookie: false }
    const apiClient = createApiClient({
      fetcher: async (input, init) => {
        const request = new Request(input, init)
        if (new URL(request.url).pathname === "/api/readiness") return Response.json({ status: "ready", checks: [] })
        if (request.method === "PUT") {
          const update = settingsUpdateRequestSchema.parse(await request.json())
          updates.push(update)
          return Response.json({ ...httpSettings, version: update.version + 1, secure_cookie: update.auth.secure_cookie })
        }
        return Response.json(httpSettings)
      },
      onUnauthorized: () => undefined,
    })
    render(<SettingsPage apiClient={apiClient} />)
    const secureCookie = await screen.findByLabelText("Require secure session cookie")
    expect(secureCookie).not.toBeChecked()

    // When: the operator enables secure cookies over http: and attempts to save.
    fireEvent.click(secureCookie)
    fireEvent.click(screen.getByRole("button", { name: "Save and apply settings" }))

    // Then: the save is refused client-side and the checkbox owns the validation error.
    await waitFor(() => expect(secureCookie).toHaveFocus())
    expect(secureCookie).toHaveAttribute("aria-invalid", "true")
    expect(secureCookie).toHaveAttribute("aria-describedby", "settings-secure_cookie-error")
    const errorEl = document.getElementById("settings-secure_cookie-error")
    expect(errorEl).toHaveAttribute("role", "alert")
    expect(errorEl).toHaveTextContent(/HTTP/i)
    expect(updates).toHaveLength(0)

    // When: the operator unchecks it and saves.
    fireEvent.click(secureCookie)
    fireEvent.click(screen.getByRole("button", { name: "Save and apply settings" }))

    // Then: saving succeeds.
    await waitFor(() => expect(updates).toHaveLength(1))
    expect(updates[0]).toMatchObject({ auth: { secure_cookie: false } })
  })

  it("allows enabling secure session cookie when served over HTTPS", async () => {
    // Given: settings loaded over HTTPS with secure_cookie disabled.
    const updates: unknown[] = []
    const httpsSettings = { ...testOnlySettings, secure_cookie: false }
    vi.stubGlobal("location", { ...window.location, protocol: "https:", origin: "https://localhost:3000" })
    try {
      const apiClient = createApiClient({
        fetcher: async (input, init) => {
          const request = new Request(input, init)
          if (new URL(request.url).pathname === "/api/readiness") return Response.json({ status: "ready", checks: [] })
          if (request.method === "PUT") {
            const update = settingsUpdateRequestSchema.parse(await request.json())
            updates.push(update)
            return Response.json({ ...httpsSettings, version: update.version + 1, secure_cookie: update.auth.secure_cookie })
          }
          return Response.json(httpsSettings)
        },
        onUnauthorized: () => undefined,
      })
      render(<SettingsPage apiClient={apiClient} />)
      const secureCookie = await screen.findByLabelText("Require secure session cookie")

      // When: the operator enables secure cookies over https: and saves.
      fireEvent.click(secureCookie)
      fireEvent.click(screen.getByRole("button", { name: "Save and apply settings" }))

      // Then: the update submits with secure_cookie enabled.
      await waitFor(() => expect(updates).toHaveLength(1))
      expect(updates[0]).toMatchObject({ auth: { secure_cookie: true } })
    } finally {
      vi.unstubAllGlobals()
    }
  })

  it("rejects a blank prefetch_per_worker field instead of saving 0, while allowing explicit 0", async () => {
    // Given: loaded settings with prefetch_per_worker = 1.
    const updates: unknown[] = []
    const apiClient = createApiClient({
      fetcher: async (input, init) => {
        const request = new Request(input, init)
        if (new URL(request.url).pathname === "/api/readiness") return Response.json({ status: "ready", checks: [] })
        if (request.method === "PUT") {
          const update = settingsUpdateRequestSchema.parse(await request.json())
          updates.push(update)
          return Response.json({ ...testOnlySettings, version: update.version + 1, scheduler: update.scheduler })
        }
        return Response.json(testOnlySettings)
      },
      onUnauthorized: () => undefined,
    })
    render(<SettingsPage apiClient={apiClient} />)
    const prefetch = await screen.findByLabelText("Prefetch per worker")
    expect(prefetch).toHaveValue(1)

    // When: the field is cleared and the form is submitted.
    fireEvent.change(prefetch, { target: { value: "" } })
    fireEvent.click(screen.getByRole("button", { name: "Save and apply settings" }))

    // Then: PUT is not sent and a validation error is attached to the field.
    await waitFor(() => expect(prefetch).toHaveFocus())
    expect(prefetch).toHaveAttribute("aria-invalid", "true")
    expect(prefetch).toHaveAttribute("aria-describedby", "settings-prefetch_per_worker-error")
    expect(document.getElementById("settings-prefetch_per_worker-error")).toHaveAttribute("role", "alert")
    expect(updates).toHaveLength(0)

    // When: an explicit "0" is entered and submitted.
    fireEvent.change(prefetch, { target: { value: "0" } })
    fireEvent.click(screen.getByRole("button", { name: "Save and apply settings" }))

    // Then: 0 is saved.
    await waitFor(() => expect(updates).toHaveLength(1))
    expect(updates[0]).toMatchObject({ scheduler: { prefetch_per_worker: 0 } })
  })

  it("asks for a whole number when an integer field is blank or decimal", async () => {
    // Given: loaded settings.
    const updates: unknown[] = []
    const apiClient = createApiClient({
      fetcher: async (input, init) => {
        const request = new Request(input, init)
        if (new URL(request.url).pathname === "/api/readiness") return Response.json({ status: "ready", checks: [] })
        if (request.method === "PUT") updates.push(await request.json())
        return Response.json(testOnlySettings)
      },
      onUnauthorized: () => undefined,
    })
    render(<SettingsPage apiClient={apiClient} />)
    const prefetch = await screen.findByLabelText("Prefetch per worker")

    // When: one field is cleared, another holds a decimal, and the form is submitted.
    fireEvent.change(prefetch, { target: { value: "" } })
    fireEvent.change(screen.getByLabelText("Concurrent uploads"), { target: { value: "1.5" } })
    fireEvent.click(screen.getByRole("button", { name: "Save and apply settings" }))

    // Then: both fields explain what to enter and nothing is saved.
    await waitFor(() => expect(document.getElementById("settings-prefetch_per_worker-error")).toHaveTextContent("Enter a whole number."))
    expect(document.getElementById("settings-max_concurrent_uploads-error")).toHaveTextContent("Enter a whole number.")
    expect(updates).toHaveLength(0)
  })
})

// Synthetic settings and HTTP responses exercise the real page and event store.
it("preserves dirty fields, refreshes untouched fields, and saves the reconciled version", async () => {
  let remote: SettingsResponse = testOnlySettings
  const updates: unknown[] = []
  const apiClient = createApiClient({ onUnauthorized: () => undefined, fetcher: async (input, init) => {
    const request = new Request(input, init)
    if (new URL(request.url).pathname === "/api/readiness") return Response.json({ status: "ready", checks: [] })
    if (request.method === "PUT") {
      const update = settingsUpdateRequestSchema.parse(await request.json())
      updates.push(update)
      remote = { ...remote, version: remote.version + 1, paths: update.paths, server: update.server, secure_cookie: update.auth.secure_cookie, session_absolute_seconds: update.auth.session_absolute_seconds, session_idle_seconds: update.auth.session_idle_seconds, scheduler: update.scheduler, timeouts: update.timeouts, retry: update.retry }
    }
    return Response.json(remote)
  } })
  render(<SettingsPage apiClient={apiClient} />)
  const port = await screen.findByLabelText("Server port")
  fireEvent.change(port, { target: { value: "4555" } })
  fireEvent.change(screen.getByLabelText("Idle session seconds"), { target: { value: "1800" } })
  fireEvent.change(screen.getByLabelText("Initial retry seconds"), { target: { value: "3" } })
  remote = { ...remote, version: 4, server: { ...remote.server, port: 4000 }, scheduler: { ...remote.scheduler, paused: true, max_concurrent_uploads: 5 }, timeouts: { ...remote.timeouts, health_seconds: 20 } }
  act(() => appSchedulerUpdateStore.publish(remote.scheduler))
  await waitFor(() => expect(screen.getByLabelText("Concurrent uploads")).toHaveValue(5))
  expect(screen.getByLabelText("Server port")).toBe(port)
  expect(port).toHaveValue(4555)
  expect(screen.getByLabelText("Idle session seconds")).toHaveValue(1800)
  expect(screen.getByLabelText("Initial retry seconds")).toHaveValue(3)
  expect(screen.getByLabelText("Health timeout seconds")).toHaveValue(20)
  expect(screen.getByText(/Your unsaved edits are preserved/)).toBeInTheDocument()
  fireEvent.click(screen.getByRole("button", { name: "Save and apply settings" }))
  await waitFor(() => expect(updates).toHaveLength(1))
  expect(updates[0]).toMatchObject({ version: 4, server: { port: 4555 }, auth: { session_idle_seconds: 1800 }, scheduler: { paused: true, max_concurrent_uploads: 5 }, timeouts: { health_seconds: 20 }, retry: { initial_seconds: 3 } })
  await waitFor(() => expect(screen.queryByText(/Your unsaved edits are preserved/)).not.toBeInTheDocument())
  // A saved draft becomes the new baseline; later remote edits are no longer masked.
  remote = { ...remote, version: 6, server: { ...remote.server, port: 4666 } }
  act(() => appSchedulerUpdateStore.publish(remote.scheduler))
  await waitFor(() => expect(screen.getByLabelText("Server port")).toHaveValue(4666))
})

it("keeps the draft across a failed scheduler refresh and retries without allowing a stale save", async () => {
  let failRead = false
  let remote: SettingsResponse = testOnlySettings
  const apiClient = createApiClient({ onUnauthorized: () => undefined, fetcher: async (input) => {
    if (new URL(input instanceof Request ? input.url : input).pathname === "/api/readiness") return Response.json({ status: "ready", checks: [] })
    if (failRead) return Response.json({ error: { code: "unavailable", message: "Synthetic refresh failure", retryable: true, field_errors: [] } }, { status: 503 })
    return Response.json(remote)
  } })
  render(<SettingsPage apiClient={apiClient} />)
  const port = await screen.findByLabelText("Server port")
  fireEvent.change(port, { target: { value: "4555" } })
  failRead = true
  act(() => appSchedulerUpdateStore.publish({ ...remote.scheduler, paused: true }))
  await screen.findByRole("button", { name: "Retry" })
  expect(screen.getByLabelText("Server port")).toHaveValue(4555)
  expect(screen.getByRole("button", { name: "Save and apply settings" })).toBeDisabled()
  expect(screen.getByRole("button", { name: "Resume scheduler" })).toBeDisabled()
  failRead = false
  remote = { ...remote, version: 4, scheduler: { ...remote.scheduler, paused: true } }
  fireEvent.click(screen.getByRole("button", { name: "Retry" }))
  await waitFor(() => expect(screen.getByRole("button", { name: "Save and apply settings" })).toBeEnabled())
  expect(screen.getByLabelText("Server port")).toHaveValue(4555)
})

it("saves iroh relays one per line and reports the restart without locking the scheduler", async () => {
  // Given: a Controller running on the public iroh relays.
  const updates: unknown[] = []
  let remote: SettingsResponse = testOnlySettings
  const apiClient = createApiClient({ onUnauthorized: () => undefined, fetcher: async (input, init) => {
    const request = new Request(input, init)
    if (new URL(request.url).pathname === "/api/readiness") return Response.json({ status: "ready", checks: [] })
    if (request.method === "PUT") {
      const update = settingsUpdateRequestSchema.parse(await request.json())
      updates.push(update)
      remote = { ...remote, version: remote.version + 1, iroh: { relay_urls: update.iroh?.relay_urls ?? [], use_public_relays: update.iroh?.use_public_relays ?? false, restart_required: true } }
    }
    return Response.json(remote)
  } })
  render(<SettingsPage apiClient={apiClient} />)
  const relays = await screen.findByLabelText(/^Relay URLs/)
  expect(relays).toHaveValue("")
  // Public relays only make sense next to self-hosted ones.
  const usePublic = screen.getByLabelText(/Also use the public iroh relays/)
  expect(usePublic).toBeDisabled()

  // When: an invalid relay is entered, then corrected and saved.
  fireEvent.change(relays, { target: { value: "ftp://relay.example.test" } })
  fireEvent.click(screen.getByRole("button", { name: "Save and apply settings" }))
  expect(await screen.findByText(/http or https/i)).toBeInTheDocument()
  expect(relays).toHaveFocus()
  expect(updates).toHaveLength(0)
  fireEvent.change(relays, { target: { value: " https://relay.example.test \n\nhttp://10.0.0.5:3340\n" } })
  expect(usePublic).toBeEnabled()
  fireEvent.click(usePublic)
  fireEvent.click(screen.getByRole("button", { name: "Save and apply settings" }))

  // Then: blank lines are dropped and the pending restart does not lock scheduler control.
  await waitFor(() => expect(updates).toHaveLength(1))
  expect(updates[0]).toMatchObject({ iroh: { relay_urls: ["https://relay.example.test", "http://10.0.0.5:3340"], use_public_relays: true } })
  expect(await screen.findByText(/Restart the Controller to connect through the saved relays/)).toBeInTheDocument()
  expect(screen.getByText("Restart required")).toBeInTheDocument()
  expect(screen.getByRole("status")).toHaveTextContent("restart required")
  expect(screen.getByRole("button", { name: "Pause scheduler" })).toBeEnabled()
})

it("links to a wildcard listener through an IPv6 page address without doubling its brackets", async () => {
  // Given: settings on a wildcard bind, read from a page opened at http://[::1]:3000/.
  const fetcher: typeof fetch = async (input, init) => {
    const request = new Request(input, init)
    if (new URL(request.url).pathname === "/api/readiness") return Response.json({ status: "ready", checks: [] })
    if (request.method === "PUT") return Response.json({ ...testOnlySettings, version: 4, server: { host: "0.0.0.0", port: 4555 } })
    return Response.json(testOnlySettings)
  }
  const apiClient = createApiClient({ fetcher, onUnauthorized: () => undefined })
  vi.stubGlobal("location", { ...window.location, protocol: "http:", hostname: "[::1]" })
  try {
    render(<SettingsPage apiClient={apiClient} />)

    // When: only the port changes.
    fireEvent.change(await screen.findByLabelText("Server port"), { target: { value: "4555" } })
    fireEvent.click(screen.getByRole("button", { name: "Save and apply settings" }))

    // Then: the reconnect link keeps the single pair of brackets the page address already has.
    expect(await screen.findByRole("link", { name: /open Controller at the new address/i })).toHaveAttribute("href", "http://[::1]:4555/")
  } finally {
    vi.unstubAllGlobals()
  }
})

it("locks every settings field while a save is in flight", async () => {
  // Given: a save whose PUT stays pending.
  let finishPut!: (response: Response) => void
  const apiClient = createApiClient({ onUnauthorized: () => undefined, fetcher: async (input, init) => {
    const request = new Request(input, init)
    if (new URL(request.url).pathname === "/api/readiness") return Response.json({ status: "ready", checks: [] })
    if (request.method === "PUT") return new Promise<Response>((resolve) => { finishPut = resolve })
    return Response.json(testOnlySettings)
  } })
  render(<SettingsPage apiClient={apiClient} />)
  fireEvent.change(await screen.findByLabelText("Server port"), { target: { value: "4555" } })
  fireEvent.click(screen.getByRole("button", { name: "Save and apply settings" }))
  await waitFor(() => expect(finishPut).toBeTypeOf("function"))

  // Then: no field accepts an edit that the saved response would replace.
  const form = screen.getByLabelText("Server port").closest("form")
  if (form === null) throw new Error("expected the settings form")
  const controls = [...form.querySelectorAll("input, textarea")]
  expect(controls.length).toBeGreaterThan(15)
  for (const control of controls) expect(control).toBeDisabled()

  // And: the saved settings unlock them again.
  await act(async () => finishPut(Response.json({ ...testOnlySettings, version: 4, server: { ...testOnlySettings.server, port: 4555 } })))
  await waitFor(() => expect(screen.getByLabelText("Server port")).toBeEnabled())
  expect(screen.getByLabelText("Server port")).toHaveValue(4555)
  expect(screen.getByLabelText(/^Relay URLs/)).toBeEnabled()
})

// A restarted Controller may report a version lower than or equal to the one this tab holds.
function restartableController(initial: SettingsResponse) {
  const state = { remote: initial, updates: [] as ReturnType<typeof settingsUpdateRequestSchema.parse>[] }
  const apiClient = createApiClient({ onUnauthorized: () => undefined, fetcher: async (input, init) => {
    const request = new Request(input, init)
    if (new URL(request.url).pathname === "/api/readiness") return Response.json({ status: "ready", checks: [] })
    if (request.method === "PUT") {
      const update = settingsUpdateRequestSchema.parse(await request.json())
      state.updates.push(update)
      if (update.version !== state.remote.version) {
        return Response.json({ error: { code: "conflict", message: "settings changed since they were read", retryable: false, field_errors: [] } }, { status: 409 })
      }
      state.remote = { ...state.remote, version: state.remote.version + 1, server: update.server, timeouts: update.timeouts }
    }
    return Response.json(state.remote)
  } })
  return { apiClient, state }
}

it("recovers when a restarted Controller reports a lower settings version", async () => {
  // Given: a tab holding version 1 with an unsaved port edit.
  const { apiClient, state } = restartableController({ ...testOnlySettings, version: 1 })
  render(<SettingsPage apiClient={apiClient} />)
  fireEvent.change(await screen.findByLabelText("Server port"), { target: { value: "4555" } })

  // When: the Controller restarted at version 0 with a timeout edited on disk, and the save is refused.
  state.remote = { ...testOnlySettings, version: 0, timeouts: { ...testOnlySettings.timeouts, health_seconds: 20 } }
  fireEvent.click(screen.getByRole("button", { name: "Save and apply settings" }))
  await waitFor(() => expect(screen.getByLabelText("Health timeout seconds")).toHaveValue(20))

  // Then: the reloaded version 0 is used, so the next save keeps the edit and the on-disk value.
  expect(screen.getByLabelText("Server port")).toHaveValue(4555)
  await waitFor(() => expect(screen.getByRole("button", { name: "Save and apply settings" })).toBeEnabled())
  fireEvent.click(screen.getByRole("button", { name: "Save and apply settings" }))
  await waitFor(() => expect(state.updates).toHaveLength(2))
  expect(state.updates[0]?.version).toBe(1)
  expect(state.updates[1]).toMatchObject({ version: 0, server: { port: 4555 }, timeouts: { health_seconds: 20 } })
  await waitFor(() => expect(screen.getByText("Settings saved and applied")).toBeInTheDocument())
})

it("refreshes untouched fields when a restarted Controller reports the same settings version", async () => {
  // Given: a tab holding version 0 with an unsaved port edit.
  const { apiClient, state } = restartableController({ ...testOnlySettings, version: 0 })
  render(<SettingsPage apiClient={apiClient} />)
  fireEvent.change(await screen.findByLabelText("Server port"), { target: { value: "4555" } })

  // When: the Controller restarted at version 0 with a timeout edited on disk, and the event stream reconnects.
  state.remote = { ...testOnlySettings, version: 0, timeouts: { ...testOnlySettings.timeouts, health_seconds: 20 } }
  act(() => appInvalidationStore.invalidate("reconnect"))

  // Then: the untouched field shows the value on disk, the edit stays, and a save does not undo the disk edit.
  await waitFor(() => expect(screen.getByLabelText("Health timeout seconds")).toHaveValue(20))
  expect(screen.getByLabelText("Server port")).toHaveValue(4555)
  expect(screen.getByText(/Your unsaved edits are preserved/)).toBeInTheDocument()
  await waitFor(() => expect(screen.getByRole("button", { name: "Save and apply settings" })).toBeEnabled())
  fireEvent.click(screen.getByRole("button", { name: "Save and apply settings" }))
  await waitFor(() => expect(state.updates).toHaveLength(1))
  expect(state.updates[0]).toMatchObject({ version: 0, server: { port: 4555 }, timeouts: { health_seconds: 20 } })
})
