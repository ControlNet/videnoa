import { describe, expect, it } from "vitest"

import {
  readinessSchema,
  type SettingsUpdateRequest,
  settingsResponseSchema,
  settingsUpdateRequestSchema,
} from "./settingsSchemas"

const testOnlySettings = {
  version: 3,
  paths: {
    data_root: "/var/lib/videnoa",
    cache_root: "/mnt/media/.videnoa-cache",
  },
  restart_required: false,
  server: { host: "0.0.0.0", port: 3001 },
  secure_cookie: true,
  session_absolute_seconds: 31_536_000,
  session_idle_seconds: 2_592_000,
  scheduler: {
    paused: false,
    default_compute_slots: 2,
    prefetch_per_worker: 1,
    max_concurrent_uploads: 2,
    max_concurrent_downloads: 3,
  },
  timeouts: {
    health_seconds: 15,
    poll_seconds: 5,
    transfer_seconds: 300,
  },
  retry: {
    initial_seconds: 2,
    maximum_seconds: 30,
    max_attempts: 4,
  },
  iroh: { relay_urls: [], use_public_relays: false, restart_required: false },
} as const

describe("settings API schemas", () => {
  it("parses editable path, server, and auth settings", () => {
    // Given: the exact GET /api/settings response.
    // When: it crosses the frontend boundary.
    const parsed = settingsResponseSchema.safeParse(testOnlySettings)

    // Then: every editable configuration group is accepted.
    expect(parsed.success).toBe(true)
  })

  it("accepts startup-valid timeout and retry values in responses", () => {
    // Given: settings loaded from controller.toml within startup validation bounds.
    const startupValid = {
      ...testOnlySettings,
      timeouts: {
        health_seconds: 604_801,
        poll_seconds: 1_000_000,
        transfer_seconds: 2_592_000,
      },
      retry: {
        initial_seconds: 604_801,
        maximum_seconds: 2_592_000,
        max_attempts: 4_294_967_295,
      },
    }

    // When: the GET /api/settings response crosses the frontend boundary.
    const parsed = settingsResponseSchema.safeParse(startupValid)

    // Then: the Settings page can load instead of failing schema validation.
    expect(parsed.success).toBe(true)
  })

  it.each([
    ["zero transfer timeout", { timeouts: { ...testOnlySettings.timeouts, transfer_seconds: 0 } }],
    ["zero max attempts", { retry: { ...testOnlySettings.retry, max_attempts: 0 } }],
    ["max attempts above u32 maximum", { retry: { ...testOnlySettings.retry, max_attempts: 4_294_967_296 } }],
    ["inverted retry delays", { retry: { ...testOnlySettings.retry, initial_seconds: 60, maximum_seconds: 30 } }],
  ])("rejects startup-invalid response %s", (_label, patch) => {
    const parsed = settingsResponseSchema.safeParse({ ...testOnlySettings, ...patch })
    expect(parsed.success).toBe(false)
  })

  it("rejects removed root and password-hash response fields", () => {
    // Given: the prior response shape with fixed media roots and a credential file path.
    const legacy = {
      ...testOnlySettings,
      paths: {
        ...testOnlySettings.paths,
        input_roots: ["/synthetic/input"],
        output_roots: ["/synthetic/output"],
        password_hash_file: "/synthetic/password.phc",
      },
    }

    // When: the obsolete shape crosses the response boundary.
    const parsed = settingsResponseSchema.parse(legacy)

    // Then: the root and hash fields are dropped before they reach the UI.
    expect(parsed.paths).toEqual(testOnlySettings.paths)
  })

  it("still refuses unknown fields in an update it sends", () => {
    const parsed = settingsUpdateRequestSchema.safeParse({
      version: testOnlySettings.version,
      paths: testOnlySettings.paths,
      server: testOnlySettings.server,
      auth: { secure_cookie: true, session_absolute_seconds: 60, session_idle_seconds: 60 },
      scheduler: { ...testOnlySettings.scheduler, added_later: true },
      timeouts: testOnlySettings.timeouts,
      retry: testOnlySettings.retry,
    })

    expect(parsed.success).toBe(false)
  })

  it("accepts exact scheduler, timeout, and retry maxima", () => {
    // Given: a settings update at every server boundary.
    const payload = {
      version: testOnlySettings.version,
      paths: testOnlySettings.paths,
      scheduler: {
        paused: false,
        default_compute_slots: 65_535,
        prefetch_per_worker: 65_535,
        max_concurrent_uploads: 65_535,
        max_concurrent_downloads: 65_535,
      },
      timeouts: { health_seconds: 3_153_600_000, poll_seconds: 3_153_600_000, transfer_seconds: 3_153_600_000 },
      retry: { initial_seconds: 3_153_600_000, maximum_seconds: 3_153_600_000, max_attempts: 4_294_967_295 },
      server: { host: "::", port: 65_535 },
      auth: { secure_cookie: false, session_absolute_seconds: 3_153_600_000, session_idle_seconds: 3_153_600_000 },
    }

    // When: the update is parsed.
    const parsed = settingsUpdateRequestSchema.safeParse(payload)

    // Then: every exact maximum remains submit-capable.
    expect(parsed.success).toBe(true)
  })

  it("accepts http and https iroh relays and an omitted relay section", () => {
    // Given: updates that set self-hosted relays or leave them untouched.
    const base = {
      version: testOnlySettings.version,
      paths: testOnlySettings.paths,
      scheduler: testOnlySettings.scheduler,
      timeouts: testOnlySettings.timeouts,
      retry: testOnlySettings.retry,
      server: testOnlySettings.server,
      auth: { secure_cookie: true, session_absolute_seconds: 60, session_idle_seconds: 60 },
    }

    // When: both shapes are parsed.
    const relays = settingsUpdateRequestSchema.safeParse({ ...base, iroh: { relay_urls: ["https://relay.example.test", "http://10.0.0.5:3340"], use_public_relays: true } })
    const omitted = settingsUpdateRequestSchema.safeParse(base)

    // Then: both are submit-capable.
    expect(relays.success).toBe(true)
    expect(omitted.success).toBe(true)
  })

  type SettingsPatch = Partial<Pick<SettingsUpdateRequest, "paths" | "scheduler" | "timeouts" | "retry" | "server" | "auth" | "iroh">>
  const invalidCases: readonly (readonly [string, SettingsPatch])[] = [
    ["zero upload limit", { scheduler: { ...testOnlySettings.scheduler, max_concurrent_uploads: 0 } }],
    ["excess prefetch", { scheduler: { ...testOnlySettings.scheduler, prefetch_per_worker: 65_536 } }],
    ["zero timeout", { timeouts: { ...testOnlySettings.timeouts, health_seconds: 0 } }],
    ["excess timeout", { timeouts: { ...testOnlySettings.timeouts, transfer_seconds: 3_153_600_001 } }],
    ["zero attempts", { retry: { ...testOnlySettings.retry, max_attempts: 0 } }],
    ["excess attempts", { retry: { ...testOnlySettings.retry, max_attempts: 4_294_967_296 } }],
    ["inverted delay", { retry: { ...testOnlySettings.retry, initial_seconds: 31 } }],
    ["zero server port", { server: { ...testOnlySettings.server, port: 0 } }],
    ["excess server port", { server: { ...testOnlySettings.server, port: 65_536 } }],
    ["blank server host", { server: { ...testOnlySettings.server, host: "" } }],
    ["blank data root", { paths: { ...testOnlySettings.paths, data_root: "" } }],
    ["blank cache root", { paths: { ...testOnlySettings.paths, cache_root: "" } }],
    ["zero absolute session", { auth: { secure_cookie: true, session_absolute_seconds: 0, session_idle_seconds: 1 } }],
    ["excess idle session", { auth: { secure_cookie: true, session_absolute_seconds: 604_800, session_idle_seconds: 604_801 } }],
    ["idle session above absolute", { auth: { secure_cookie: true, session_absolute_seconds: 60, session_idle_seconds: 61 } }],
    ["absolute session over one hundred years", { auth: { secure_cookie: true, session_absolute_seconds: 3_153_600_001, session_idle_seconds: 60 } }],
    ["non-http relay", { iroh: { relay_urls: ["ftp://relay.example.test"], use_public_relays: false } }],
    ["unparseable relay", { iroh: { relay_urls: ["relay.example.test"], use_public_relays: false } }],
  ]

  it.each(invalidCases)("rejects %s", (_case, patch) => {
    // Given: one update value outside the Rust validation contract.
    const payload = {
      version: testOnlySettings.version,
      paths: patch.paths ?? testOnlySettings.paths,
      scheduler: patch.scheduler ?? testOnlySettings.scheduler,
      timeouts: patch.timeouts ?? testOnlySettings.timeouts,
      retry: patch.retry ?? testOnlySettings.retry,
      server: patch.server ?? testOnlySettings.server,
      auth: patch.auth ?? {
        secure_cookie: testOnlySettings.secure_cookie,
        session_absolute_seconds: testOnlySettings.session_absolute_seconds,
        session_idle_seconds: testOnlySettings.session_idle_seconds,
      },
      iroh: patch.iroh,
    }

    // When: the request is checked before submission.
    const parsed = settingsUpdateRequestSchema.safeParse(payload)

    // Then: the invalid mutation stays client-side.
    expect(parsed.success).toBe(false)
  })

  it("parses readiness checks without inventing fixed check names", () => {
    // Given: public readiness data with optional failure detail.
    const payload = {
      status: "not_ready",
      checks: [{ name: "persistence", ready: false, message: "database unavailable" }],
    }

    // When/Then: the open check names and closed readiness state are accepted.
    expect(readinessSchema.safeParse(payload).success).toBe(true)
  })
})
