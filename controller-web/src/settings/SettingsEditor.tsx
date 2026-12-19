import { RotateCcw } from "lucide-react"
import { useEffect, useRef, useState } from "react"

import { CheckField, Field, TextAreaField } from "../ui/Field"

import type { ApiClientError } from "../api/client"
import { MAX_DURATION_SECONDS, type SettingsResponse, type SettingsUpdateRequest, settingsUpdateRequestSchema } from "../api/settingsSchemas"

type SettingsEditorProps = {
  readonly settings: SettingsResponse
  /** Changes with every Controller answer, never with the optimistic scheduler delta. */
  readonly revision: number
  readonly actionError: ApiClientError | null
  /** A request that returns new settings is in flight; an edit now would be lost. */
  readonly saving: boolean
  readonly onSave: (request: SettingsUpdateRequest) => Promise<boolean>
}

type SettingsFields = {
  readonly dataRoot: string
  readonly cacheRoot: string
  readonly serverHost: string
  readonly serverPort: string
  readonly secureCookie: boolean
  readonly sessionAbsolute: string
  readonly sessionIdle: string
  readonly defaultSlots: string
  readonly prefetch: string
  readonly uploads: string
  readonly downloads: string
  readonly health: string
  readonly poll: string
  readonly transfer: string
  readonly retryInitial: string
  readonly retryMaximum: string
  readonly retryAttempts: string
  readonly relayUrls: string
  readonly usePublicRelays: boolean
}

const settingsFieldOrder = [
  "dataRoot",
  "cacheRoot",
  "serverHost",
  "serverPort",
  "sessionAbsolute",
  "sessionIdle",
  "secureCookie",
  "defaultSlots",
  "prefetch",
  "uploads",
  "downloads",
  "health",
  "poll",
  "transfer",
  "retryInitial",
  "retryMaximum",
  "retryAttempts",
  "relayUrls",
] as const satisfies readonly (keyof SettingsFields)[]
const settingsFieldNames = {
  dataRoot: "data_root", cacheRoot: "cache_root",
  serverHost: "host", serverPort: "port", secureCookie: "secure_cookie", sessionAbsolute: "session_absolute_seconds", sessionIdle: "session_idle_seconds",
  defaultSlots: "default_compute_slots", prefetch: "prefetch_per_worker", uploads: "max_concurrent_uploads", downloads: "max_concurrent_downloads",
  health: "health_seconds", poll: "poll_seconds", transfer: "transfer_seconds", retryInitial: "initial_seconds", retryMaximum: "maximum_seconds", retryAttempts: "max_attempts",
  relayUrls: "relay_urls", usePublicRelays: "use_public_relays",
} as const satisfies Record<keyof SettingsFields, string>

export const settingsFormId = "settings-editor-form"

