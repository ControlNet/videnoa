# Videnoa Controller

Videnoa Controller is a standalone, GPU-free coordination service for remote
Videnoa workers. It serves an embedded Web UI, stores durable task history in
SQLite, transfers media through worker HTTP APIs, and resumes nonterminal work
after restart. It does not replace the GPU application named `videnoa`.

The archive contains only the Controller executable, `controller.example.toml`,
this guide, and `LICENSE`. No system installation or administrator account is
required.

## First Run

Extract the archive into the directory that will be the Controller workspace,
open a terminal in that directory, and run the executable directly.

Linux:

```bash
./videnoa-controller
```

Windows PowerShell:

```powershell
.\videnoa-controller.exe
```

The default listener is `127.0.0.1:3001`. On first start Controller creates only
`./data/controller.toml` and `./data/controller.sqlite3`. SQLite may also create
`controller.sqlite3-wal` and `controller.sqlite3-shm`, and active tasks may use
transient UUID-named directories under `./data`. Controller does not create
generic input, output, config, secret, or authentication directories.

Open `http://127.0.0.1:3001/`. The first Web UI asks for the administrator
password and confirmation. The password must contain at least 12 bytes. Its
Argon2id hash is stored in SQLite; the password and hash are not written to TOML
or a separate credential file. A second setup attempt is rejected.

The setup API used by the Web UI is:

- `GET /api/auth/setup` returns `{"initialized":false}` or
  `{"initialized":true}`.
- `POST /api/auth/setup` accepts `password` and `password_confirmation`, requires
  a valid same-host HTTP(S) `Origin` (HTTPS required with Secure cookies), and returns the normal
  login session cookie and CSRF response when successful.

Check the public liveness endpoint without exposing credentials:

```bash
curl --fail http://127.0.0.1:3001/api/health
```

Expected response: `{"status":"ok"}`.

## Workspace and Media Paths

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

Input must be a regular file. Media symlinks are resolved to real target paths at
admission. Parent traversal, changed input identity, and existing or racing output fail closed. Input and output
extensions may differ.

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

Register each Videnoa worker in the Web UI by HTTP(S) URL without embedded
credentials, or by iroh Endpoint ID. A protected worker's access password is a
separate optional field, never part of the URL. A workflow is
eligible only when the worker reports a workflow or preset with `Path` inputs
named exactly `input` and `output`. Controller does not copy or deploy worker
workflows.

## Settings and Security

The generated `./data/controller.toml` and the shipped example contain only
`server`, `paths`, `auth`, `scheduler`, `timeouts`, and `retry`. Unknown fields are
rejected. Defaults are loopback port 3001, non-Secure cookies for trusted local
HTTP, 30-day absolute sessions, seven-day idle sessions, one compute slot, one
prefetched task, one upload, one download, health/poll/transfer timeouts of
10/5/300 seconds, retry delays of 1 through 60 seconds, and five attempts.
Active tasks are polled again one second after the previous poll completes.
This cadence is independent of `timeouts.poll_seconds`, which controls the remote
request timeout. Changed progress is pushed immediately through SSE; unavailable
workers still follow retry backoff. Existing TOML files need no cadence update.

The Settings page has a **Paths** section with **Data root** and **Cache root**.
DATA ROOT contains `controller.toml`, SQLite, authentication state, Controller
identity, and migration state. CACHE ROOT contains downloaded output while it is
verified and published. Put CACHE ROOT in a dedicated directory on the output
filesystem when you want final publication to use atomic rename. Relative TOML
paths resolve from the startup working directory; the Web UI accepts absolute
paths so the saved location is unambiguous.

Path changes are staged rather than switched under running tasks. Pause the
scheduler and wait for every task to become terminal before saving them.
Changing CACHE ROOT also waits until no failed task can still be retried, since
a retry resumes from the files in the current CACHE ROOT: retry or discard those
tasks first. The UI then reports that a restart is required. On restart
Controller creates CACHE ROOT and, when DATA ROOT changed, copies the durable
state into the new empty root before opening SQLite. It records the activated
root in the original default data mount so container restarts can find it, and
retains the previous data as rollback evidence. The active configuration file is
always `<DATA ROOT>/controller.toml`.

Plain HTTP on a trusted LAN is a supported deployment, including access through
a LAN IP address or hostname. Setup, login, task operations, Workers, Settings,
and live updates work with the default `secure_cookie=false`; HTTPS and public
Internet exposure are not required. Leave **Require secure session cookie** off
for HTTP deployments. That option explicitly requires HTTPS for session use.

