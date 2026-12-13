import type { Page, Route } from "@playwright/test"
import { z } from "zod"

import { type SettingsResponse, settingsUpdateRequestSchema } from "../../src/api/settingsSchemas"
import { type Worker, workerCreateRequestSchema, workerUpdateRequestSchema } from "../../src/api/workerSchemas"
import { dispatchEvent } from "./tasks-fixtures"

const settingsVersionRequestSchema = z.object({ version: z.number().int().nonnegative() }).strict()

const session = {
  id: "550e8400-e29b-41d4-a716-446655440000",
  authenticated: true,
  method: "session",
  expires_at: "2030-01-01T00:00:00Z",
  idle_expires_at: "2030-01-01T00:00:00Z",
} as const

export const workerTemplate: Worker = {
  id: "d2719a65-16d5-4e97-a756-d8f782769144",
  version: 4,
  name: "render-east",
  api_url: "http://worker-east.test:3000",
  enabled: true,
  online: false,
  compute_slots: 4,
  capabilities: { workflows: [{ name: "anime-2x", kind: "workflow" }], invalid_workflows: [], refreshed_at: "2026-09-03T10:00:00Z" },
  capacity: {
    used_slots: 2,
    available_slots: 2,
    assigned_tasks: 3,
    staged_tasks: 1,
    processing_tasks: 2,
    active_uploads: 1,
    active_downloads: 0,
    progress: null,
  },
  last_seen_at: "2026-09-03T10:02:00Z",
  last_assigned_at: "2026-09-03T10:01:00Z",
  created_at: "2026-09-01T08:00:00Z",
  updated_at: "2026-09-03T10:02:00Z",
  last_error: "health probe timed out",
}

export const settingsTemplate: SettingsResponse = {
  version: 7,
  paths: {
    data_root: "/var/lib/videnoa",
    cache_root: "/mnt/media/.videnoa-cache",
  },
  restart_required: false,
  server: { host: "127.0.0.1", port: 4173 },
  secure_cookie: true,
  session_absolute_seconds: 86_400,
  session_idle_seconds: 3_600,
  scheduler: {
    paused: false,
    default_compute_slots: 4,
    prefetch_per_worker: 2,
    max_concurrent_uploads: 2,
    max_concurrent_downloads: 3,
  },
  timeouts: { health_seconds: 15, poll_seconds: 5, transfer_seconds: 300 },
  retry: { initial_seconds: 2, maximum_seconds: 30, max_attempts: 4 },
  iroh: { relay_urls: [], use_public_relays: false, restart_required: false },
}

const readiness = {
  status: "ready",
  checks: [
    { name: "persistence", ready: true, message: null },
    { name: "scheduler", ready: true, message: null },
  ],
} as const

async function json(route: Route, body: unknown, status = 200, headers: Record<string, string> = {}): Promise<void> {
  await route.fulfill({ status, contentType: "application/json", headers, body: JSON.stringify(body) })
}

export type OperationalApi = {
  readonly journal: readonly string[]
  readonly allowNextWorkerDelete: () => void
  readonly degradeNextSettingsSave: () => void
  readonly holdNextSettingsRead: () => () => void
  readonly staleNextSettingsSave: () => void
  readonly staleNextWorkerUpdate: () => void
  readonly unauthenticateNextMutation: () => void
}

export async function dispatchWorkerUpdate(page: Page, worker: Worker): Promise<void> {
  await dispatchEvent(page, "worker_updated", {
    type: "worker_updated",
    data: { event_id: "550e8400-e29b-41d4-a716-446655440009", worker },
  })
}

export async function dispatchSchedulerUpdate(page: Page, scheduler: SettingsResponse["scheduler"]): Promise<void> {
  await dispatchEvent(page, "scheduler_updated", {
    type: "scheduler_updated",
    data: { event_id: "550e8400-e29b-41d4-a716-44665544000a", scheduler },
  })
}

export async function installOperationalReadRoutes(page: Page): Promise<void> {
  await page.route("**/api/about", async (route) =>
    json(route, { name: "Videnoa Controller", version: "0.0.0-test", source_url: "https://github.com/ControlNet/videnoa" }))
  await page.route("**/api/workers", async (route) => json(route, { items: [workerTemplate], total: 1 }))
  await page.route("**/api/settings", async (route) => json(route, settingsTemplate))
  await page.route("**/api/readiness", async (route) => json(route, readiness))
}