export function SettingsEditor({ settings, revision, actionError, saving, onSave }: SettingsEditorProps) {
  const formRef = useRef<HTMLFormElement>(null)
  const [baseline, setBaseline] = useState(settings)
  const [baselineRevision, setBaselineRevision] = useState(revision)
  const [remoteChange, setRemoteChange] = useState(false)
  const [fields, setFields] = useState<SettingsFields>(() => fieldsFrom(settings))
  const [fieldErrors, setFieldErrors] = useState<Partial<Record<keyof SettingsFields, string>>>({})

  // Reconcile with each Controller answer, not the optimistic scheduler delta,
  // when it differs from the settings this form started from: a new version, or
  // the same version with other values, as a restarted Controller reports after
  // its file was edited. The version alone cannot tell, because it restarts with
  // the Controller. Preserve dirty fields and refresh untouched ones without
  // remounting focused inputs.
  if (revision !== baselineRevision) {
    setBaselineRevision(revision)
    const previous = fieldsFrom(baseline)
    const incoming = fieldsFrom(settings)
    const keys = Object.keys(fields) as (keyof SettingsFields)[]
    if (settings.version !== baseline.version || keys.some((key) => previous[key] !== incoming[key])) {
      const dirty = keys.filter((key) => fields[key] !== previous[key])
      setFields({ ...incoming, ...Object.fromEntries(dirty.map((key) => [key, fields[key]])) })
      setBaseline(settings)
      setRemoteChange(remoteChange || dirty.length > 0)
    }
  }

  function focusFirstError(errors: Partial<Record<keyof SettingsFields, string>>): void {
    const firstInvalidField = settingsFieldOrder.find((field) => errors[field] !== undefined)
    if (firstInvalidField === undefined) return
    const input = formRef.current?.elements.namedItem(settingsFieldNames[firstInvalidField])
    if (input instanceof HTMLInputElement || input instanceof HTMLTextAreaElement) input.focus()
  }

  useEffect(() => {
    const errors = serverFieldErrors(actionError)
    const firstInvalidField = settingsFieldOrder.find((field) => errors[field] !== undefined)
    if (firstInvalidField === undefined) return
    const input = formRef.current?.elements.namedItem(settingsFieldNames[firstInvalidField])
    if (input instanceof HTMLInputElement || input instanceof HTMLTextAreaElement) input.focus()
  }, [actionError])

  async function submit(): Promise<void> {
    const parsed = settingsUpdateRequestSchema.safeParse({
      version: settings.version,
      paths: {
        data_root: fields.dataRoot.trim(),
        cache_root: fields.cacheRoot.trim(),
      },
      server: {
        host: fields.serverHost.trim(),
        port: parseStrictInt(fields.serverPort),
      },
      auth: {
        secure_cookie: fields.secureCookie,
        session_absolute_seconds: parseStrictInt(fields.sessionAbsolute),
        session_idle_seconds: parseStrictInt(fields.sessionIdle),
      },
      scheduler: {
        paused: settings.scheduler.paused,
        default_compute_slots: parseStrictInt(fields.defaultSlots),
        prefetch_per_worker: parseStrictInt(fields.prefetch),
        max_concurrent_uploads: parseStrictInt(fields.uploads),
        max_concurrent_downloads: parseStrictInt(fields.downloads),
      },
      timeouts: {
        health_seconds: parseStrictInt(fields.health),
        poll_seconds: parseStrictInt(fields.poll),
        transfer_seconds: parseStrictInt(fields.transfer),
      },
      retry: {
        initial_seconds: parseStrictInt(fields.retryInitial),
        maximum_seconds: parseStrictInt(fields.retryMaximum),
        max_attempts: parseStrictInt(fields.retryAttempts),
      },
      iroh: {
        relay_urls: relayLines(fields.relayUrls),
        // Ignored without self-hosted relays; keep the saved file free of it.
        use_public_relays: fields.usePublicRelays && relayLines(fields.relayUrls).length > 0,
      },
    })
    const errors: Partial<Record<keyof SettingsFields, string>> = {}
    if (!parsed.success) {
      for (const issue of parsed.error.issues) {
        const field = fieldForPath(issue.path.map(String))
        // parseStrictInt turns a blank or non-integer entry into NaN.
        if (field !== null) errors[field] = issue.code === "invalid_type" && issue.expected === "number" ? "Enter a whole number." : issue.message
      }
    }
    if (fields.secureCookie && !settings.secure_cookie && window.location.protocol === "http:") {
      errors.secureCookie = "Cannot enable secure session cookies over plain HTTP. Open the Controller over HTTPS first."
    }
    if (!parsed.success || Object.keys(errors).length > 0) {
      setFieldErrors(errors)
      focusFirstError(errors)
      return
    }
    setFieldErrors({})
    await onSave(parsed.data)
  }

  const serverErrors = serverFieldErrors(actionError)
  return (
    <form ref={formRef} id={settingsFormId} className="settings-editor" noValidate onSubmit={(event) => { event.preventDefault(); void submit() }}>
      <nav className="settings-nav" aria-label="Settings sections">
        {sectionIndex.map(({ id, title }) => <a key={id} href={`#${id}`}>{title}</a>)}
      </nav>

      <div className="settings-sections">
        {remoteChange && <p className="alert" role="status">Settings changed on the Controller. Your unsaved edits are preserved; other fields reflect the latest settings. Review before saving: your edited values will replace the current values on the Controller.</p>}
        <SettingsSection id="settings-paths" title="Paths" layout="stack">
          {/* The pending restart leads the section: it is the state that explains why the scheduler controls are locked. */}
          {!settings.restart_required ? null : (
            <p className="settings-notice">
              <RotateCcw size={13} aria-hidden="true" />
              <span>Restart the Controller to activate these paths. The scheduler remains paused until restart.</span>
            </p>
          )}
          <TextField disabled={saving} label="Data root" name="data_root" value={fields.dataRoot} error={fieldErrors.dataRoot ?? serverErrors.dataRoot} onChange={(dataRoot) => setFields({ ...fields, dataRoot })} />
          <TextField disabled={saving} label="Cache root" name="cache_root" value={fields.cacheRoot} error={fieldErrors.cacheRoot ?? serverErrors.cacheRoot} onChange={(cacheRoot) => setFields({ ...fields, cacheRoot })} />
        </SettingsSection>
        <SettingsSection id="settings-server" title="Server binding">
          <TextField disabled={saving} label="Server host" name="host" value={fields.serverHost} error={fieldErrors.serverHost ?? serverErrors.serverHost} onChange={(serverHost) => setFields({ ...fields, serverHost })} />
          <NumberField disabled={saving} label="Server port" name="port" value={fields.serverPort} min={1} max={65_535} error={fieldErrors.serverPort ?? serverErrors.serverPort} onChange={(serverPort) => setFields({ ...fields, serverPort })} />
        </SettingsSection>
        <SettingsSection id="settings-auth" title="Authentication policy">
          <NumberField disabled={saving} label="Absolute session seconds" name="session_absolute_seconds" value={fields.sessionAbsolute} min={1} max={MAX_DURATION_SECONDS} error={fieldErrors.sessionAbsolute ?? serverErrors.sessionAbsolute} onChange={(sessionAbsolute) => setFields({ ...fields, sessionAbsolute })} />
          <NumberField disabled={saving} label="Idle session seconds" name="session_idle_seconds" value={fields.sessionIdle} min={1} max={MAX_DURATION_SECONDS} error={fieldErrors.sessionIdle ?? serverErrors.sessionIdle} onChange={(sessionIdle) => setFields({ ...fields, sessionIdle })} />
          <div className="settings-span-2">
            <CheckField
              id="settings-secure_cookie"
              name="secure_cookie"
              label="Require secure session cookie"
              checked={fields.secureCookie}
              disabled={saving}
              error={fieldErrors.secureCookie ?? serverErrors.secureCookie}
              onChange={(secureCookie) => {
                setFields({ ...fields, secureCookie })
                if (!secureCookie && fieldErrors.secureCookie !== undefined) {
                  setFieldErrors((current) => {
                    const next = { ...current }
                    delete next.secureCookie
                    return next
                  })
                }
              }}
            />
          </div>
        </SettingsSection>
        <SettingsSection id="settings-scheduler" title="Scheduler capacity">
          <NumberField disabled={saving} label="Default compute slots" name="default_compute_slots" value={fields.defaultSlots} min={1} max={65_535} error={fieldErrors.defaultSlots ?? serverErrors.defaultSlots} onChange={(defaultSlots) => setFields({ ...fields, defaultSlots })} />
          <NumberField disabled={saving} label="Prefetch per worker" name="prefetch_per_worker" value={fields.prefetch} min={0} max={65_535} error={fieldErrors.prefetch ?? serverErrors.prefetch} onChange={(prefetch) => setFields({ ...fields, prefetch })} />
          <NumberField disabled={saving} label="Concurrent uploads" name="max_concurrent_uploads" value={fields.uploads} min={1} max={65_535} error={fieldErrors.uploads ?? serverErrors.uploads} onChange={(uploads) => setFields({ ...fields, uploads })} />
          <NumberField disabled={saving} label="Concurrent downloads" name="max_concurrent_downloads" value={fields.downloads} min={1} max={65_535} error={fieldErrors.downloads ?? serverErrors.downloads} onChange={(downloads) => setFields({ ...fields, downloads })} />
        </SettingsSection>
        <SettingsSection id="settings-timeouts" title="Timeouts">
          <NumberField disabled={saving} label="Health timeout seconds" name="health_seconds" value={fields.health} min={1} max={MAX_DURATION_SECONDS} error={fieldErrors.health ?? serverErrors.health} onChange={(health) => setFields({ ...fields, health })} />
          <NumberField disabled={saving} label="Poll timeout seconds" name="poll_seconds" value={fields.poll} min={1} max={MAX_DURATION_SECONDS} error={fieldErrors.poll ?? serverErrors.poll} onChange={(poll) => setFields({ ...fields, poll })} />
          <NumberField disabled={saving} label="Transfer timeout seconds" name="transfer_seconds" value={fields.transfer} min={1} max={MAX_DURATION_SECONDS} error={fieldErrors.transfer ?? serverErrors.transfer} onChange={(transfer) => setFields({ ...fields, transfer })} />
        </SettingsSection>
        <SettingsSection id="settings-retry" title="Retry policy">
          <NumberField disabled={saving} label="Initial retry seconds" name="initial_seconds" value={fields.retryInitial} min={1} max={MAX_DURATION_SECONDS} error={fieldErrors.retryInitial ?? serverErrors.retryInitial} onChange={(retryInitial) => setFields({ ...fields, retryInitial })} />
          <NumberField disabled={saving} label="Maximum retry seconds" name="maximum_seconds" value={fields.retryMaximum} min={1} max={MAX_DURATION_SECONDS} error={fieldErrors.retryMaximum ?? serverErrors.retryMaximum} onChange={(retryMaximum) => setFields({ ...fields, retryMaximum })} />
          <NumberField disabled={saving} label="Maximum retry attempts" name="max_attempts" value={fields.retryAttempts} min={1} max={4_294_967_295} error={fieldErrors.retryAttempts ?? serverErrors.retryAttempts} onChange={(retryAttempts) => setFields({ ...fields, retryAttempts })} />
        </SettingsSection>
        <SettingsSection id="settings-iroh" title="iroh relays" layout="stack">
          {!settings.iroh.restart_required ? null : (
            <p className="settings-notice">
              <RotateCcw size={13} aria-hidden="true" />
              <span>Restart the Controller to connect through the saved relays. Workers keep their current connections until then.</span>
            </p>
          )}
          <TextAreaField
            id="settings-relay_urls"
            label="Relay URLs"
            name="relay_urls"
            rows={3}
            spellCheck={false}
            value={fields.relayUrls}
            disabled={saving}
            hint="One URL per line. Leave empty to use the public iroh relays. Workers must list the same relays. Applies after the Controller restarts."
            error={fieldErrors.relayUrls ?? serverErrors.relayUrls}
            onChange={(event) => setFields({ ...fields, relayUrls: event.currentTarget.value })}
          />
          <CheckField
            id="settings-use_public_relays"
            name="use_public_relays"
            label="Also use the public iroh relays"
            hint="Chosen by latency alongside your relays, not kept as a standby. Workers must make the same choice."
            checked={fields.usePublicRelays}
            disabled={saving || relayLines(fields.relayUrls).length === 0}
            onChange={(usePublicRelays) => setFields({ ...fields, usePublicRelays })}
          />
        </SettingsSection>
      </div>

    </form>
  )
}