`<DATA ROOT>/controller.toml` is the sole persisted Controller configuration source.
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
earlier start used, so a save from a page loaded before a restart returns 409.
The new listener is bound before the old one is released, so changing only
the host on the same port to an overlapping address (for example `127.0.0.1`
to `0.0.0.0`) cannot be hot-applied: Settings rejects it before persistence and
asks you to change the port as well, or to edit `controller.toml` and restart.
A shared
admission lock holds pause/config commits behind already admitted submissions
and prevents new reservations, uploads, or submissions after pause commits.
Processing and downstream work continue. Shutdown pauses admission in memory only,
so it preserves manual TOML edits and does not persist an implicit operator pause.

Manual TOML edits require Controller restart. There is no automatic TOML file
watching, polling, or database reconciliation. A crash after the TOML replacement
naturally loads the saved configuration on restart. `--host` and `--port` overrides
persist directly to TOML at startup and remain effective on later starts.

Same-origin proof compares parsed Host and Origin authorities, including ports
and HTTP/HTTPS default ports. With `secure_cookie=false`, same-host HTTP and HTTPS
are accepted. With `secure_cookie=true`, only same-host HTTPS is accepted.
Malformed or foreign origins and missing required proof are rejected. Forwarded
headers are not trusted. HTTPS reverse-proxy first-access setup works with defaults;
an HTTPS session can enable Secure cookies in Settings, then subsequent mutations
require HTTPS Origin plus CSRF proof. As before, changing Secure policy invalidates
old sessions; sign in again to receive a Secure cookie.

Keep the default loopback listener unless another network layer requires remote
access. `secure_cookie = false` allows both HTTP and HTTPS. Use
same-origin HTTPS and `secure_cookie = true` when browsers can reach Controller
through an untrusted network. Browser sessions use an HttpOnly,
SameSite=Strict cookie plus CSRF proof. Never put passwords, Authorization
headers, cookies, or CSRF values in URLs, configuration, logs, or source control.

Outbound HTTPS to Workers prefers the hybrid post-quantum key exchange
`X25519MLKEM768` and verifies certificates against the operating system's
certificate store (`ca-certificates` on Linux, included in the container
image). The listener is plain HTTP/1.1, so enable `X25519MLKEM768` on any
reverse proxy that terminates HTTPS in front of it. Caddy 2.10 or later offers
it by default, as does Nginx built against OpenSSL 3.5 or later unless
`ssl_ecdh_curve` replaces the default list.

The listener closes an HTTP/1.1 connection whose request head (request line and
headers) does not arrive within 30 seconds, including the next request on an
idle keep-alive connection. Request bodies, uploads, and SSE streams are not
limited by this timeout.
The server speaks HTTP/1.1 only; cleartext HTTP/2 (h2c) is not accepted.

After setup, `POST /api/auth/login` accepts the administrator password. API
clients may use the same password as a Bearer credential, but should read it
through protected interactive input rather than a command argument or reusable
script.