export async function installOperationalApi(page: Page): Promise<OperationalApi> {
  const journal: string[] = []
  let workers = [workerTemplate]
  let settings = settingsTemplate
  let settingsSaveIsDegraded = false
  let settingsSaveIsStale = false
  const settingsReadGate: { promise: Promise<void> | null; resolve: (() => void) | null } = { promise: null, resolve: null }
  let workerUpdateIsStale = false
  let mutationIsUnauthorized = false
  let workerDeleteIsAllowed = false

  await page.route("**/api/events", async (route) => {
    await route.fulfill({ status: 200, contentType: "text/event-stream", body: "" })
  })
  await page.route("**/api/auth/setup", async (route) => json(route, { initialized: true }))
  await page.route("**/api/auth/session", async (route) => json(route, session, 200, { "x-csrf-token": "session-proof" }))
  await page.route("**/api/about", async (route) =>
    json(route, { name: "Videnoa Controller", version: "0.0.0-test", source_url: "https://github.com/ControlNet/videnoa" }))
  await page.route("**/api/readiness", async (route) => json(route, readiness))
  await page.route("**/api/workers", async (route) => {
    if (route.request().method() === "GET") {
      journal.push("workers:get")
      await json(route, { items: workers, total: workers.length })
      return
    }
    const request = workerCreateRequestSchema.parse(await route.request().postDataJSON())
    journal.push(`create:${request.name}:${request.compute_slots}`)
    if (workers.some((worker) => worker.name === request.name)) {
      await json(route, { error: { code: "conflict", message: "worker name is already registered", retryable: false, field_errors: [] } }, 409)
      return
    }
    if (workers.some((worker) => worker.api_url === request.api_url)) {
      await json(route, { error: { code: "conflict", message: "worker API URL is already registered", retryable: false, field_errors: [] } }, 409)
      return
    }
    const created = { ...workerTemplate, id: "7a43d6b5-4396-4d48-9d3c-f84885bf42a8", version: 1, ...request, api_url: request.api_url, online: false, capacity: { ...workerTemplate.capacity, used_slots: 0, available_slots: request.compute_slots, assigned_tasks: 0, staged_tasks: 0, processing_tasks: 0, active_uploads: 0 }, last_seen_at: null, last_assigned_at: null, last_error: null }
    workers = [...workers, created]
    await json(route, created, 201)
  })
  await page.route("**/api/workers/**", async (route) => {
    const url = new URL(route.request().url())
    const id = url.pathname.split("/")[3] ?? ""
    if (mutationIsUnauthorized) {
      mutationIsUnauthorized = false
      journal.push(`unauthorized:${route.request().method()}:${url.pathname}`)
      await json(route, { error: "unauthorized" }, 401)
      return
    }
    const worker = workers.find((candidate) => candidate.id === id)
    if (worker === undefined) {
      await json(route, { error: { code: "not_found", message: "worker was not found", retryable: false, field_errors: [] } }, 404)
      return
    }
    if (route.request().method() === "DELETE") {
      journal.push(`delete:${id}:v${url.searchParams.get("version") ?? "missing"}`)
      if (workerDeleteIsAllowed) {
        workerDeleteIsAllowed = false
        workers = workers.filter((candidate) => candidate.id !== id)
        await json(route, { worker_id: id, deleted: true })
        return
      }
      await json(route, { error: { code: "conflict", message: "worker still has unfinished tasks", retryable: false, field_errors: [] } }, 409)
      return
    }
    if (url.pathname.endsWith("/enable") || url.pathname.endsWith("/disable")) {
      const enabled = url.pathname.endsWith("/enable")
      journal.push(`${enabled ? "enable" : "disable"}:${id}`)
      const updated = { ...worker, version: worker.version + 1, enabled }
      workers = workers.map((candidate) => candidate.id === id ? updated : candidate)
      await json(route, updated)
      return
    }
    const request = workerUpdateRequestSchema.parse(await route.request().postDataJSON())
    journal.push(`update:${id}:v${request.version}:${request.compute_slots}`)
    if (workerUpdateIsStale) {
      workerUpdateIsStale = false
      const external = { ...worker, version: worker.version + 1 }
      workers = workers.map((candidate) => candidate.id === id ? external : candidate)
      await json(route, { error: { code: "conflict", message: "worker changed since it was read", retryable: false, field_errors: [] } }, 409)
      return
    }
    if (request.version !== worker.version) {
      await json(route, { error: { code: "conflict", message: "worker changed since it was read", retryable: false, field_errors: [] } }, 409)
      return
    }
    if (request.compute_slots < worker.capacity.used_slots) {
      await json(route, { error: { code: "conflict", message: "worker capacity is below durable usage", retryable: false, field_errors: [] } }, 409)
      return
    }
    const updated = { ...worker, ...request, version: worker.version + 1 }
    workers = workers.map((candidate) => candidate.id === id ? updated : candidate)
    await json(route, updated)
  })
  await page.route("**/api/settings", async (route) => {
    if (route.request().method() === "GET") {
      journal.push("settings:get")
      const pendingRead = settingsReadGate.promise
      settingsReadGate.promise = null
      if (pendingRead !== null) await pendingRead
      await json(route, settings)
      return
    }
    const request = settingsUpdateRequestSchema.parse(await route.request().postDataJSON())
    journal.push(`settings:v${request.version}:uploads${request.scheduler.max_concurrent_uploads}`)
    if (settingsSaveIsStale) {
      settingsSaveIsStale = false
      settings = { ...settings, version: settings.version + 1 }
      await json(route, { error: { code: "conflict", message: "settings changed since they were read", retryable: false, field_errors: [] } }, 409)
      return
    }
    if (request.version !== settings.version) {
      await json(route, { error: { code: "conflict", message: "settings changed since they were read", retryable: false, field_errors: [] } }, 409)
      return
    }
    settings = {
      ...settings,
      version: settings.version + 1,
      paths: request.paths,
      restart_required: request.paths.data_root !== settingsTemplate.paths.data_root
        || request.paths.cache_root !== settingsTemplate.paths.cache_root,
      server: request.server,
      secure_cookie: request.auth.secure_cookie,
      session_absolute_seconds: request.auth.session_absolute_seconds,
      session_idle_seconds: request.auth.session_idle_seconds,
      scheduler: request.scheduler,
      timeouts: request.timeouts,
      retry: request.retry,
      iroh: request.iroh === undefined
        ? settings.iroh
        : { ...request.iroh, restart_required: request.iroh.relay_urls.length > 0 },
    }
    if (settingsSaveIsDegraded) {
      settingsSaveIsDegraded = false
      await json(route, { error: { code: "unavailable", message: "settings committed and applied; configuration projection repair is pending", retryable: true, field_errors: [] } }, 503)
      return
    }
    await json(route, settings)
  })
  await page.route("**/api/scheduler/**", async (route) => {
    const paused = new URL(route.request().url()).pathname.endsWith("/pause")
    const request = settingsVersionRequestSchema.parse(await route.request().postDataJSON())
    journal.push(`${paused ? "pause" : "resume"}:v${String(request.version)}`)
    if (request.version !== settings.version) {
      await json(route, { error: { code: "conflict", message: "settings changed since they were read", retryable: false, field_errors: [] } }, 409)
      return
    }
    settings = { ...settings, version: settings.version + 1, scheduler: { ...settings.scheduler, paused } }
    await json(route, settings)
  })
  return {
    journal,
    allowNextWorkerDelete: () => { workerDeleteIsAllowed = true },
    degradeNextSettingsSave: () => { settingsSaveIsDegraded = true },
    holdNextSettingsRead: () => {
      settingsReadGate.promise = new Promise((resolve) => { settingsReadGate.resolve = resolve })
      return () => {
        const resolve = settingsReadGate.resolve
        settingsReadGate.promise = null
        settingsReadGate.resolve = null
        resolve?.()
      }
    },
    staleNextSettingsSave: () => { settingsSaveIsStale = true },
    staleNextWorkerUpdate: () => { workerUpdateIsStale = true },
    unauthenticateNextMutation: () => { mutationIsUnauthorized = true },
  }
}