const sectionIndex = [
  { id: "settings-paths", title: "Paths" },
  { id: "settings-server", title: "Server binding" },
  { id: "settings-auth", title: "Authentication" },
  { id: "settings-scheduler", title: "Scheduler" },
  { id: "settings-timeouts", title: "Timeouts" },
  { id: "settings-retry", title: "Retry policy" },
  { id: "settings-iroh", title: "iroh relays" },
] as const

type NumberFieldProps = { readonly label: string; readonly name: string; readonly value: string; readonly min: number; readonly max?: number; readonly disabled: boolean; readonly error: string | undefined; readonly onChange: (value: string) => void }

type TextFieldProps = { readonly label: string; readonly name: string; readonly value: string; readonly disabled: boolean; readonly error: string | undefined; readonly onChange: (value: string) => void }

function TextField(props: TextFieldProps) {
  return (
    <Field
      id={`settings-${props.name}`}
      label={props.label}
      name={props.name}
      type="text"
      spellCheck={false}
      value={props.value}
      disabled={props.disabled}
      error={props.error}
      onChange={(event) => props.onChange(event.currentTarget.value)}
    />
  )
}

function NumberField(props: NumberFieldProps) {
  return (
    <Field
      id={`settings-${props.name}`}
      label={props.label}
      name={props.name}
      type="number"
      inputMode="numeric"
      min={props.min}
      max={props.max}
      value={props.value}
      disabled={props.disabled}
      error={props.error}
      onChange={(event) => props.onChange(event.currentTarget.value)}
    />
  )
}