Create tasks through `POST /api/tasks`. The `Idempotency-Key` header is optional:
omit it for a new submission, or supply a stable key to safely retry the same
request without creating another task. See [task request fields](docs/controller.md#create-and-read-tasks).

## Data and Backup

SQLite is authoritative for operational state; TOML owns configuration.
Stop Controller cleanly before a simple filesystem backup, then copy the
complete configured DATA ROOT. Include SQLite WAL sidecars and transient task
directories when present. If DATA ROOT was moved, also preserve the default
`./data` directory because its `.videnoa-data-root.toml` file locates the active
root. The administrator hash, settings, sessions, tasks, attempts, idempotency,
retry state, and recovery evidence are inside this durable data.

Preserve task-defined source and destination media separately according to your
normal storage backup policy. Every worker must also preserve its own Videnoa
data, especially `jobs.db` and task workspaces. Losing worker job identity while
Controller has active work creates `remote_state_ambiguous`; Controller does not
authorize blind resubmission.

Restore only while Controller is stopped. Restore the configured DATA ROOT and
the default `./data` locator directory, matching media at its recorded absolute
paths, and matching worker data. Start the same or a compatible Controller
version, then inspect health, authenticated readiness, Workers, and every
nonterminal task before resuming scheduling.

## Critical Recovery

SSE and the Web UI are views of API state, not recovery evidence. Do not delete
`controller.sqlite3`, SQLite sidecars, transient task data, final outputs,
attempts, or remote workspaces to make a task move.

For `remote_state_ambiguous`, disable the affected worker and preserve Controller
data, the worker's `jobs.db`, workspace, logs, task ID, attempt ID, remote job ID,
and exact workflow parameters. Compare identity evidence before any manual
action. Do not retry or submit equivalent replacement work while the outcome is
unknown.

For `publication_ambiguous`, pause scheduling and preserve the requested final
path and verified transient artifact. Compare regular-file type, length, and
SHA-256 with the task record. Do not delete, rename, overwrite, or force retry an
unknown artifact. Manual Retry repeats the publication checks; it does not
overwrite an unknown file or bypass ownership verification.

Cancellation is available from queued through verifying. Publishing,
remote-cleanup, and terminal tasks reject cancellation. Retry is stage-aware:
downstream transfer/publication retries do not rerun successful AI processing,
and publication ambiguity permits manual retry after inspecting the conflicting
artifacts. Remote-state ambiguity remains non-retryable.

## Upgrade and Rollback

Before upgrading, pause scheduling, let work reach known states, stop Controller,
and back up the complete Controller and worker data. Replace only the executable
or image, keep the workspace, and start the new version. Database migrations run
at startup.

Rollback requires the pre-upgrade data snapshot. An older binary is not promised
to understand a database migrated by a newer version. Stop the new version,
preserve its data for diagnosis, restore the matching pre-upgrade Controller and
worker snapshots, then start the previous version.

## Docker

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

No GPU flags, models, ONNX Runtime, CUDA, cuDNN, or TensorRT libraries belong in
the Controller deployment.

## Distribution

Published images are `controlnet/videnoa-controller:<version>` and
`controlnet/videnoa-controller:latest`. Pin a version in production. Archives are
`videnoa-controller-v<version>-linux-x86_64.tar.gz` and
`videnoa-controller-v<version>-windows-x86_64.zip`.

Environment variables:

| Variable | When | Effect |
|---|---|---|
| `RUST_LOG` | Runtime | Console log filter (stderr). Default `warn,videnoa_controller=info`; an invalid value falls back to the default with a warning. |
| `VIDENOA_CONTROLLER_WEB_PREBUILT` | Build time (`cargo build`) | When set to `1`, the build skips `npm ci` and `npm run build` and embeds the existing `controller-web/dist`, which must already contain `index.html`. The Docker image sets it after building the frontend in its own stage. |

## Troubleshooting

- Startup cannot create `./data`: confirm the current workspace is writable by
  the process or container user.
- Setup returns `403`: send a valid same-host `Origin`; Secure cookies require HTTPS.
- Setup returns `400`: use matching password fields with at least 12 bytes.
- Setup returns `409`: the administrator credential is already initialized; use
  login rather than trying to replace it through setup.
- Health works but readiness fails: finish administrator setup, authenticate,
  and inspect readiness before admitting tasks.
- A path is rejected: use process-accessible task media outside `./data`,
  remove traversal, check resolved link targets, and preserve existing destinations.
- A worker stays offline or incompatible: verify its HTTP(S) URL (without
  embedded credentials) or iroh Endpoint ID, its saved access password, Videnoa
  health, persistent data, and exact workflow interface.
- Output already exists: preserve it and create a new task with another path.
- Upload repeatedly restarts: use a Controller build with the transfer-timeout fix;
  older builds incorrectly bound transfers by `poll_seconds` (5 seconds by default).
  On fixed builds, set **Transfer timeout seconds** above the expected complete
  upload duration, then retry the failed task.

Worker access passwords can be configured in **Add Worker** and **Edit Worker**.
See [password access](docs/password-access.md#controller-workers) for update and storage behavior.


For verification/publication failures, logs now identify the failed operation and
safe filesystem cause, including OS error codes when available. Task details
retain that diagnostic for newly recorded failures. See
[Operational diagnostics](docs/controller.md#operational-diagnostics) for log
commands and operation names. When piping `docker logs`, use `2>&1` so stderr is
included in the filter.

## Iroh worker connectivity

Set a worker service password, enable Iroh in its Settings page, and copy its
Endpoint ID. In Controller, select Iroh when adding a worker and enter the ID and
that password. No ticket, public IP, or proxy port is needed. Update the saved
Controller password manually after changing it on the worker. Removing the worker
password disables iroh and closes its tunnels; rotation preserves existing tunnels.

Preserve each application's persistent data directory, including its private
`iroh.key`. See [Iroh setup and authentication](docs/iroh.md) in the source
repository for protocol details and verification commands.
