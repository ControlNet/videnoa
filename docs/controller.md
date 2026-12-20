# Videnoa Controller Operations Guide

This guide covers installation, API use, security, recovery, and distribution
for `videnoa-controller`. Archive users receive the self-contained
[`README-controller.md`](../README-controller.md).

## Architecture and Boundaries

Controller is a GPU-free coordination service with a private working location. It serves the Web UI, validates
task paths, stores task and attempt history, schedules remote work, streams
transfers, and reconciles restarts.

SQLite is authoritative for operational state: the administrator credential, sessions,
tasks, attempts, assignments, idempotency, retry state, and recovery. Runtime
channels and SSE only prompt work or client refetches. They are not a second
queue or history store.

The existing `videnoa` service remains the GPU application. A Controller worker
record names one remote Videnoa HTTP(S) service and its compute capacity.
Controller does not import `videnoa-core`, load models, select GPUs, manage
network mounts, or require CUDA, cuDNN, TensorRT, or ONNX Runtime.

Controller intake is manual Web UI creation or authenticated `POST /api/tasks`.
External automation such as ANI-RSS may call that generic endpoint after making
its own media decision. Controller has no watcher, directory polling,
qBittorrent integration, cron discovery, or rules engine.

## Install and Configure

Run the binary from the directory that will be its workspace:

```bash
./videnoa-controller
```

Windows PowerShell:

```powershell
.\videnoa-controller.exe
```

No root access, system directory, copied configuration, media-root preparation,
or credential file is required. The default listener is `127.0.0.1:3001`.
Controller creates only `./data/controller.toml` and
`./data/controller.sqlite3` on first start. SQLite sidecars and transient
per-task UUID directories may also appear under `./data`.

The optional process overrides are:

```text
videnoa-controller [--host <IP>] [--port <PORT>]
videnoa-controller --help
videnoa-controller --version
```

Environment variables:

| Variable | When | Effect |
|---|---|---|
| `RUST_LOG` | Runtime | Console log filter (stderr). Default `warn,videnoa_controller=info`; an invalid value falls back to the default with a warning. |
| `VIDENOA_CONTROLLER_WEB_PREBUILT` | Build time (`cargo build`) | When set to `1`, the build skips `npm ci` and `npm run build` and embeds the existing `controller-web/dist`, which must already contain `index.html`. The Docker image sets it after building the frontend in its own stage. |

Use [`controller.example.toml`](../controller.example.toml) as a field reference,
not as a required installation step. Raw TOML accepts exactly these sections:

| Section | Fields |
|---|---|
| `server` | `host`, `port` |
| `paths` | `data_root`, `cache_root` |
| `auth` | `secure_cookie`, `session_absolute_seconds`, `session_idle_seconds` |
| `scheduler` | `paused`, `default_compute_slots`, `prefetch_per_worker`, `max_concurrent_uploads`, `max_concurrent_downloads` |
| `timeouts` | `health_seconds`, `poll_seconds`, `transfer_seconds` |
| `retry` | `initial_seconds`, `maximum_seconds`, `max_attempts` |

Unknown fields are rejected. Defaults are loopback port 3001, non-Secure
cookies, 30-day absolute sessions, seven-day idle sessions, one compute slot,
one prefetched task, one upload, one download, health/poll/transfer timeouts of
10/5/300 seconds, retry delays of 1 through 60 seconds, and five attempts.
Both path defaults are `data` relative to the startup working directory.
`DATA ROOT` owns `controller.toml`, SQLite, authentication state, Controller
identity, and migration state. `CACHE ROOT` owns the per-task download and
verification workspaces used before publication. Relative TOML paths resolve
from the startup working directory; Web Settings requires absolute paths.
Active tasks are polled again one second after the previous poll completes.
This cadence is independent of `timeouts.poll_seconds`, which controls the remote
control-request timeout. `timeouts.transfer_seconds` is a transfer inactivity
(stall) timeout. Each non-empty upload body chunk handed to the HTTP transport
resets it; network backpressure eventually stops these updates. Waiting for upload
response headers after the body ends remains bounded. Downloads bound response
header wait and each body-chunk wait independently. The shared upload/download default is 300 seconds (five minutes) without
observable progress. Existing explicit `transfer_seconds` values remain unchanged.
Continuously progressing transfers can run for hours. Transfers do not use the
short poll timeout. Connection/TLS establishment retains its separate connect
bound (`health_seconds` in the runtime timeout mapping). Changed progress is pushed immediately through SSE; unavailable
workers still follow retry backoff. Existing TOML files need no cadence update.

Authenticated API requests renew the seven-day idle deadline, capped at 30 days
from login under the default policy. Session durations have no policy day limit
in Settings; both must be positive integers of at most 3153600000 seconds (one
hundred years), and idle lifetime must not exceed absolute lifetime. Passive SSE checks do not renew it. Existing explicit auth settings
remain unchanged: set `auth.session_absolute_seconds = 2592000` and
`auth.session_idle_seconds = 604800` through Web Settings or the configuration
file (restart after manual edits). Log in again to receive the longer absolute
lifetime; increasing the policy does not extend an existing session's deadline.