/*
 * Numeric runtime values tile into the shared grid; a stack is for the sections
 * whose values are long strings and need the full row to stay readable.
 */
type SettingsSectionProps = {
  readonly id: string
  readonly title: string
  readonly layout?: "grid" | "stack"
  readonly children: React.ReactNode
}

function SettingsSection({ id, title, layout = "grid", children }: SettingsSectionProps) {
  return (
    <section id={id} className="operation-section" aria-label={title}>
      <header className="section-head"><h2>{title}</h2></header>
      <div className={layout === "stack" ? "settings-paths" : "settings-grid"}>{children}</div>
    </section>
  )
}

function fieldsFrom(settings: SettingsResponse): SettingsFields {
  return {
    dataRoot: settings.paths.data_root, cacheRoot: settings.paths.cache_root,
    serverHost: settings.server.host, serverPort: String(settings.server.port), secureCookie: settings.secure_cookie,
    sessionAbsolute: String(settings.session_absolute_seconds), sessionIdle: String(settings.session_idle_seconds),
    defaultSlots: String(settings.scheduler.default_compute_slots), prefetch: String(settings.scheduler.prefetch_per_worker),
    uploads: String(settings.scheduler.max_concurrent_uploads), downloads: String(settings.scheduler.max_concurrent_downloads),
    health: String(settings.timeouts.health_seconds), poll: String(settings.timeouts.poll_seconds), transfer: String(settings.timeouts.transfer_seconds),
    retryInitial: String(settings.retry.initial_seconds), retryMaximum: String(settings.retry.maximum_seconds), retryAttempts: String(settings.retry.max_attempts),
    relayUrls: settings.iroh.relay_urls.join("\n"), usePublicRelays: settings.iroh.use_public_relays,
  }
}

function parseStrictInt(raw: string): number {
  const trimmed = raw.trim()
  return /^\d+$/.test(trimmed) ? Number(trimmed) : Number.NaN
}

function relayLines(text: string): string[] {
  return text.split("\n").map((line) => line.trim()).filter((line) => line !== "")
}

function fieldForPath(path: readonly string[]): keyof SettingsFields | null {
  // List items report their index last; the list names the field.
  const field = path.filter((segment) => !/^\d+$/.test(segment)).at(-1)
  if (field === "data_root" || field === "paths") return "dataRoot"
  if (field === "cache_root") return "cacheRoot"
  if (field === "host" || field === "server") return "serverHost"
  if (field === "port") return "serverPort"
  if (field === "session_absolute_seconds") return "sessionAbsolute"
  if (field === "session_idle_seconds" || field === "auth") return "sessionIdle"
  if (field === "secure_cookie") return "secureCookie"
  if (field === "default_compute_slots") return "defaultSlots"
  if (field === "prefetch_per_worker") return "prefetch"
  if (field === "max_concurrent_uploads") return "uploads"
  if (field === "max_concurrent_downloads") return "downloads"
  if (field === "health_seconds") return "health"
  if (field === "poll_seconds") return "poll"
  if (field === "transfer_seconds") return "transfer"
  if (field === "initial_seconds") return "retryInitial"
  if (field === "maximum_seconds") return "retryMaximum"
  if (field === "max_attempts") return "retryAttempts"
  if (field === "iroh" || field === "relay_urls") return "relayUrls"
  return null
}

function serverFieldErrors(error: ApiClientError | null): Partial<Record<keyof SettingsFields, string>> {
  const result: Partial<Record<keyof SettingsFields, string>> = {}
  for (const fieldError of error?.fieldErrors ?? []) {
    const field = fieldForPath(fieldError.field.split("."))
    if (field !== null) result[field] = fieldError.message
    if (fieldError.field === "retry") result.retryInitial = fieldError.message
  }
  return result
}