`<DATA ROOT>/controller.toml` is the sole persisted Controller configuration source.
Its optional `[iroh]` section (`relay_urls`, `use_public_relays`) is edited in Web Settings or the
file and read at startup, so a change applies after the next Controller start.
See [self-hosted relays](../docs/iroh.md#self-hosted-relays).
Its optional `[history]` section takes `retention_days`, a positive number of
days up to 36500 (one hundred years). It is off by default, which keeps every task. When set, an hourly sweep
purges a completed, cancelled or discarded task, or a failed task that Retry
cannot resume, once it has not changed for that many days. It removes the
task's Controller temporary files, attempts and `Idempotency-Key`; afterwards
that key can create a new task. Failed tasks that Retry can still resume stay
until they are retried or discarded, and published outputs are never touched.
A discarded task whose Worker folder Discard could not delete (the Worker was
offline, its job had not ended, or the Worker failed the delete) is kept: each
sweep tries the delete again once the Worker is online, and purges the task
in the same sweep when the folder is gone. A sweep tries at most 100 such
folders, and the next sweep starts after the last one it tried. It skips a
Worker for the rest of the sweep after it is offline or fails. A protocol-1
Worker cannot confirm that a submission without a known job never started
one, so those folders stay; deleting a Worker from the Controller releases its
discarded tasks to the normal retention period. The section is only edited in
the file, is kept when Web Settings saves, and applies after the next
Controller start.
The in-memory `ControllerConfig` is the active runtime configuration.
`controller.sqlite3` holds durable operational/application state: tasks, attempts,
workers, recovery evidence, idempotency, administrator credential, and sessions.
Legacy SQLite settings columns remain unused; startup and Settings never read or
update them, including the old configuration documents and projection journal.
The one exception is the legacy `version` column, which counts Controller starts.

Web Settings validates policy and prebinds a changed listener, then writes a
private temporary TOML file, fsyncs it, atomically replaces `controller.toml`, and
fsyncs `data`. Only after persistence succeeds does it update runtime policy and
hot-apply scheduler, independent transfer limits, auth, timeouts, retry, and the
listener. Failed persistence leaves runtime unchanged. Stale Settings generations
return conflict. Each start begins at a generation above every generation an
earlier start used, so a save from a page loaded before a restart returns 409. A shared
admission lock holds pause/config commits behind already admitted submissions
and prevents new reservations, uploads, or submissions after pause commits.
Processing and downstream work continue. Shutdown pauses admission in memory only,
so it preserves manual TOML edits and does not persist an implicit operator pause.

Manual TOML edits require Controller restart. There is no automatic TOML file
watching, polling, or database reconciliation. A crash after the TOML replacement
naturally loads the saved configuration on restart. `--host` and `--port` overrides
persist directly to TOML at startup and remain effective on later starts.

## First Administrator Setup

Open `http://127.0.0.1:3001/` after first start. The Web UI asks for the first
administrator password and confirmation. The password must contain at least 12
bytes. Controller stores only its Argon2id hash in SQLite.

`GET /api/auth/setup` returns an `initialized` boolean. `POST /api/auth/setup`
accepts this exact shape:

```json
{
  "password": "entered interactively",
  "password_confirmation": "entered interactively"
}
```

The POST requires valid same-host Origin proof under the transport policy below. A
successful setup returns the existing `LoginResponse`, sets the session cookie,
and returns `x-csrf-token`. A mismatched or shorter password returns 400, an
origin mismatch returns 403, and an already initialized setup returns 409.

Do not expose first setup to an untrusted network. Complete it through loopback,
your trusted LAN over HTTP, or a protected same-origin HTTPS endpoint.

## Security

Plain HTTP on a trusted LAN is a supported deployment, including a LAN IP
address or hostname. Setup, login, task operations, Workers, Settings, and live
updates work with the default `secure_cookie=false`. HTTPS and public Internet
exposure are not prerequisites. Leave **Require secure session cookie** off for
HTTP deployments; enabling it explicitly requires HTTPS for session use.

Browser sessions use an HttpOnly, SameSite=Strict cookie and CSRF proof.
`Secure` is present when `secure_cookie = true`. Cookie-authenticated mutations
require both `x-csrf-token` and a valid same-origin `Origin`. Bearer requests are
CSRF exempt. Controller does not enable permissive CORS.

Same-origin proof compares parsed Host and Origin authorities, including ports
and HTTP/HTTPS default ports. With `secure_cookie=false`, same-host HTTP and HTTPS
are accepted. With `secure_cookie=true`, only same-host HTTPS is accepted.
Malformed or foreign origins and missing required proof are rejected. Forwarded
headers are not trusted. HTTPS reverse-proxy first-access setup works with defaults;
an HTTPS session can enable Secure cookies in Settings, then subsequent mutations
require HTTPS Origin plus CSRF proof. As before, changing Secure policy invalidates
old sessions; sign in again to receive a Secure cookie. Turning the policy back,
in Settings or across a restart, does not bring those sessions back.

Each client address gets five failed password checks (login or Bearer) in five
minutes; further attempts get HTTP 429 until the oldest failure ages out.
Concurrent attempts count against that budget while they are being checked.

`POST /api/auth/login` accepts `{"password":"..."}` after setup.
`GET /api/auth/session` returns current session metadata and rotates the
cookie-session CSRF proof. `POST /api/auth/logout` revokes a cookie session and
expires its cookie.

Keep the listener on loopback unless remote access is required. Trusted LAN
browsers can connect directly over HTTP. To add transport encryption, use a
same-origin HTTPS reverse proxy and enable `secure_cookie`; HTTPS does not
require exposing the service publicly. Never
record passwords, Authorization values, cookies, CSRF values, or setup bodies in
logs, configuration, URLs, or source control.

Outbound HTTPS to Workers prefers the hybrid post-quantum key exchange
`X25519MLKEM768` and verifies certificates against the operating system's
certificate store, which is the `ca-certificates` package on Linux and is
included in the container image. The Controller listener is plain HTTP/1.1, so
the HTTPS reverse proxy chooses the key exchange for browsers: enable
`X25519MLKEM768` there. Caddy 2.10 or later offers it by default, as does Nginx
built against OpenSSL 3.5 or later unless `ssl_ecdh_curve` replaces the
default list.

The listener closes an HTTP/1.1 connection whose request head (request line and
headers) does not arrive within 30 seconds, including the next request on an
idle keep-alive connection. Request bodies, uploads, and SSE streams are not
limited by this timeout.
The server speaks HTTP/1.1 only; cleartext HTTP/2 (h2c) is not accepted.

## Workspace and Paths

Task paths may refer to any safe filesystem location visible to the Controller
process. Absolute paths retain their OS location, for example
`/mnt/user/media/anime/Frieren/E08.mkv` and
`/mnt/user/media/anime/Frieren/E08.AI.mp4`; they are never rebased under workspace.
Relative paths resolve from the Controller workspace (the startup working
directory). With workspace `/opt/videnoa-controller`, `media/E08.mkv` resolves to
`/opt/videnoa-controller/media/E08.mkv`. Task records store normalized absolute
paths. The workspace is only Controller's working location, not a media sandbox.
The configured DATA ROOT and CACHE ROOT are private and forbidden for task input,
output, and recovery capabilities, including indirect symlink paths.

Input must be an existing regular file with an extension. Output is an exact,
caller-selected missing leaf with an extension. Media symlinks are resolved at
admission and tasks store their real target paths.
Retargeting an alias does not redirect an admitted task. Parent traversal,
changed file identity/content, non-regular input, and existing or
racing output fail closed. Controller never overwrites or auto-renames output. An existing final output
symlink counts as an occupied destination; only output parent links are resolved.

Downloaded bytes are verified in private UUID task directories under CACHE ROOT.
Publication first attempts atomic no-replace rename. If it returns `EXDEV`
(including separate bind mounts on the same host disk), Controller falls back to
move semantics: exclusively create the requested final file, copy and fsync its
bytes, verify its size/SHA-256, then remove the private source. Absolute output
paths on other filesystems are accepted at intake.
On Linux, a rename that returns `EINVAL` also takes this copy fallback; this can
happen when a filesystem does not support the no-replace rename flag. The rename
is always attempted first, regardless of filesystem type. Other rename errors
retain their existing failure handling.

**During the copy fallback, the final filename is visible before copying finishes.**
Jellyfin or another scanner may observe that incomplete file. Same-mount atomic
rename retains the complete-file visibility guarantee. Neither route overwrites
an existing destination, changes the requested path, or creates sibling staging
files such as `.videnoa-*`, `.partial`, or `.staging`.

If publication returns an error or its task is cancelled before any bytes are
copied, Controller removes the empty destination it just created, provided its
identity can still be verified through the original directory handle. This also
covers failures before the copy ownership record is installed. The verified
source remains available for retry. Existing files, replacement files, and
nonempty partial copies are preserved. If cleanup itself fails, the logs include
`copy.cleanup_empty_destination`; hard process termination or inaccessible mounts
can still prevent cleanup. Older unowned empty remnants are not deleted automatically.

Private copy evidence records the exclusively created output's file identity.
After interruption, Controller validates that identity and the existing byte
prefix before appending the remainder from the verified source. A replaced or
corrupt output, or missing ownership evidence, fails as publication ambiguity;
the source is retained. Successful publication recovery never repeats AI compute.
Publication ambiguity supports manual retry, including existing failed tasks after
upgrade. Every retry repeats ownership and content checks; unresolved conflicts
fail again without overwriting files. Upgrading does not automatically retry them.
Upgrades make legacy cross-mount publication failures with verified-output evidence
retryable; use Retry to resume publication on the same attempt. They do not retry
automatically.

## Register Workers and Workflows

Register workers in the Web UI or through `POST /api/workers`:

```json
{
  "name": "gpu-host-1",
  "api_url": "https://gpu-host-1.example.internal:3000/",
  "enabled": true,
  "compute_slots": 1
}
```

The reserved domain is illustrative. Worker URLs are HTTP(S) base URLs without embedded credentials
(`user:password@`), query strings, or fragments. A protected worker's access
password goes in the optional `password` field instead (1 to 1024 UTF-8 bytes,
no control characters); responses report only `has_password`. On update, omit
`password` to keep the saved value, send a string to replace it, or send `null`
to clear it. An iroh worker replaces `api_url` with `"transport": "iroh"` and its
`endpoint_id`; `"transport": "http"` with `api_url` is the explicit HTTP form.
Controller combines each worker's
workflow and preset catalogs. A name is eligible only when its interface has
`Path` inputs named exactly `input` and `output`. Controller does not deploy or
synchronize workflows.

Each health refresh also asks the worker to validate every eligible name with
`POST /api/run/validate`, the same checks `POST /api/run` applies, without
creating a job. A name the worker rejects is not scheduled there and is listed
under `capabilities.invalid_workflows` with the worker's reason; the Workers
page shows the count in the error column and the reasons in its tooltip.
Workers older than v0.1.9 answer a bare 404, and a validation request that fails
for any other reason (timeout, 5xx without a code) also leaves the name
eligible. A protocol-2 worker's coded rejection, including 404
`workflow_not_found`, marks the name invalid, as does a 422 (the worker cannot
read the request; update the worker).

Task and batch creation, including batch preview, return 400 with a `workflow`
field error when every worker that reports the workflow reports it invalid and
none can run it. A workflow no worker has reported yet is still accepted and
waits in the queue as before.

Worker updates use `PUT /api/workers/{id}` with the current version and all
mutable fields. Enable and disable use `POST /api/workers/{id}/enable` and
`/disable`. Delete uses `DELETE /api/workers/{id}?version=N` and succeeds once
every task that ran on or is assigned to the Worker is terminal (completed,
failed or cancelled); otherwise it returns 409. Finished tasks and attempts are
detached from the deleted Worker: their `worker_id` becomes null and each
attempt keeps the Worker's name in `worker_name`. A failed task whose Worker was
deleted can no longer be retried; create a new task instead.

Every worker must persist its Videnoa data. `jobs.db` stores keyed job identity,
and worker task workspaces remain recovery evidence until cleanup. Losing this
data can produce `remote_state_ambiguous`; Controller never guesses that compute
is safe to repeat.

## Scheduling and Lifecycle

Queued tasks are ordered by priority descending, creation ascending, then ID.
Eligible workers are enabled, online, workflow-compatible, and within capacity.

Compute capacity is occupied by `submitting` and `processing`. Stage-in capacity
is occupied by `reserved`, `uploading`, and `staged`. Downstream transfer,
verification, publication, and cleanup consume neither. Scheduler pause is
durable and blocks new reservation, stage-in admission, and compute submission
while allowing downstream work to converge.

Task statuses are `queued`, `reserved`, `uploading`, `staged`, `submitting`,
`processing`, `remote_completed`, `downloading`, `verifying`, `publishing`,
`remote_cleanup`, `completed`, `failed`, and `cancelled`.

Each compute attempt has a durable submission key before remote `POST /api/run`.
The same key and body returns the existing remote job; a changed body conflicts.
While `submitting`, network failures, timeouts, HTTP 429, and server errors
automatically schedule another confirmation request on the same attempt. Backoff
starts at `retry.initial_seconds`, doubles after each failure, and is capped at
`retry.maximum_seconds`. Confirmation continues beyond `retry.max_attempts`
because the worker may already be running the job. The attempt API exposes
`retry_count` and `next_retry_at`; a WARN log records each scheduled retry.
An in-flight request retains exclusive ownership within the controller generation;
only a finished request releases its claim for retry. Restart preserves the retry
deadline and submission identity. Successful confirmation clears retry metadata.
A worker that rejects the submission with HTTP 400 (for example a workflow that
fails validation) fails the task with `remote_submission_failed`; the failure
message ends with the worker's `error` text, cleaned of control characters and
cut to 1024 characters. Other rejected responses are not reflected.
The Controller never retries a rejection automatically. After the cause is fixed
on the worker (for example a missing model), the task detail's Retry action
returns the task to `staged` on the same attempt and submits it again with the
same submission key and remote input; the input is not uploaded again. Failures
recorded before this change, which are marked `retryable=false`, can be retried
the same way. The worker keeps the uploaded input of a failed task until the
task is retried or its workspace is removed.
Confirmation and cancellation recovery remain available while scheduling is paused.
Transfer and cleanup failures use bounded persisted retry. Downstream retries do
not repeat successful AI work.

Retrying a processing failure returns the task to `queued` for the same Worker
instead of reserving a slot at once, so it waits when that Worker is busy. Before
queueing, the Controller checks that the remote job is terminal and deletes the
task workspace on that Worker; if the Worker cannot be reached, the retry is
refused and the task stays failed. The failed attempt stays in the history and
the next reservation creates a new one. The arrow next to Retry in the task
detail lists the other Workers; choosing one queues the task for that Worker
after the same cleanup on the original. Processing failures, upload failures and
rejected submissions can move to another Worker; failures after processing
cannot, because the output is on the original Worker. A Worker must be enabled
and report the task's workflow as runnable to be chosen. A queued task waits for
its Worker even while that Worker is offline; deleting the Worker lets any
Worker take it, and cancelling the task removes it from the queue.

Cancellation is accepted from queued through verifying. Publishing, remote
cleanup, and terminal tasks reject cancellation. From uploading on, cancellation
completes only after the Worker confirms that the job stopped and its task folder
was deleted. When the Worker is gone for good, `POST /api/tasks/{id}/abandon`
with `{"version": N}` ends a task whose cancellation is still waiting: the task
fails with `worker_unavailable` at `remote_cleanup` and a message saying that the
Worker did not confirm the job stopped or the folder was deleted, releases its
Controller temporary files and its Worker capacity, and nothing is sent to the
Worker. Abandon requires a requested cancellation; once the Worker's tasks are
all terminal, the Worker can be deleted. Publication ambiguity permits manual
retry on the existing attempt; remote-state ambiguity remains non-retryable.

A task that fails in a way no retry can resume (for example `output_exists` or
`remote_state_ambiguous`) releases its Controller temporary files, including a
downloaded output, as soon as the failure is recorded; startup releases any such
files a crash left behind. Failures that Retry can resume keep them, because
download, verification and publication retries reuse the verified output. The
destination file and the Worker's task folder are not touched.

`POST /api/tasks/{id}/discard` with `{"version": N}` gives up on a failed task
that the operator will not retry. The task stays `failed`, gains
`discarded_at`, and rejects Retry and another Discard with 409. Its Controller
temporary files are released, and its task folder on the Worker is deleted when
the Worker is online and the task's job, if any, has ended. A task whose
submission reply was lost is first cancelled on the Worker by its key, so a run
still on its way cannot start a job there. The response's
`worker_folder_deleted` says whether that folder is known to be gone, and
`local_workspace_deleted` whether the Controller's temporary files are; when
they are not, the Controller log has the reason. When it
is not and the Worker still exists, `[history] retention_days` keeps the task
until a later sweep deletes the folder. The published destination is never
touched.

## No-Clobber and Ambiguity

Task intake requires the exact output leaf not to exist. Before publication,
Controller rechecks the output capability and verified artifact, then attempts
atomic no-replace rename. Only `EXDEV`, or `EINVAL` on Linux, activates copy
fallback, with exclusive creation of the final filename. Existing or racing output is never overwritten
or auto-renamed. A partial output is resumed only with matching private ownership
evidence and a byte-for-byte match against the verified source prefix.

If recovery cannot prove whether remote compute or local publication completed,
Controller records `remote_state_ambiguous` or `publication_ambiguous` and
preserves evidence.

For `remote_state_ambiguous`, disable the worker and preserve Controller data,
the worker's `jobs.db`, workspace, logs, IDs, and exact workflow parameters. Do
not retry or submit equivalent work until identity is proven.

For `publication_ambiguous`, pause scheduling and preserve the final path and
verified transient artifact. Compare regular-file type, length, and SHA-256 with
durable evidence. Do not delete, rename, overwrite, or force retry either path.

## API Reference

All JSON DTOs reject unknown fields. Health and setup status are public. Setup is
available only before initialization. Build identity, readiness, tasks, workers,
settings, counts, SSE, and logout require session or Bearer authentication after
setup.

### Health and Authentication

| Method | Route | Result |
|---|---|---|
| `GET` | `/api/health` | `200 {"status":"ok"}` |
| `GET` | `/api/about` | Authenticated `{"name","version","source_url"}` for the running binary |
| `GET` | `/api/readiness` | Authenticated readiness checks |
| `GET` | `/api/auth/setup` | `{"initialized":bool}` |
| `POST` | `/api/auth/setup` | First credential plus login response; valid Origin required |
| `POST` | `/api/auth/login` | Session cookie, CSRF header, and session JSON |
| `GET` | `/api/auth/session` | Current session metadata |
| `POST` | `/api/auth/logout` | `{"logged_out":true}` |

### Create and Read Tasks

The Add Task form provides editable dropdown completion for Input Path, Output
Path, and Workflow. Path completion follows the Videnoa path picker interaction:
case-insensitive filename prefix matching, directories first, and selecting a
directory continues browsing. Input lists regular files and directories; Output
lists directories so the final filename remains a new, operator-chosen value.
Workflow suggestions merge and deduplicate the compatible workflow/preset names
reported by enabled workers, including cached capabilities from offline workers.
Suggestions are optional; unavailable or empty results do not prevent manual input.
Arrow keys select an option, Enter accepts it, and Escape first closes the dropdown.
All completion works on trusted-LAN HTTP with the existing session.

`GET /api/task-path-suggestions?kind=input&prefix=media/` requires authentication.
Use `kind=output` for directories only. The response is `{items:[{value,kind}],
truncated:bool}`; values are absolute Controller-visible paths and kinds are
`directory` or `file`. Directory values end in the platform path separator. Empty
prefix lists the workspace; relative prefixes resolve there, while absolute
prefixes browse the process filesystem namespace. Private data/temp subtrees,
private aliases, traversal, and non-regular files are excluded; media links are
supported. Browsing creates no files
and never reads file contents. Each request examines at most 4096 directory entries
and returns at most 100 matches with `Cache-Control: no-store`. Large directories
can produce truncated results; a missing suggestion never invalidates a manually
entered path. Task intake still performs its full independent safety validation.

The **Add Batch** button beside Add Task opens a batch intake dialog. Input Pattern
supports `*`, `?`, character classes such as `[0-9]`, brace alternatives such as
`*.{mkv,mp4,avi,mov,webm}`, and `**` for recursive matching. Both
`/api/tasks/batch-preview` and `/api/tasks/batch` accept these patterns.
For example, `魔女之旅 S01E01.{mkv,mp4}` selects those two extensions while
excluding subtitles. Multiple groups can be combined, including directory names:
`Season {1,2}/**/E[0-9][0-9].{mkv,mp4}`. Matching remains case-sensitive on Linux;
include uppercase alternatives when needed. Existing `.AI.mkv` outputs still
match `*.mkv`; brace alternatives filter names, not previously processed files.
Groups require at least two non-empty comma-separated alternatives, cannot nest
or cross path separators, and expand to at most 64 patterns per path component.
Numeric range syntax such as `{1..12}` is not supported. Recursive `**` must
remain a standalone path component outside braces. Use `[{]` and `[}]` to match
literal braces. Invalid patterns fail before any tasks are created.
Patterns resolve in the Controller filesystem namespace just like task
paths. Choose outputs beside each input or in one Output Directory; both path
fields and Workflow support the existing dropdown completion. Filenames use
`<original stem>.<middle extension>.<original extension>` (for example,
`E01.AI.mkv`). Choose **Jellyfin version suffix** to generate
`<original stem> - <version label>.<original extension>`, for example
`Re Zero S03E01 - AI.mkv`. **Version Label** defaults to `AI`; custom labels
such as `AI 4K` are supported. Labels must contain 1 to 64 UTF-8 bytes with no
surrounding whitespace, leading/trailing dots, control characters, path separators,
or reserved filename characters. This appends to the complete existing stem,
including any existing version label; source files are never renamed.
Changing Output Mode preserves the selected naming format, except Original
filename resets when switching beside the input.

Episode auto-grouping is implemented in Jellyfin 12 (verified against 12.0 RC7).
Keep both versions in the same season folder of a TV library. The new naming
format alone does not add episode auto-grouping to older Jellyfin servers.
See [the upstream implementation](https://github.com/jellyfin/jellyfin/pull/16828).
Original filenames are available only with a separate output
directory. Workflow and priority apply to every task.

The dialog has two steps. **Add Batch** contains the settings and a single
**Preview Tasks** action. A successful preview opens the **Preview Tasks** screen,
showing the input/output table, conflicts, workflow, and priority. Only this screen
has **Create Tasks**. Use **Back** to return to the saved settings and generate a
new preview; no tasks are created by previewing or going back. Preview errors keep
the settings screen open. Each preview row has a **Remove task** button that
marks it as removed with muted text and struck-through paths. Click **Restore task**
on the same row to include it again. Removed rows stay visible but are never
submitted. Counts and conflicts apply to the selected rows; removing one of two
duplicate destinations resolves that duplicate conflict, while independent errors
such as an existing output remain blocking. Removing all rows disables creation.
Going back and generating another preview resets the selection. Existing outputs,
unsafe paths, and duplicate output destinations among selected tasks block submission. Preview creates
no tasks, directories, or files, and does not hash video contents. Actual intake
independently validates each file and captures its full content identity with one
complete SHA-256 pass. Upload opens the current file without hashing it again or
comparing its content, modification time, or filesystem identity with intake.
The current size is persisted before transfer for upload framing and restart
recovery. Files replaced or edited while queued are accepted. Root confinement,
regular-file checks, and remote transfer-size checks remain enforced. Avoid
writing the source while it is actively being uploaded. Batch preview remains
metadata-only; synchronous creation can still take noticeable time for very large
files on NAS storage.

Historical upload failures with code `input_changed` support the task detail's
Retry action, including records originally marked `retryable=false`. Manual retry
resumes upload using the current file at the existing input path; no database
migration or new task is required. These failed tasks do not automatically restart.

`POST /api/tasks/batch-preview` requires authentication and the same session
Origin/CSRF proof as task creation. Its JSON fields are `input_pattern`,
`output_mode` (`beside_input` or `directory`), `output_directory` (string or null),
`naming_mode` (`insert_extension`, `jellyfin_version_suffix`, or `original`), `middle_extension`, `workflow`,
integer `priority`, and optional `source_reference` (string or null). A supplied
reference must contain 1 to 512 UTF-8 bytes and is copied unchanged into every
preview task. It returns `{items:[{request,error,validation_error,output_key}]}`,
where `request` is a manual task creation body and `error` is null or a conflict
explanation for the full preview. `validation_error` retains each row's independent
path/naming error before duplicate detection; `output_key` is the server's
platform-aware destination comparison key. These let the UI recalculate duplicate
conflicts for selected rows without losing unrelated path errors.
`middle_extension` supplies the version label for `jellyfin_version_suffix` as well
as the middle extension for `insert_extension`; it is ignored for `original`.
Scanning resolves media links, deduplicates real file targets, and skips directory
cycles and private storage. It stops at 20,000 examined entries
or 64 directory levels, and accepts at most 500 matches. Narrow the pattern if a
limit is reached; no partial scan is silently accepted.

Batch creation submits the selected preview rows through `POST /api/tasks`, each
with a stable independent idempotency key. Creation pauses on the first failure;
**Retry Remaining** skips successful rows and replays the remaining requests with
the same keys, including after a lost response on LAN HTTP. **Back** and row
removal/restoration are disabled once submission starts to preserve the exact task list and retry keys. Keep the dialog open to retain retry state; closing or reloading
discards that browser state. A batch is not a single database transaction: tasks
already created remain queued even if another row fails.

### Create a Batch in One Request

`POST /api/tasks/batch` accepts the same JSON fields as `batch-preview` and uses
the same authentication (Bearer clients need no Origin or CSRF header). It runs
the full preview first. Invalid options, no matches, scan limits, or any preview
row error reject the entire request with HTTP 400 **before any task is created**.
The same limit of 500 matched files applies.

When every preview row is valid, the request creates tasks sequentially and waits
until all rows have been attempted. Tasks use `source: "api"` and
the supplied `source_reference` on every task; omitting it or passing null keeps
`source_reference: null`. When using an Idempotency-Key, a supplied reference is
part of the request fingerprint: changing it returns HTTP 409. Omission and null
remain equivalent and preserve compatibility with historical batch fingerprints.
The response contains `created`, `failed`, and `items`;
each item contains its `request`, a created `task` or null, and an `error` or null.
Errors use the standard API error fields (`code`, `message`, `retryable`, and
`field_errors`). HTTP 201 means all tasks were created. HTTP 207 means creation
encountered errors after preview; successful tasks are retained and individual
results identify the failures. Unkeyed requests retain each task as it is created.

For preview row errors, HTTP 400 returns the same batch response with `created: 0`;
`failed` counts invalid rows and every `task` is null. Valid rows were not attempted.
Malformed requests, invalid options, and no matches return the standard error
envelope instead. File changes after preview are checked again during each intake.

`Idempotency-Key` is optional and follows the same header validation as
`POST /api/tasks` (one header, 1–255 visible ASCII bytes). Repeating the same key
and request returns the original batch membership and response without rescanning
files or creating tasks, including after a Controller restart. A successful replay
returns HTTP 200; a stored partial result remains HTTP 207. Reusing the key with
different options returns HTTP 409. Batch keys are scoped separately from individual
task keys and expire seven days after the first request; after that the key
starts a new batch. Without a key, every request remains an independent submission.

For keyed requests, task inserts and the batch response commit together. A database
failure saving the response rolls back the entire transaction. Preview/validation
rejections before admission do not consume the key. A stored 207 result is final
for that key: retry failed items separately or use a new key with a pattern selecting
only those items. Replaying does not refresh task status; query `/api/tasks/{id}`
for current status. Keep the same options when retrying, even if files have changed.

Creation reads input content for verification, so the synchronous response can
take time for large files; it does not wait for video processing to finish.
There is no background batch operation or status URL.

### Create Individual Tasks

`POST /api/tasks` accepts requests without an `Idempotency-Key` header. Each
request without a key is a new submission and does not deduplicate retries.
Clients that need safe retries can supply one `Idempotency-Key` header containing
1 to 255 visible ASCII bytes. Empty, invalid, or repeated headers are rejected.
Request fields are:

| Field | Rule |
|---|---|
| `input_path` | Existing regular process-visible media file, outside private `data` |
| `output_path` | Missing process-visible output leaf, outside private `data` |
| `workflow` | Non-empty UTF-8 name, maximum 128 bytes |
| `priority` | Integer from -100 through 100 |
| `source` | `manual` or `api` |
| `source_reference` | String up to 512 bytes or `null` |

Successful creation returns 201. When a key is supplied, replaying the same key
and canonical body returns the original task with 200. The same key with a
different body returns 409. Without a key, repeating a request can create another
task; all normal path and request validation still applies.

`GET /api/tasks` supports `limit`, `offset`, `status`, `worker_id`, `workflow`,
`source`, `failure_stage`, `search`, `sort`, and `direction`. `GET
/api/tasks/{id}` returns the task plus a paginated attempts array.

`POST /api/tasks/{id}/cancel`, `POST /api/tasks/{id}/retry`,
`POST /api/tasks/{id}/abandon` and `POST /api/tasks/{id}/discard` require the
current `version`. Every task lists the actions it accepts now in
`allowed_actions` (`cancel`, `abandon`, `retry`, `retry_on_another_worker`,
`discard`); the Web UI offers exactly those, and clients should ignore values
they do not know. Retry also accepts an optional `worker_id` to queue the task
for another Worker; the response's `attempt_id` is `null` when the task was
queued, and the task's `requested_worker_id` names the Worker it waits for. `GET /api/status-counts` returns all lifecycle categories,
including zero counts.

### Workers and Settings

| Method | Route | Request or result |
|---|---|---|
| `GET` | `/api/workers` | Worker list, capabilities, and capacity |
| `POST` | `/api/workers` | Create `name`, `api_url` (or `transport`=`iroh` plus `endpoint_id`), `enabled`, `compute_slots`, optional `password` |
| `PUT` | `/api/workers/{id}` | Current version plus all mutable fields |
| `GET` | `/api/settings` | Version, editable paths, restart state, server, auth policy, scheduler, timeouts, retry, `iroh` (`relay_urls`, `use_public_relays`, `restart_required`) |
| `PUT` | `/api/settings` | Current `version` plus complete `paths`, `server`, `auth`, `scheduler`, `timeouts`, `retry`; optional `iroh` (`relay_urls`, `use_public_relays`), omitted to keep the saved relays |
| `POST` | `/api/scheduler/pause` | `{"version":N}` |
| `POST` | `/api/scheduler/resume` | `{"version":N}` |

Settings exposes only `data_root` and `cache_root`; workspace, derived
configuration-file location, and internal readiness checks are not part of the
Settings page. Path changes require a paused scheduler and no nonterminal tasks.
Changing `cache_root` also waits until no failed task can still be retried:
a download, verification, or publication retry resumes from files in the
current cache root, so retry or discard those tasks first. Tasks that were
discarded, cannot be retried, or ran on a deleted Worker do not block it.
Path changes are persisted immediately and reported with
`restart_required=true`, then activated during the next Controller start.
Startup copies durable state into a new empty DATA ROOT before opening SQLite
and keeps the original root as rollback evidence. The configuration file is
always `<DATA ROOT>/controller.toml`. A Controller data root cannot be moved
between Windows and Linux because database migrations are verified against the
checkout's line endings.

Saved iroh relays are likewise persisted immediately and applied at the next
start; `iroh.restart_required` reports the pending change separately from the
path restart, so it does not lock the scheduler controls. Invalid relay URLs
return a `400` field error for `iroh`.

Other mutable fields are persisted and hot-applied, including listener and
authentication policy. A listener update is rejected before persistence when
the requested address cannot be bound.
The new listener is bound before the old one is released, so changing only
the host on the same port to an overlapping address (for example `127.0.0.1`
to `0.0.0.0`) cannot be hot-applied: Settings rejects it before persistence and
asks you to change the port as well, or to edit `controller.toml` and restart.

### SSE Semantics

`GET /api/events` is authenticated SSE. Every connection first receives a
`refetch` event with reason `snapshot_required`. Durable changes may emit
`task_updated`, `worker_updated`, or `scheduler_updated`; lag and deletion use
`refetch`. Each durable change is read back from the database once, and every
open connection receives the same event, including its `event_id`. SSE is an
invalidation hint, not durable history.

### Errors

Operational errors use an error envelope with stable code, message, retryable
flag, and field errors. Stable codes include `invalid_request`, `unauthorized`,
`forbidden`, `not_found`, `conflict`, `unavailable`, `internal_error`,
`remote_state_ambiguous`, and `publication_ambiguous`. Authentication endpoints
use the smaller top-level `error` form.

## Backup and Restore

For a source-accurate filesystem backup:

1. Pause scheduling through Web UI Settings or `/api/scheduler/pause`.
2. Let work reach known states and stop Controller cleanly.
3. Copy the complete configured DATA ROOT, including SQLite sidecars and
   transient task directories.
   If DATA ROOT was moved, also copy the default `data` directory because its
   `.videnoa-data-root.toml` file locates the active root.
4. Preserve task media and every worker's persistent Videnoa data, especially
   `jobs.db` and worker workspaces.
5. Record Controller and worker versions without recording credentials.

Restore only while Controller and affected workers are stopped. Restore the
matching Controller data and worker data, and media at its recorded absolute
paths. Start Controller, check health and authenticated readiness, inspect every
nonterminal task and worker, then resume scheduling.

## Upgrade and Rollback

Before an upgrade, pause, drain to known states, stop, and take the complete
backup above. Replace only the executable or image and preserve the workspace.
Startup applies pending migrations atomically. Verify `/api/health`,
`/api/readiness`, Web login, workers, retained tasks, and recovery before resume.

Rollback requires the pre-upgrade Controller and worker snapshots. Never point
an older binary at a database already migrated by a newer version. There is no
manual migration command or supported migration downgrade.

### Worker API compatibility

Controller and workers can be upgraded separately within these rules. The wire
types both sides use live in one crate, `videnoa-protocol`, with fixture tests
that pin the v0.1.10 JSON byte for byte.

- **Protocol version.** A worker's `GET /api/health` reports
  `{"status":"ok", ..., "protocol":N}`; `status` stays the first field. A
  worker that omits `protocol` (up to v0.1.10) speaks protocol 1. Controller
  supports protocols 1 to 2. A worker that reports a newer protocol is shown
  offline with a message naming both versions, and its tasks wait until the
  Controller is upgraded.
- **Protocol 2** adds, all additively:
  - a `code` on worker error replies, next to `error`. Controller reads the
    code before the HTTP status: `workflow_name_invalid`, `workflow_not_found`,
    `workflow_unreadable`, `workflow_invalid` and `job_store_unavailable` fail
    a submission at once with the worker's reason (a worker 500 with one of
    these codes is no longer retried); `queue_full` and `shutting_down` are
    retried; without a known code the status decides, as with protocol 1. A
    worker without a password that refuses the Host name Controller uses
    answers 403 `host_not_allowed`; Controller shows the worker's reason
    instead of blaming the saved password.
  - `cancel_requested`, `cancel_requested_at` and `cancel_reason` (`user`,
    `shutdown`, `restart`) on jobs. A job cancelled on the worker fails its task
    with the matching reason. When Controller cancels a job, it waits until the
    worker reports the job stopped (or gone) before deleting the task's worker
    workspace.
  - `GET /api/jobs/by-idempotency-key/{key}`: the job a keyed `POST /api/run`
    created, or 404 `job_not_found`.
  - `DELETE /api/jobs/by-idempotency-key/{key}` (workers after v0.1.12): the
    job a keyed run created, with 200, as the `GET` answers; otherwise 204,
    and the worker records the key in `jobs.db` so that a later `POST /api/run`
    with it is refused with 409 `submission_cancelled` and creates no job. The
    record survives a worker restart and is pruned at startup after seven days. When a
    task whose submission reply was lost is cancelled, or discarded after it
    failed, Controller sends this instead of the `GET`: a run that a crashed
    Controller left in flight can no longer start a job after the task's worker
    folder is deleted. A worker up to v0.1.12 answers the `DELETE` with 405, and
    Controller then asks with the `GET`, which leaves that small window open.
    No 404 from this route counts as "not accepted". Against a protocol-1
    worker Controller still replays the keyed run.
- **Unknown values.** Since v0.1.9, Controller ignores fields it does not know
  in worker responses. Since protocol 2 it also reads an unknown job status,
  health status, cancel reason or error code as "unknown": a job in an unknown
  status keeps being polled, and an unknown error code falls back to the HTTP
  status.
- **Requests.** Workers since protocol 2 ignore request fields they do not
  know on `POST /api/run` and `/api/run/validate` (they no longer use
  `deny_unknown_fields` there), so a newer Controller can add a field without
  breaking older protocol-2 workers. A worker answering 422 to a run request
  cannot parse it at all; Controller fails the task before upload where it can
  (through validation) and says to update the worker. Controller still sends no
  new request fields, because protocol-1 workers reject unknown request fields.
- **Minimum Controller.** Workers now add fields to health and job replies, which
  Controllers up to v0.1.8 reject. A worker from this release needs Controller
  v0.1.9 or later.
- Controller detects other new worker endpoints by trying them: a worker that
  predates one answers 404, and Controller falls back to the older behaviour.

## Troubleshooting

```bash
curl --fail http://127.0.0.1:3001/api/health
```

- Startup cannot create `data`: verify workspace permissions for the process or
  container user.
- "another Controller is already using this workspace": a Controller already
  runs from this working directory and holds `data/instance.lock`. Stop it
  first; two Controllers must not share one database.
- "configured data root has no controller.toml": DATA ROOT was moved to a
  directory that is now empty, usually a volume that is not mounted. Mount it
  and start again. Controller refuses to start a fresh, empty instance there.
- Setup 400: password and `password_confirmation` must match and contain at least
  12 bytes.
- Setup 403: `Origin` must match Host; Secure cookies require HTTPS.
- Setup 409: setup already completed; use login.
- `401`: credential is missing, expired, revoked, or invalid.
- `403` mutation: valid Origin or current CSRF proof is missing.
- Path rejection: use accessible media outside private `data`; remove
  traversal or links resolving into private Controller storage.
- Worker offline: verify network/TLS, Videnoa health, persistent data, and
  workflow compatibility.
- Output exists: preserve it and create a task with a different output path.
- Ambiguous state: follow the evidence-preservation procedures above.

## Distribution and Release

Images are:

```text
controlnet/videnoa-controller:<version>
controlnet/videnoa-controller:latest
```

The image uses Debian bookworm slim, embeds the frontend, exposes port 3001,
and uses `videnoa-controller` as entrypoint. It declares no named volumes.

The image defaults to working directory `/workspace` and startup arguments
`--host 0.0.0.0`, so neither `--workdir` nor an explicit `--host` is needed.
It runs as UID/GID `10001:10001` unless overridden. The `--user` option below
maps file ownership to your host user.

Mount private Controller data and media separately using `-v`. This example uses
`$HOME/Videos` as the host media directory; replace it with your existing media
directory:

```bash
mkdir -p "$PWD/data"
docker run -d --name videnoa-controller \
  --user "$(id -u):$(id -g)" \
  -p 127.0.0.1:3001:3001 \
  -v "$PWD/data:/workspace/data" \
  -v "$HOME/Videos:/media" \
  controlnet/videnoa-controller:latest
```

Open `http://localhost:3001` for first-access setup. Configuration and database
files persist in `./data/controller.toml` and `./data/controller.sqlite3` on the
host. `/workspace/data` is private and forbidden for task input/output. Use task
paths such as `/media/input.mkv` and `/media/output.mp4`.

When Paths uses custom container paths, bind mount both DATA ROOT and CACHE ROOT
to persistent host directories. Keep `/workspace/data` mounted as well; it owns
the small locator that lets Controller find a moved DATA ROOT on its next start.
To keep publication on one filesystem, place CACHE ROOT in a dedicated directory
on the same mounted volume as the output media.

Separate data and media bind mounts are supported. Their final rename can return
`EXDEV` even on the same host disk, activating the verified copy-and-delete
fallback described above. The final filename is visible during that copy;
Jellyfin may scan it before completion.

Keep the published host port on loopback for trusted first setup, or protect it
with firewalling and a same-origin HTTPS reverse proxy. Do not expose an
uninitialized setup endpoint to an untrusted network.

Task paths inside Docker are container-visible paths. No Docker path translation
exists and media need not live under `/workspace`. If another application sends
`/mnt/user/media/anime/E08.mkv`, mount media at that same container path instead
of `/media`.

To retain atomic publication without copy fallback, a common bind mount can keep
workspace and media in separate directories on the same mounted filesystem.
For example, when your media is under `/mnt/user/media`:

```bash
mkdir -p /mnt/user/controller-workspace
docker run -d --name videnoa-controller \
  --user "$(id -u):$(id -g)" \
  -p 127.0.0.1:3001:3001 \
  -v /mnt/user:/mnt/user \
  --workdir /mnt/user/controller-workspace \
  controlnet/videnoa-controller:latest
```

Only this alternative overrides the default working directory; private state
then lives under `/mnt/user/controller-workspace/data`. Atomic rename is preferred;
cross-mount outputs use the copy fallback when necessary.
Changing the Controller listener port in Docker also requires updating container
port mapping, reverse proxy, and health-check configuration. Listener settings
remain available normally.

Archives are:

```text
videnoa-controller-v<version>-linux-x86_64.tar.gz
videnoa-controller-v<version>-windows-x86_64.zip
```

Each archive root contains only `LICENSE`, `README-controller.md`,
`controller.example.toml`, and the platform executable. Frontend assets are
embedded. Linux packaging uses `scripts/package_controller.sh`; native Windows
packaging uses `scripts/package_controller.ps1`.


## Operational diagnostics

Controller writes timestamped logs to stderr, captured by Docker. Include stderr
when filtering by task ID:

```bash
docker logs --timestamps videnoa 2>&1 | grep -F '3cffbc6b-89e6-46f4-b98f-931b43d9ef2e'
```

Verification/publication failures emit an ERROR with `task_id`, `attempt_id`,
`stage`, `operation`, and `reason`. Filesystem errors also include `io_kind` and
`raw_os_error` when available; the reason includes the OS-provided explanation.
The subsequent lifecycle log confirms whether the Failed state was committed.
Task details retain the operation and safe cause in `failure.message` for new
verification/publication failures. Existing generic failure messages cannot be
reconstructed retroactively; a new manual retry records its current failure.

Operation names distinguish, for example:

- `copy.create_pending_marker`: could not create the temporary ownership record.
- `copy.sync_destination_parent`: syncing the destination directory failed.
- `copy.marker_missing`: the final file exists without a copy ownership record.
- `copy.prefix_content_mismatch`: an interrupted destination differs from the source.
- `rename.noreplace`: the no-overwrite rename failed.

Download artifact recovery/preparation and local/remote cleanup errors also emit
operation-specific WARN diagnostics before applying the existing retry policy.
These diagnostics are visible at the default log level. Raw paths, URLs, headers,
response bodies, and arbitrary nested error text are not logged; correlate task
IDs with task details for paths. An OS-less custom I/O error reports its kind,
not its potentially sensitive embedded message. Remote transport errors retain
the client's existing typed classifications rather than raw HTTP error chains.
