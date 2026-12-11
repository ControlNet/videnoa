# agy review of 3e0ab7b, verified (2026-12-11)

agy (Antigravity, driven from Herdr) reviewed `dev` at `3e0ab7b`, read-only,
and reported 69 findings (11 P1, 37 P2, 21 P3). Four read-only subagents then
checked every finding against the code. None of the "P1" items holds as P1;
most severities are overstated.

Summary of verdicts:

- F1–F11: real at P2 are F2 (Abandon during cancel stops the Controller),
  F4 part 3 (resumed data root migration keeps a stale `-wal`), F5 (no
  `.gitattributes`, so Windows builds hash CRLF migrations; latent), F6
  (local Verify/Publish wait on an auth-blocked Worker), F11 (Worker UI lets
  `secure_cookie` be enabled over HTTP). F7, F9, F10 real at P3; F1, F3
  plausible P3; F8 rejected (FFmpeg ignores SIGPIPE; only log truncation).
- F12–F32: 13 confirmed (F14, F15, F24 worth P2), 2 plausible, 6 rejected
  (F13, F18, F21, F22, F26, F27).
- F33–F48: 12 confirmed (all P3 except F38), F47/F48 real but latent or
  local-only, F39 and F43 rejected.
- F49–F69 (31 sub-items): 20 confirmed (all low impact), 2 plausible,
  9 rejected (F51, F57, F59, F61, F62, F67.1, F68.2, F69.2, F69.5).

Per-finding verdicts, triggers and suggested fixes follow.


## Verification of agy review 2026-12-11, P1 findings F1-F11

Repo `~/GitRepos/videnoa`, branch `dev`, HEAD `3e0ab7b`. Read-only. One throwaway
experiment in `<scratch>` (F8).

| id | verdict | one-line reason | fix size |
|----|---------|-----------------|----------|
| F1 | PLAUSIBLE, severity overstated (P3) | Race exists only in a ns-to-us gap (hyper aborts a request once it sees the FIN, and `tcp` is dropped before `_guard`); only a password holder can open a tunnel, and `refuse_through_iroh` is a self-teardown guard, not an auth boundary | S |
| F2 | CONFIRMED, P2 | Abandon while a slow but live Worker answers `stop_remote_job` makes the reload return (Failed, Failed); `finish_cancellation` then returns `IllegalCommand`, which is fatal and stops the Controller | S |
| F3 | PLAUSIBLE (theoretical), P3 | Needs Cancel and Abandon both inside the ms gap between the StartUpload/StartDownload commit and the reload; part 3 (cancel during a transfer does not stop it) is existing design | S |
| F4 | Partly CONFIRMED, P2/P3 | Only part 3 holds: a resumed `Copying` migration leaves a stale `-wal` in the destination when the source no longer has one, and SQLite replays it. Parts 1 and 2 (copying `-shm`, no `pool.close()`) are harmless | S |
| F5 | CONFIRMED as a latent trap, P2 | No `.gitattributes`, the Windows runner checks out CRLF, sqlx 0.8.6 hashes raw bytes. Moving a DB between OSes fails, and adding `.gitattributes` alone breaks Windows upgrades. Already noted in the 12-09 review as unverified | M |
| F6 | CONFIRMED, P2 | The scan-level `worker_health_deferred` filter runs before the reconciler's local-first Verify/Publish; an auth-blocked Worker (no deadline) defers them indefinitely | S |
| F7 | CONFIRMED, P3 | `--param` always injects JSON strings, and `port_data_from_json` rejects them for Int/Float/Bool. This predates `5d404fc` | S |
| F8 | REJECTED (core claim), P3 residual | FFmpeg sets SIGPIPE to SIG_IGN itself (verified with bin/ffmpeg and system 4.4: EPIPE, exit 0), and ffprobe runs with `-v quiet`. The only real effect is a lost stderr tail and log after the first non-UTF-8 line | S |
| F9 | CONFIRMED (code gap), P3 | `readJson` rethrows the raw TypeError from a body cut after the headers. Reachability is low because the create-task body is tiny and arrives with the headers | S |
| F10 | CONFIRMED (gap), P3 | A 5xx or `malformed_response` clears the idempotency key. This needs a commit followed by a 5xx/proxy error or a schema mismatch, which is rare | S |
| F11 | CONFIRMED, P2 | Worker Web lacks the Controller's `5d943f6` guard; enabling it over LAN HTTP means every login loops until `config.toml` is edited | S |

---

### F1. iroh PeerGuard drop race: PLAUSIBLE, real severity P3 (no security impact)

What holds:
- `tunnel.rs:268-280`: `_guard: PeerGuard` removes `local` from `PeerMap` when `serve_stream`
  returns. A QUIC reset makes `copy_bidirectional` return `Err` right away.
- `refuse_through_iroh` (`iroh.rs:175-185`) and `RequestContext::new` (`auth/mod.rs:118-130`)
  look up the live `PeerMap` only, and fall back to `AuthPeer::Http(127.0.0.1)`.

What the reviewer missed:
- Drop order in `serve_stream`: the locals are dropped in reverse order, so `tcp`
  (declared after `_guard`) closes first. The loopback FIN is queued in hyper's socket
  before the guard is removed.
- hyper 1.12 with `half_close` off (the default; `http_server.rs` does not change it):
  `poll_loop` calls `poll_read` before `poll_write` in every iteration, and
  `mid_message_detect_eof` fails the connection on EOF while a request is in flight
  (`proto/h1/conn.rs:493-510`). That drops the service future. `auth::protect` always
  awaits `spawn_blocking`, so the handler (`update_config` / `disable`) can only run
  `refuse_through_iroh` with the guard gone if the FIN lands between the `poll_read`
  and the `poll_write` of one iteration. That window is nanoseconds to microseconds.
- Impact: the tunnel's CONNECT already requires the Worker password. A password holder
  over iroh has the whole API except these two routes, and those routes are refused only
  so a request cannot cut its own tunnel (`c3f316c`, see
  `agy-review-fixes-worker-transport-2026-12-05.md` "Iroh self-teardown"). It is not an
  authorization boundary. Charging failures to `Http(127.0.0.1)` (the `spawn_blocking`
  verification finishes even after the future is dropped) lets a password holder lock out
  local or reverse-proxied HTTP clients for 300 s. They could do worse by changing the
  password.

Fix (S, optional): add an `Extension(ViaIroh)` layer to the router built in `iroh.rs:148`.
`refuse_through_iroh` checks for the marker, and `RequestContext::new` fails closed
(Unavailable) when the marker is present but `peers.get` is `None`.
Files: `crates/core/src/server/iroh.rs`, `crates/core/src/server/auth/mod.rs`,
`crates/core/src/server/mod.rs` (the `update_config` call site).

### F2. Abandon racing `cancel_submission`: CONFIRMED, real severity P2

- `recovery/submission.rs:252-281`: after `reconcile_submission_cancellation` commits
  Submitting -> Processing (Accepted) or -> Staged (NotAccepted), `stop_remote_job`
  makes up to three Worker calls (`cancel_job`, `job`, `cancel_job`). The code then
  reloads `task` and `attempt` with no status check and calls `finish_cancellation`.
- `Lifecycle::abandonable` allows Processing and Staged, and `operations/tasks.rs:48`
  `abandon` has no stage coordination. `fail_lifecycle` keeps `cancel_requested_at_ms`.
  An Abandon while the Worker calls are in flight therefore makes the reload return
  (Failed, Failed) with a fresh version, so the CAS guard does not catch it.
- `LifecycleService::finish_cancellation` -> `destination(Failed, FinishCancellation)` ->
  `IllegalCommand` -> `RecoveryError::Lifecycle(IllegalCommand)` is not retryable
  (`orchestration.rs:91-128`, and the test at line 217 pins it as fatal). `recovery_scan.rs:61`
  returns `Err`, so the runtime exits. A restart recovers, because the task is terminal and
  `reconcile_task` skips it.
- Second branch: a non-worker-level 4xx from `delete_file` calls `fail_recovery` with
  `LifecycleFailure::terminal(task.status = Failed, ...)`. Its only guard is
  `task.status != failure.expected_status()`, so it rewrites the Abandoned failure to
  `CleanupFailed`. This is cosmetic.
- Trigger: an operator clicks Abandon while the Worker is alive but slow, in the Accepted
  branch only. A dead Worker makes `stop_remote_job` error and defer before the reload, and
  the NotAccepted branch makes no Worker calls, so its gap is tiny. With a slow Worker the
  window is seconds. Rare.
- The other `finish_cancellation` callers (`submission.rs:170,179`, the Processing and
  Uploading..Verifying arms of `reconcile_cancellation`) pass the snapshot loaded at the
  start of the pass, so an Abandon in between makes their CAS miss, and that error is
  retryable. Only the reload in `cancel_submission` is affected, so the guard belongs there.

Fix (S): after the reload in `cancel_submission`, return `RecoveryCommandKind::Terminal`
if `task.status.is_terminal()`, otherwise `RecoveryError::Conflict` (retryable) if
`Lifecycle::cancellation(task.status).is_err()` or `task.cancel_requested_at.is_none()`.
File: `crates/controller/src/recovery/submission.rs`. Add a test with a store where abandon
lands between `stop_remote_job` and the reload.

### F3. Cancel + Abandon racing StartUpload/StartDownload: PLAUSIBLE (theoretical), P3

- Part 1: the gap between the `advance(StartUpload)` commit (`upload.rs:39-46`) and the
  `snapshots()` reload (`:47`) is two SQLite SELECTs. The operator would need Cancel and
  then Abandon, and the Abandon must carry the version written by Cancel, both inside that
  gap. Not reachable by a human in practice. If it happened, the consequences described
  (fatal `IllegalCommand` from `fail`, or a retry written onto a Failed row) do follow, since
  `snapshots()` only checks that the task and attempt statuses agree.
- Cancel or Abandon during the long transfer itself is safe: the stale snapshot's version
  makes every later write (`FinishUpload` with `cancel_requested_at_ms IS NULL`, `fail`,
  `schedule_transfer_retry`) a CAS Conflict, which is retryable.
- Part 2 (`schedule_transfer_retry` has no stage allowlist): only reachable through part 1.
- Part 3 (a cancel between `reconcile_task_id` and `upload()` still runs the transfer):
  the transfer executor never checks cancellation mid-flight, by design. A cancel one
  second into an upload behaves the same way (it finishes, then `FinishUpload` conflicts
  and the cancel runs). Not a new defect.

Fix (S, cheap hardening): after each post-advance reload in `upload.rs` and `download.rs`,
return `TransferError::Conflict` unless the status is Uploading or Downloading and
`cancel_requested_at` is `None`.

### F4. Data-root migration copies WAL/SHM: partly CONFIRMED (part 3 only), P2/P3

- `migrate_data_root` runs in `config/bootstrap.rs:94` before `Database::open`
  (`main.rs:189`), so this process has no connection open during the copy. The previous
  process has exited.
- Part 1 (copying `-shm` is invalid; races with a closing connection): REJECTED. No
  connection is live, and SQLite rebuilds the wal-index when the first connection takes
  the DMS lock, so a stale `-shm` is harmless. `iroh.lock` is an fd lock
  (`transport/src/identity.rs:28`), so copying it is harmless too. The "-shm disappears
  after close" race noted in `subagent-review-2026-12-09.md` is an in-process test artifact.
- Part 2 (`main.rs` never calls `pool.close()`): REJECTED as a defect. A quiescent
  DB+WAL pair is a valid crash-consistent state, and copying both is correct. Closing the
  pool would delete the WAL on the last close, which makes part 3 more likely, not less.
- Part 3: CONFIRMED. `prepare_destination` resumes a `Copying` marker, and `copy_directory`
  overwrites matching files but never removes destination files the source no longer has.
  Trigger: a migration fails part-way (ENOSPC, permissions) after copying
  `controller.sqlite3-wal`. The operator reverts `paths.data_root` in the old root's
  `controller.toml` (bootstrap reads it from that file, `config/bootstrap.rs:44`, so a revert
  is possible while startup fails) and runs the Controller there, or opens the DB with `sqlite3`, and the source WAL is checkpointed or deleted. A
  later retry to the same destination copies the newer main DB next to the old WAL. SQLite
  replays the old WAL's valid frames (nothing in the WAL header ties it to the DB file),
  which reverts pages and corrupts the database. Rare (needs a failed migration plus a
  revert or manual sqlite3), but the result is data corruption.

Fix (S): when resuming a `Copying` migration, empty the destination except
`MIGRATION_MARKER` before `copy_directory`, or at least delete destination
`controller.sqlite3-wal`/`-shm` when the source has none. File:
`crates/controller/src/config/root_locator.rs`. Skipping `-shm` is fine but optional.
No `VACUUM INTO` and no `main.rs` change needed.

### F5. No `.gitattributes`, CRLF sqlx checksums on Windows: CONFIRMED (latent), P2

- No `.gitattributes` in the repo. `release.yaml:363-393` (`package-controller-windows`) runs
  `actions/checkout` on `windows-latest` with no `core.autocrlf` override. Git for Windows on
  the runner image defaults to `core.autocrlf=true`, so `*.sql` are checked out CRLF.
- `sqlx-core 0.8.6` `migrate/migration.rs:25`: `Sha384::digest(sql.as_bytes())`, no
  normalization. `database.rs:11` embeds via `sqlx::migrate!` and `:104` runs
  `MIGRATOR.run`, which rejects an applied migration whose checksum differs
  (`VersionMismatch`).
- I did not inspect the shipped `videnoa-controller-v0.1.11-windows-x86_64.zip` (12 MB):
  the brief allowed only release metadata. The reviewer's binary check fits the mechanism.
- Consequences: (1) a `controller.sqlite3` moved Windows <-> Linux/Docker refuses to start;
  (2) adding `.gitattributes` by itself would make every existing Windows install fail at
  startup after upgrade. `subagent-review-2026-12-09.md:152-154` already says to check
  before adding line-ending normalization.
- Severity: P2. Nothing fails for a user who stays on one OS today. The trap is in a future
  fix, or in moving a Controller from Windows to Docker.

Fix (M, owner's call): `.gitattributes` with `crates/controller/migrations/*.sql text eol=lf`,
plus a one-time startup rewrite in `database.rs` before `MIGRATOR.run`: for each applied row
whose checksum equals SHA-384 of the CRLF form of an embedded migration, store the LF
checksum. Alternative with no shim: pin CRLF-free checkout only in CI
(`git config --global core.autocrlf false` before checkout) and accept that existing Windows
installs need the same rewrite anyway. Both need a decision; the rewrite is a compatibility
shim the user would have to approve.

### F6. Scan-level health deferral blocks local-first Verify/Publish: CONFIRMED, P2

- `recovery_scan.rs:105-113` skips any non-queued task whose Worker is `!online` and either
  has a future `next_health_check_at` or has none with `health_retry_count > 0`.
- `reconciler.rs:168-173` + `local_first.rs` deliberately emit Verify/Publish/Cleanup before
  touching the Worker for non-cancelled tasks (knowledge `videnoa-controller-task-13.md:30`:
  "allowing local publication to converge while an offline worker becomes a durable
  remote-cleanup retry"). The scan filter undoes that.
- Normal flow (Download -> Verify -> Publish inside one `advance_task_inner` loop) does not
  hit it. It bites when a task sits in Verifying/Publishing at a scan: after a restart
  mid-publication, after a retryable publish error, or after a retry of `publication_failed`.
- An auth-blocked Worker (`workers/health.rs:233`: `next_health_check_at = None`) defers
  indefinitely, until the registration is edited or the Controller restarts. With
  backoff, the task advances only if a scan lands while a probe is still running, which
  almost never happens when connections are refused fast.

Fix (S): in `fill`, skip `worker_health_deferred` when `task.cancel_requested_at.is_none()`
and the status is Verifying or Publishing. Keep it for RemoteCleanup, which calls the
Worker. File: `crates/controller/src/recovery_scan.rs`. Test: an auth-blocked Worker plus
a Publishing task still publishes.

### F7. `videnoa run --param` on Int/Float/Bool ports: CONFIRMED, P3

- `crates/app/src/lib.rs:603` inserts `Value::String` for every param.
  `WorkflowInputNode::from_params` passes it through and `execute` calls
  `port_data_from_json` (`executor.rs:374-399`), which requires `as_i64`, `as_f64` or
  `as_bool`. `--param scale=4` on an Int port fails at execution.
- Not a regression from `5d404fc`: the parent commit had the same `Value::String` insert.
  The removed dynamic `--<port>` flags fed the same function.
- `--param ports=x` clobbers the port list (user error, minor); `--param =x` is accepted
  and ignored (harmless).
- CLI only; the server's job and batch paths send typed JSON.

Fix (S): in `inject_params_into_workflow_input`, look up each key's `port_type` in that
node's `params["ports"]` and convert (Int `i64`, Float finite `f64`, Bool, as `constant.rs:96`
already parses strings). Reject the key `ports` and empty keys. File: `crates/app/src/lib.rs`.

### F8. Non-UTF-8 stderr kills FFmpeg with SIGPIPE: REJECTED (core claim), P3 residual

- The loop does break on `InvalidData` (`subprocess.rs:115-122`, `video_input.rs:730-744`)
  and drops `ChildStderr`.
- FFmpeg ignores SIGPIPE itself. Experiment (`verify-a/mk2.py`): I made an AVI with a
  non-UTF-8 `title` tag, decoded it with `-re`, read stderr strictly as UTF-8, and closed the
  pipe at the bad line. FFmpeg kept running about 1.4-2 s, and `strace` shows it setting
  `SIGPIPE` to `SIG_IGN`, then 46 writes returning `EPIPE`. Exit code 0 with
  `bin/ffmpeg` and with system FFmpeg 4.4.2. No exit 141.
- Other children drained by `StderrTail` or the `video_input.rs:732` loop: ffprobe runs with
  `-v quiet` (`video_input.rs:243`), so it prints no metadata to stderr. The frame decoder,
  preview encoder, NVENC probe and encoders are all `ffmpeg`, which ignores SIGPIPE.
  mkvmerge `--identify` writes JSON to stdout. nvidia-smi output is ASCII. None of them can
  be killed this way.
- Paths from workflow JSON are UTF-8, so the non-UTF-8 path trigger is not reachable either.
  Non-UTF-8 metadata tags (old AVI INFO in Shift-JIS/CP1252) are.
- Real residual: after that line, nothing more is logged and the failure tail stays frozen,
  so a later FFmpeg error message is missing from the job error. Diagnostics only.

Fix (S, optional): read with `read_until(b'\n')` + `String::from_utf8_lossy` in both loops.

### F9. `readJson` rethrows raw TypeError/DOMException: CONFIRMED (code gap), P3

- `controller-web/src/api/client.ts:179-186` maps only `SyntaxError`. `send()` maps network
  errors, but a body cut after the headers rejects `response.json()` with a raw `TypeError`.
- `ManualTaskDialog.tsx:100` rethrows non-`ApiClientError`. The intent stays `state: "ready"`,
  so `beginSubmission` makes a new key on the next click, and the Controller has no
  output-path uniqueness, which gives a duplicate task. Hooks such as
  `useWorkersData.ts:117` rethrow before `setLoading(false)`, so the view sits on Loading
  until the next invalidation refetch. The abort `DOMException` is already handled there by
  `if (controller.signal.aborted) return`.
- Reachability: the create-task 201 body is a few hundred bytes and normally goes out
  with the headers, so a cut between them is rare.

Fix (S): in `readJson`, map `TypeError`, `DOMException` and `TimeoutError` to
`ApiClientError("network_failure", null)`. File: `controller-web/src/api/client.ts` (+ test).

### F10. ManualTaskDialog clears the key on 5xx / malformed: CONFIRMED (gap), P3

- `ManualTaskDialog.tsx:101-106` keeps the intent ambiguous only for `network_failure`.
- Real cases: a proxy 502/504 after the Controller committed (the Controller answers in
  ms, so a proxy timeout is unlikely; a restart mid-request is the realistic one), a 500
  after `insert_task_with_idempotency` committed, or a 201 whose body fails the client
  schema (version skew). Each clears the key, and the next click can duplicate the task.
- Rare, but the fix is one condition and is safe, because replaying the same key is idempotent.

Fix (S): mark ambiguous when `error.status === null || error.status >= 500 ||
error.status < 300 || code is network_failure or malformed_response`. Clear only on a
definitive 4xx. Bundle with F9. File: `controller-web/src/tasks/ManualTaskDialog.tsx`.

### F11. Worker Web allows `secure_cookie` over plain HTTP: CONFIRMED, P2

- Controller Web got the guard in `5d943f6` (`SettingsEditor.tsx`:
  `fields.secureCookie && !settings.secure_cookie && window.location.protocol === "http:"`).
  Worker Web has none (`web/src/auth/AccessSettings.tsx:64` checkbox,
  `web/src/pages/settings/SettingsPage.tsx:215` `handleSave`).
- The server applies the change right away (`auth.reconfigure`). Existing sessions are
  deleted on the next request (`auth/mod.rs:585`, `secure != policy.secure_cookie`), and new
  login cookies carry `; Secure` (`:221`). Browsers drop them on `http://192.168.x.x`, so
  every login loops. (I did not check whether the desktop webview accepts `Secure` cookies on
  `http://127.0.0.1`; WebKit-based webviews historically do not.) Recovery means editing `config.toml`,
  or a `PUT /api/config` with a Bearer token from curl.
- Self-inflicted and recoverable, so P2 rather than P1. It is the Worker twin of the
  Controller item fixed on 12-09.

Fix (S): mirror `5d943f6` in `SettingsPage.tsx` `handleSave` (or inline in `AccessSettings`).
Refuse turning it on when the saved config has it off and `window.location.protocol ===
"http:"`, and show an inline i18n error. Add a vitest like `SettingsPage.test.tsx` in
controller-web.

---

### Severity summary

The reviewer filed all eleven as P1. Real: P2 for F2, F4 (part 3), F5, F6 and F11; P3 for
F1, F3, F7, F9 and F10. F8's stated failure does not happen. No finding is P1.

## Verification of agy review findings F12-F32 (dev @ 3e0ab7b)

Read-only. No cargo in the repo. Experiments only under
`<scratch>`. F14-F19 and F20-F24
were checked by two forked subagents (their reports are folded in below);
F12, F13 and F25-F32 were checked directly.

### Summary

| id | verdict | one-line reason | fix |
|---|---|---|---|
| F12 | CONFIRMED (P3) | `fs::copy` keeps 0400, then the write-open fails; reproduced. Needs a file the operator made read-only, and the failure is sticky on resume | S |
| F13 | REJECTED | Not a regression: startup never had this check before 95ca12d, 6b47962 removed it on purpose (12-09 note), and Settings already rejects the layout. Only a hand-edited toml gets there | - |
| F14 | CONFIRMED (P2) | A wired `source_path` replaces the decoder path in the overwrite check, so `output_path == VideoInput.path` passes and the persist replaces the input | S |
| F15 | CONFIRMED (P2) | Above 210 with an average >= 70, `r_frame_rate` is kept. Reproduced 342 vs ~118 (2.9x frames); the 90000/1 + avg >= 70 case was not reproduced | S |
| F16 | CONFIRMED (P3) | Runtime drop waits for the `getaddrinfo` blocking thread, so Cancel is delayed about 10-30 s. It does not hang forever | S |
| F17 | CONFIRMED (P3) | Only a cancel after the last frame waits for the FFmpeg flush and `mkvpropedit`; an earlier cancel kills FFmpeg. The output is still discarded | S |
| F18 | REJECTED | FFmpeg rejects oversized pictures (about 268 Mpx max) and dimensions are C ints, so neither the overflow nor the 30 GB allocation can happen | (S optional cap) |
| F19 | CONFIRMED, narrowed (P3) | A wrong output shape panics in `crop_output`, but the panic is caught and only fails the job. The "non-contiguous" part is wrong | S |
| F20 | CONFIRMED (P3) | The config read lock is held across `inspect_onnx`. A waiting writer stalls every request, but only for as long as the inspect takes | S |
| F21 | REJECTED | hyper 1.12 sees EOF on the closed loopback socket and drops in-flight handlers, so `api_task` ends | (S optional timeout) |
| F22 | REJECTED | `AUTH_DEADLINE` (20 s) closes connections that never authenticate. Stream-permit exhaustion is a known, tested, bounded case | (S optional) |
| F23 | PLAUSIBLE (P3) | Browsers send a normalized Host. Only a proxy that rewrites Host to `host:443` hits it, and the Worker docs don't cover a proxy | S |
| F24 | CONFIRMED (P2) | The Controller `cookie()` still uses `to_str()`. The same bug was fixed on the Worker in 74cd480 | S |
| F25 | PLAUSIBLE (Windows, P3) | Only if the operator retypes the same root in another spelling (case or `\\?\`). The scheduler then can't resume until restart; the restart fixes it | S |
| F26 | REJECTED | Part 1: the race exists but does no harm, because pause blocks Upload/Submit and only Download creates the cache workspace. Part 2: the `set_paused` stale read is caught by the version check | (S optional) |
| F27 | REJECTED | Rust std `fs::symlink_metadata`/`canonicalize` already go through `maybe_verbatim` on Windows; only the `renamore` call needed 8129e25 | - |
| F28 | CONFIRMED (P3) | `pause_for_shutdown` waits with no bound while a submit holds the read lock, and that wait comes before the 30 s drain (default worst case ~15+30 s). The "keeps admitting stages" part is false | S |
| F29 | CONFIRMED (P3) | Lowering `health_seconds` keeps old `next_health_check_at` deadlines until they expire. Only probe cadence is affected; stage failures still mark the worker offline | S |
| F30 | CONFIRMED (P3) | `defer_rejected_worker` reloads the worker and rewrites the same auth-blocked state, which bumps the version and wakes a re-probe. The number of extra probes is limited by in-flight transfers | S |
| F31 | CONFIRMED (P3) | `last_error` is not cleared on a credential edit, so a disabled worker stays offline/auth-failed. Its tasks still drain, but Discard skips its Worker folder (`online` check) | S |
| F32 | CONFIRMED (P3) | After Abandon from Submitting, Discard deletes the Worker folder without checking for a job found by submission key, against its own docstring | S |

---

### F12 — CONFIRMED, severity overstated (P3), fix S

- **Code** (`crates/controller/src/config/root_locator.rs:398-405`):
  - `fs::copy` copies the source mode bits.
  - a05c0b7 then changed the sync to `OpenOptions::new().write(true).open(dst)`.
  - Before a05c0b7 it used `File::open` (read only), and fsync on a read-only fd works on Linux.
- **Linux experiment** (`verify-b/f12/t.rs`, uid 1008): a 0400 source copies to a 0400 destination.
  - The write-open then fails with `EACCES`.
  - The read-open plus `sync_all` succeeds.
  - Re-running `fs::copy` onto the existing 0400 destination also fails with `EACCES`.
- **Trigger** (non-root Linux):
  1. The operator `chmod 0400`s any file in the data root.
  2. The operator changes `data_root` in Settings and restarts.
  3. `migrate_data_root` fails and the Controller refuses to start. It keeps failing at every start, because `controller.toml` already names the new root.
- **The failure is sticky:** after chmod-ing the source back, the resumed copy still fails on the 0400 file left in the destination. The operator must fix or delete the destination copy too.
- **Other platforms:**
  - Windows: `CopyFileExW` copies `FILE_ATTRIBUTE_READONLY`, so `attrib +R` files fail the same way. Before a05c0b7, Windows failed on *every* file, so a05c0b7 is a net fix there.
  - Docker (root): not affected.
- **Directories:** `set_permissions(dir)` runs before the recursion, so a 0500 source subdirectory blocks its own children. This predates a05c0b7, and the app itself only creates 0700 directories.
- **Why P3:** it needs the operator to make data files read-only. It fails safe: the source is untouched and the error names the path.
- **Minimal fix:**
  - Create or truncate the destination with write access. On resume, remove an existing destination file first.
  - Copy with `io::copy`, then `sync_all`.
  - Apply the source permissions after the sync, and for directories after the recursion.
  - The narrower alternative is to keep a read-handle sync on Unix and write-open only on Windows. That still leaves read-only files on Windows.
- **Files:** `crates/controller/src/config/root_locator.rs`, with a unit test using a 0400 file.

### F13 — REJECTED

- **Not a regression.** Before the swarm (`95ca12d^`), startup called only `private::prepare_root(temp_root)`, with no containment check. 95ca12d added the destination checks at startup, and 6b47962 removed them one day later on purpose. `.omo/knowledges/subagent-review-2026-12-09.md` records this: "Destination checks now live in the Settings change only; startup prepares the active cache root as before". The aim was to avoid refusing to start upgraded installs.
- **Settings already covers it.** `validate_root_transition` (`config.rs:39-69`) rejects a cache root that contains the data root.
- **Only a hand edit gets there.** The scenario needs a hand-edited `controller.toml`. The restored check would block that exact layout (`/srv/videnoa` contains `/srv/videnoa/data`). But startup trusts hand-edited roots in general: a hand-edited `cache_root = /home/user` that does not contain the data root is chmodded to 0700 just the same.
- **Risk:** adding it at startup could refuse to start an install configured that way earlier, which is exactly what 6b47962 avoided.
- **Data safety:** the cache-root cleanup only removes directories named by a TaskId (`paths/temp.rs`), so there is no risk to the data root inside it.

### F14 — CONFIRMED (P2 fair: unlikely, but destroys the input), fix S

- **Code:**
  - `compile_context.rs:270-283` replaces the decoder path with a wired `source_path` in `EncoderConfig.source_path`.
  - `ensure_output_is_not_source` (`video_output.rs:172-180`, called at `:856`) then compares only that path with `output_path`.
  - No other same-file guard exists.
- **Trigger:** `VideoInput.path = X`, `VideoOutput.source_path` wired to another file Y, `output_path = X`. `staged.persist` (`:981`) then replaces X. On Linux the job even completes.
- **Fix:** in `encoder_config`, also reject `same_file::is_same_file(decoder_source_path, &output_path)`, and add a unit test.
- **Files:** `crates/core/src/nodes/compile_context.rs`, optionally `video_output.rs`.

### F15 — CONFIRMED (P2), fix S

- **Code:** `select_frame_rate` (`video_input.rs:108-126`) keeps `r_frame_rate` when it is above 210 and the average is >= 70 or missing. The chosen rate goes to the decoder as `-vsync cfr -r` (`:620-623`).
- **Reproduction** (subagent, in the scratch dir): a 171 fps source with about 30% of frames dropped.
  - The `.mp4` probes as `r_frame_rate=342/1`, average about 117.9, so Videnoa picks 342.
  - `ffmpeg -vsync cfr -r 342` emits 1024 frames, against 353 real frames; `-r 117.9` emits 355.
  - The same clip as `.ts` reports 342/171 and also takes 342.
- **Not reproduced:** the review's `90000/1` + avg >= 70 example ("900,000 frames").
- **Fix:**
  - Above 210, use the average whenever it is clearly lower (for example below 0.9 × r).
  - With no usable average, fail clearly or warn rather than pass a timebase-sized `-r`.
  - Add a test with `r=342/1, avg=15885000/134737`.
- **Files:** `crates/core/src/nodes/video_input.rs`.

### F16 — CONFIRMED, P3 (bounded, not a hang), fix S

- **Mechanism** (checked in the locked dependency sources):
  - reqwest 0.12.28 has no hickory feature, so it uses hyper-util `GaiResolver`, which runs `getaddrinfo` via `spawn_blocking` (`connect/dns.rs:118`).
  - In tokio 1.54.1, `Runtime::drop` waits with no timeout for blocking threads (`runtime/blocking/pool.rs:314-346`).
- **Effect:** `block_on_http` (`core/src/node.rs:198-221`) returns from `block_on` on cancel or timeout, then sits in the drop until glibc's lookup gives up. That is roughly 10-30 s by default.
- **Fix:** `let r = rt.block_on(fut); rt.shutdown_background(); r`.
- **Files:** `crates/core/src/node.rs`.

### F17 — CONFIRMED, P3, fix S

- **Code:** `finish_unless_cancelled` (`video_output.rs:956-981`) calls `child.wait()` with no cancel polling. On the direct-mux path it runs `mkvpropedit` (`:1375-1413`, no timeout) before checking for a cancel.
- **Narrow window:** a cancel before the last frame drops the encoder, which kills FFmpeg (`streaming_executor.rs:316-331`, `video_output.rs:1026-1034`). So only a cancel during finalization waits. For MKV, the direct path is used only when mkvmerge cannot read the source.
- **Fix:** check `is_cancelled()` before `add_mkv_statistics_tags`. Optionally use the existing `wait_unless` for `child.wait()`.
- **Files:** `crates/core/src/nodes/video_output.rs`.

### F18 — REJECTED (optional hardening)

- **Probe tests:** ffprobe rejects y4m headers of 100000², 40000², 2147483647², and 1000000x200 with "Picture size ... is invalid". FFmpeg zeroes invalid sizes, which hits Videnoa's existing zero check.
- **No overflow:** the largest sizes accepted (16000², 64000x4000) need at most about 1.6 GB per frame, with no `usize` overflow.
- **Optional:** a 16384 cap in `extract_metadata` is hardening, not a bug fix.

### F19 — CONFIRMED (narrowed), P3, fix S

- **Wrong part:** the model output is always rebuilt with `ArrayD::from_shape_vec` (`frame_interpolation.rs:1443-1452`). It is therefore contiguous, and the `as_slice().unwrap()` claim is wrong.
- **Right part:** `crop_output` (`:1493-1517`) slices without checking the shape. A too-small output panics when there is padding; with no padding, a wrong shape passes through unchecked.
- **Not a Worker crash:** no `panic = "abort"` is set, and stage panics are caught (`streaming_executor.rs:290-303`), so only the job fails, with a "panicked" message.
- **Fix:** check `shape == [1,3,padded_h,padded_w]` at the start of `crop_output`, as `FrameInterpolationInference` does at `:773-776`.
- **Files:** `crates/core/src/nodes/frame_interpolation.rs`.

### F20 — CONFIRMED, severity overstated (P3), fix S

- **Code:** `inspect_model` (`core/src/server/mod.rs:3196-3207`) holds `config.read()` across `path.exists()` and across `spawn_blocking(inspect_onnx)`, which does a full `std::fs::read` and a decode.
- **Why everything stalls:**
  - tokio's `RwLock` is fair, so a queued `update_config` writer (`:2397`) blocks new readers.
  - Every request takes a read lock in `auth::check_host` (`auth/mod.rs:907-911`).
- **Effect:** while a Settings save waits, all requests, including `/api/health`, stall until the inspect ends. Normally that is under a second to a few seconds. The Controller marks the Worker offline only if the stall outlasts `health_seconds`. The FIFO case needs a local operator.
- **Fix:** release the guard before I/O, as `list_models` and `list_presets` do. Optionally check `is_file()`.
- **Files:** `crates/core/src/server/mod.rs`.

### F21 — REJECTED

- **Shutdown order:** `RuntimeInner::shutdown` (`core/src/server/iroh.rs:28-41`) cancels `api_stop`, then `server.shutdown()`. That cancels every tunnel stream task (`transport/src/tunnel.rs:153-158`) and drops the loopback TCP.
- **Why the premise is wrong:** in hyper 1.12 (`proto/h1/dispatch.rs:173`, `conn.rs:493-509`), the HTTP/1 dispatcher polls the read side while a response is pending. Half-close is off by default, so EOF ends the connection and drops the handler future, and `api_task` completes. A stalled request body errors the same way.
- **Remaining gap:** a pipelined second request whose bytes are already buffered. Even then the wait is bounded by the handler's own runtime.
- **Optional hardening:** a timeout plus `abort()` on `task.await` in `iroh.rs:37`.

### F22 — REJECTED

- **Part 1:** a connection that never authorizes is closed by `AUTH_DEADLINE` (20 s, `tunnel.rs:131-147,162`) even when writing the rejection fails. Keeping authorized connections open on rejection is intended (`agy-review-fixes-worker-transport-2026-12-05.md`).
- **Part 2:** the 100-streams-per-connection default is real (noq-proto 1.4.0). But this exact attack, many CONNECTs with a zero receive window, is the existing test `rejected_connects_to_a_zero_window_peer_release_their_stream_permits` (`tunnel.rs:693`). Permits come back within about 20 s.
- **Remaining:** an attacker who keeps reconnecting needs the EndpointId and matches the 64-connection pre-auth DoS surface already accepted on 12-05.
- **Optional:** a per-connection stream limit before a connection is authorized.

### F23 — PLAUSIBLE (P3), fix S

- **Code:** the Worker's `same_origin` (`core/src/server/auth/mod.rs:131-147`) compares the normalized Origin against the raw Host.
- **Why a direct browser is fine:** browsers send a lowercase Host without a default port, so direct access works.
- **Trigger:** only a proxy that rewrites Host (for example `proxy_set_header Host $host:$server_port`).
- **Context:** the Worker docs don't describe running it behind a proxy.
- **Extra hardening items in the review** (duplicate headers, path or userinfo in Origin) cannot be produced by a browser.
- **Fix:** reuse the Controller's `valid_origin` (`controller/src/auth/boundary.rs:124-162`).
- **Files:** `crates/core/src/server/auth/mod.rs` plus tests.

### F24 — CONFIRMED (P2: unlikely trigger, but a total login loop with no in-app workaround), fix S

- **Code:** `controller/src/auth/boundary.rs:94-102` calls `to_str()` on the whole Cookie header. hyper passes non-ASCII bytes through, and browsers send UTF-8 cookie values set via `document.cookie`. This is the same premise as the Worker fix 74cd480.
- **Trigger:** another app on the same host name, for example Jellyfin on the same NAS IP, sets a UTF-8 cookie.
- **Effect:** every authenticated call returns 401, and the session route (`auth/http.rs:244-252`) expires `videnoa_session`.
- **Fix:** port the Worker's byte-level parser (`core/src/server/auth/mod.rs:148-161`) and its tests.
- **Files:** `crates/controller/src/auth/boundary.rs`.

### F25 — PLAUSIBLE (Windows only, not run), severity overstated (P3), fix S

- **Code:**
  - On Windows `ConfigBootstrap::open` canonicalizes the workspace, so `state.config.paths.data_root` is `\\?\C:\...\data`, and a fresh `controller.toml` stores that verbatim form too.
  - `validate_path_transition` (`operations/settings.rs:220-224`) and `response()` (`:192-193`) compare with raw `PathBuf` `!=`.
  - `validate_root_transition` uses `paths_equal`.
- **Trigger:** the operator pauses and retypes the same root in another spelling (plain `C:\...` or different case).
  1. The save is accepted and `restart_required = true` is reported.
  2. Resume then fails with "pause the scheduler before changing paths". `set_paused` resends the saved (new-spelling) paths, and they still differ from the startup ones.
  3. A restart clears it. Bootstrap's `migrate_data_root` returns early via `paths_equal`, and the duplicate `retained_private_roots` entry is harmless.
- **Why P3:** this needs the operator to retype a path the UI shows correctly already. Unchanged saves compare verbatim to verbatim and pass.
- **Context:** on any OS, after a *real* path change the scheduler also cannot be resumed until restart. That looks intended.
- **Fix:** use `paths_equal` for `changing` in `validate_path_transition` and in `response()`'s `restart_required`, and optionally in `bootstrap.rs:74-77`.
- **Files:** `crates/controller/src/operations/settings.rs`, optionally `config/bootstrap.rs`.

### F26 — REJECTED (part 1: the race exists but does no harm; part 2: the version check prevents it), optional fix S

- **Part 1, the race is real:**
  - `validate_path_transition` counts active tasks (`settings.rs:226-246`) before `_admission = lock_settings()` (`:114`), and it checks the *requested* pause, not the current one.
  - `reserve_next` takes no admission lock, so in a window of about a millisecond (the count query plus `build_config`) a task can be reserved, or an upload admitted.
- **Part 1, but nothing observable follows:**
  - The new paths only take effect after a restart, and the commit sets `paused`.
  - `Scheduler::admit` (`scheduler/service.rs:115-133`) blocks only Upload and Submit while paused. A task reserved in the window therefore stops at Reserved. An upload admitted in the window makes `lock_settings` wait for it, then stops at Staged.
  - Nothing in a task's life creates a cache-root workspace before Download: `temp_workspace(task.id, true)` appears only in `scheduler/download.rs:189`, and publication and cleanup open it with `create=false`. So the task has nothing in the old cache root.
  - After restart it continues against the new roots. A data-root change copies the DB at startup, so the task row moves with it.
- **Part 1, optional hardening:** repeat the active count after `_admission` is held, before `commit`. Size S.
- **Part 2, rejected:** `set_paused` reads `record` and `configured_paths` outside `settings_lock`, but `apply` compares `record.version` with the caller's `action.version` inside the lock, and `commit` is CAS on that version.
  - Any commit between the unlocked read and the lock makes the current version larger than `action.version`, which gives a 409.
  - Versions only increase, and the client can only send a version that already exists, so a stale combination cannot commit.

### F27 — REJECTED

- **Why std calls are fine:** on Windows, Rust std routes `fs::symlink_metadata`, `metadata`, `canonicalize`, `rename`, `remove_*` and `File::open` through `sys::path::with_native_path` → `maybe_verbatim`. `get_long_path` adds `\\?\` for paths of 248 characters or more (`library/std/src/sys/path/windows.rs:42-47,85-110`; `sys/fs/mod.rs:110` for `lstat`). So `boundary.rs:83`, `batch.rs:141` and `completion.rs:77` handle long paths.
- **Toolchain note:** std sources were read from the installed 1.91 toolchain, because the repo pins 1.100.0 with the minimal profile and no rust-src. `maybe_verbatim` long-path handling has been in std since about 1.58 and is still there.
- **Why 8129e25 was still needed:** it covers the `renamore::rename_exclusive` call in `publication_finalizer.rs:93-95`, which bypasses std.
- **Mixed-slash sub-claim:** the paths reaching `windows_verbatim_path` come from canonicalized, `normalize_resolved` roots and resolved media paths, which are always `\\server\share` or `C:\` spellings. Odd spellings like `\/server` never arrive there.

### F28 — CONFIRMED, severity overstated (P3), fix S

- **Code:**
  - `ShutdownCoordinator::shutdown` (`recovery/shutdown.rs:135-151`) awaits `scheduler.pause_for_shutdown()` (a write lock on `submission_admission`) with no bound, before `stop_stage_intake` and `drain(bound)`.
  - `reconcile_submission` (`recovery/submission.rs:35,80-87,121`) holds the admission read guard across `client.run(...)`.
  - That call is bounded by `connect` (= `health_seconds`) plus `request` (= `poll_seconds`) (`main.rs:236-240`, `scheduler/runtime_settings.rs:74-78`).
- **Trigger:** SIGTERM while a submit is in flight to a stalled Worker. The wait comes *before* `drain(bound)` starts, so it adds to the 30 s `SHUTDOWN_DRAIN_BOUND`:
  - with default timeouts (10 s + 5 s), worst case about 15 + 30 = 45 s;
  - with raised `health_seconds`/`poll_seconds`, correspondingly longer.
- **False part:** "background loops ... keep admitting new non-submit stages". After the `select!` in `main.rs:136-145`, the `runtime` future (the orchestrator loop, which calls `fill`) is no longer polled until shutdown returns. HTTP intake is also cancelled first. Only stages already spawned in the `JoinSet` keep running.
- **Consequence:** shutdown takes longer than 30 s. The service manager may SIGKILL, which the SQLite state survives.
- **Fix:** `timeout(bound, pause_for_shutdown())`, call `stop_stage_intake()` regardless, and drain with the remaining budget.
- **Files:** `crates/controller/src/recovery/shutdown.rs`.

### F29 — CONFIRMED (P3), fix S

- **Code:** `WorkerHealthService::run` (`workers/health.rs:78-101`) follows a live cadence change, but `due()` (`:308-313`) and `next_wakeup_delay` (`:284-306`) use the persisted `next_health_check_at`. That was computed with the old cadence (`:211`), and nothing else rewrites it on a settings change. The only other writers are in recovery and in `update_worker` for credential or URL edits.
- **Trigger:** lowering `health_seconds` from 3600 to 10. Online workers are not probed until their old deadline.
- **Why P3:**
  - Offline detection for active work does not depend on the probe: stage failures call `defer_for_worker` and mark the worker offline.
  - Lowering the cadence from a huge value is rare.
  - Only idle offline detection and catalog refresh are delayed.
- **Fix:** when the cadence changes in `run()`, treat enabled online workers as due once. Alternatively, clamp them by `last_seen_at + cadence` in `due()`/`next_wakeup_delay`.
- **Files:** `crates/controller/src/workers/health.rs`.

### F30 — CONFIRMED (P3), fix S

- **Code:** `Reconciler::defer_rejected_worker` (`recovery/reconciler.rs:102-132`) reloads the worker fresh, so its CAS version is current. `defer_for_worker` (`recovery/worker.rs:56-65`) then always writes `offline(..., None, AUTHENTICATION_FAILED)`.
  - `refresh_health` bumps `version` and calls `notify_change(DurableChange::Worker)` (`workers/service.rs:160-164`).
  - `WorkerHealthService` then sees `version != blocked_version` (`health.rs:112-115`) and probes again with the same bad password.
- **Trigger:** password rotated on the Worker while uploads or downloads are in flight. Each transfer that fails with 401 after the health service recorded the block (`orchestration.rs:173-178`) causes one more probe, and each probe is one more failure on the Worker's login limiter.
- **Bounded:**
  - `fill` stops new stages for an auth-blocked worker (`recovery_scan.rs:130-146`).
  - Task-pass 401s use a stale snapshot version and hit Conflict, so they don't bump.
  - Extra probes ≤ number of in-flight transfers. Those transfers already consume the same limiter budget themselves.
- **Real cost:** the Worker may lock out the Controller for up to its window (300 s) after the operator fixes the password.
- **Fix:** in `defer_for_worker`, skip the write when the worker is already `!online && next_health_check_at.is_none() && health_retry_count > 0 && last_error == AUTHENTICATION_FAILED`, and just `report.defer`.
- **Files:** `crates/controller/src/recovery/worker.rs`.

### F31 — CONFIRMED, severity overstated (P3), fix S

- **Code:** `update_worker` (`persistence/worker.rs:70-78`) resets `online`, `next_health_check_at_ms`, `health_retry_count` and `capabilities_json` (including `refreshed_at`) on a password or URL change, but not `last_error`. `recover_disabled_worker` (`recovery/worker.rs:135-145`) returns early while `last_error == AUTHENTICATION_FAILED`.
- **Effect:** a disabled, draining worker keeps showing offline and authentication-failed after its password is fixed.
- **Tasks are not stuck:**
  - With `health_retry_count = 0`, `worker_health_deferred` is false, so stages run with the new password.
  - Any later non-auth failure overwrites `last_error` and unblocks recovery.
  - Re-enabling makes the health service probe and clear it.
  - No drain-path query filters on `online`. The only `online = 1` filters are reservation and scheduling (`persistence/reservation.rs:26`, `persistence/scheduler.rs:83`), which require `enabled = 1` anyway.
- **One concrete effect besides display:** Discard's `delete_worker_folder` (`operations/tasks.rs:127`) returns early unless `worker.online`. While the worker stays in this state, discarding its tasks never removes their Worker folders.
- **Fix:** add `last_error = CASE WHEN (? OR api_url <> ?) THEN NULL ELSE last_error END` and bind accordingly.
- **Files:** `crates/controller/src/persistence/worker.rs`.

### F32 — CONFIRMED (P3), fix S

- **Code:** `delete_worker_folder` (`operations/tasks.rs:118-157`) checks `terminal_job` only when `remote_job_id` is `Some`. Its own docstring, and `controller-task-lifecycle-ops-2026-10-30.md`, say the folder goes only when "the job, if any, has ended".
- **How a task ends Failed with `remote_job_id = None` while a job may exist:**
  - **Abandon** is allowed from `Submitting` with cancel requested (`lifecycle/cancellation.rs:49-57`). The canonical case is a Worker unreachable after `POST /api/run` was accepted. The abandon message itself says "its job may still run".
  - **`RemoteStateAmbiguous` on submit:** a 409, or a whole but undecodable 201 body (`recovery/remote_failure.rs:52-56`, `remote/jobs.rs:49-61`).
- **Trigger:** when the Worker is back online, Discard sends `DELETE /api/files/<task_id>`. The Worker's `delete_file` (`core/src/server/files.rs:157-186`) has no active-job guard, so it does a `remove_dir_all` under the running job. On Windows it would fail instead.
- **Contrast:** retry (`requeue`, `tasks.rs:290-292`) refuses the `None` case for `NewProcessingAttempt` with `RemoteStateAmbiguous`, so it is guarded.
- **Why P3:** the task was given up on anyway, and the orphan job's output is useless. The cost is a failed or garbage Worker job and a broken contract.
- **Fix:** when `remote_job_id` is `None` and `task.submission_started_at.is_some()`:
  - With protocol >= 2, call `client.job_by_submission_key(attempt.attempt.submission_key)`. Delete only on NotFound or a terminal job that passes the identity check.
  - With protocol < 2 or any other answer, keep the folder (return false).
- **Files:** `crates/controller/src/operations/tasks.rs` plus a test.

## Verification of agy review findings F33-F48 (dev @ 3e0ab7b)

Read-only. Code read at HEAD; xyflow 12.12.1 / @xyflow/system 0.0.84 and react-dom 19.3.1
sources in `web/node_modules` read for F37/F38/F39; GitHub API used for the ORT asset digest
(F45) and the latest Windows "Package smoke" job log (F47). Nothing was run in a browser.

| id | verdict | one-line reason | fix size | severity |
|----|---------|-----------------|----------|----------|
| F33 | CONFIRMED (Edit part only) | Edit dialog sends stale fields with the live version, so a second tab/operator's edit is overwritten silently; the Delete part is not a defect | S | overstated: P3 |
| F34 | CONFIRMED | Clearing `num_input` deletes the param, box shows "0", `str*` handles unmount, edges stay; Run fails if left that way | S-M | overstated: P3 |
| F35 | CONFIRMED | Module-level `cachedModels` never refreshes in the SPA; `endsWith` mis-selects e.g. `esrgan.onnx` vs `real_esrgan.onnx` (display only) | S | overstated: P3 |
| F36 | CONFIRMED (narrow) | effect-local `requestId` doesn't cover `handleSave`; a password-change GET answered after a Save can show stale v1 + etag; server data is not reverted | S | overstated: P3 |
| F37 | CONFIRMED (from source; not rendered) | xyflow re-measures handles only on size change/type/position change; NVENC<->x265 swaps handle ids at the same size, so new edges hit error 008 and are not drawn | S | overstated: P3 |
| F38 | CONFIRMED | `PortField` Int/Float are controlled by parsed numbers; React 19 rewrites "1." to "1" and "" back to the old value, so 0.5 / 1.05 / clearing can't be typed normally. Same pattern in CustomNode `ParamEditorControl` (Float/Int) | S | fair (P2/P3) |
| F39 | REJECTED | All four handlers set the busy state before their first `await` and the buttons are `disabled`; React 18+/19 flushes discrete-event updates before the next click event, so a second click never reaches the handler. The toolbar fix was needed because the toolbar had no disabled state at all | - | - |
| F40 | CONFIRMED | Tab/click away within the 300 ms debounce (or while a browse is in flight) and the popup reopens over an unfocused input; `onOpenChange={setOpen}` and no `onBlur` bypass `dismiss()` | S | overstated: P3 |
| F41 | CONFIRMED | `Number("") === 0` and `prefetch_per_worker` allows 0, so a blank field saves 0 silently (every other numeric field has min 1 and fails) | S | overstated: P3 |
| F42 | CONFIRMED (narrow) | A second 403 that arrives after the first refresh has finished refreshes again and rotates the token under the first retry; needs another tab rotating + two overlapping mutations + staggered timing | S | overstated: P3 |
| F43 | REJECTED | Design call, not a bug: continuing the requested batch after an unmount matches intent (close is disabled so the batch finishes; each POST has its own idempotency key); stopping would leave a half-created batch with no UI to resume. Post-unmount setState is a no-op and `onCreated` is `data.retry` | - | - |
| F44 | CONFIRMED (uppercase scheme only) | The field is `<input type="url">`, whose value the browser already strips of leading/trailing whitespace, so the whitespace case is not reachable. `HTTPS://host` passes `new URL()` but fails backend `starts_with("https://")` and returns an opaque 400 `invalid_request` | S | overstated: P3 |
| F45 | CONFIRMED (hardening, already known) | No checksum on the ORT tarball or the TRT wheel (already listed in subagent-review-2026-12-09 under "Suspicions not traced"); the reviewer's ORT SHA-256 matches the GitHub asset digest. The unpinned dependency and the bloated layer exist but only in a build stage, not in the shipped image | S-M | overstated: P3 |
| F46 | CONFIRMED (minor) | 3addd98 put login after both builds, so an expired token fails only after ~35-50 min of building (safe: nothing has been pushed yet). The rate-limit risk is weak because CI smoke already builds both images unauthenticated on every push. Moving login earlier does not conflict with "push both only after both build" | S | overstated: P3 |
| F47 | CONFIRMED (latent) | Mechanism is right: GitHub's pwsh wrapper exits with `$LASTEXITCODE`, and `Write-Warning` does not reset it. But on windows-latest aria2c and 7z are preinstalled (the step took 0.4 s; package_dist logged "downloaded ... using aria2c"), so choco never runs today | S | overstated: P3 latent |
| F48 | CONFIRMED (local tooling) | `cp -a src/.` / `Copy-DirectoryContents` copies `target/`, `lib/`, `bin/`, `models/`, `data/`; `--work-dir` inside `--source-dir` fails. CI works because the workspace is clean. The "private data to /tmp" claim is overstated: the mktemp dir is 0700 and gets removed | S-M | overstated: P3 |

---

### F33 - WorkersPage live version substitution

- `currentEditingWorker` (WorkersPage.tsx:27-29) predates 868e428 (it came in a85b139); 868e428 only
  added `currentDeletingWorker`. Worker deltas from the SSE store replace rows in place
  (useWorkersData.ts reconcileWorkerDeltas), so the substituted row carries the newest version.
- WorkerFormDialog initialises `fields` once (`useState` initialiser, :43-51) and sends
  `version: worker.version` (:93) with the live version. The PUT is a full replacement of name,
  url, enabled and compute_slots.
- The Controller never changes policy fields by itself. `recover_disabled_worker` and the health
  service write only health columns. So only another operator session (a second tab or a second
  admin) can create the lost update. Health probes bump the version, which is why the live version
  is used, and that part is intended.
- Trigger: tab A opens Edit on a worker; tab B changes compute_slots to 4 and saves; tab A presses
  Save without touching slots. A's stale slots value is written with B's version, so there is no 409.
- The Delete part is not a defect. The operator asked to delete that worker, and deleting it after
  someone else re-enabled it is what was confirmed. If the worker vanished, the stale fallback
  gives a 404 action error, and `focus()` on a detached button does nothing.
- Minimal fix: in WorkersPage, capture the policy fields (name, transport, api_url/endpoint_id,
  compute_slots, enabled, has_password) when the dialog opens. Pass the live version only while
  those fields still match; otherwise pass the opened version so the backend answers 409. Files:
  `controller-web/src/workers/WorkersPage.tsx` (+ test).

### F34 - StringTemplate num_input clear

- CustomNode.tsx:350-352 calls `handleChange(undefined)` on an empty value. `mergeParams` deletes
  the key (workflow-store.ts:101-102), and `pruneDynamicPortEdges` skips pruning on undefined on
  purpose (:432-433, the fix from 2026-12-10).
- On the next render `paramText(undefined, 0)` gives "0". React's number-input update rewrites
  "" to "0" because `"" != "0"`. `parseStringTemplateDynamicInputs` then gives 0 handles while
  the edges stay in the store. `exportWorkflow` omits `num_input` but keeps the `str*`
  connections, so the backend defaults to 0 inputs and rejects the connections.
- Typing a digit right away ("0" -> "03") brings the handles and edges back, so this is only a
  persistent problem if the user leaves the field cleared. That keeps it at P3.
- Minimal fix: in `ParamEditorControl`, keep a local string draft for Int/Float. Commit parsed
  values, and on blur with empty text either revert to the stored value or commit the default
  (which then prunes). File: `web/src/pages/editor/CustomNode.tsx`. This shares a draft-input
  helper with the F38 fix.

### F35 - CustomNode model cache / endsWith

- `cachedModels` (CustomNode.tsx:83-99) is set once per page load. Since 19c5168 a failed fetch is
  retried, but a success is never refreshed. ModelsPage calls `listModels()` itself, so the Models
  page shows a new file while the editor's Select does not list it until a full reload. A model
  missing from the list cannot be picked, because the Select only offers cached entries.
- `endsWith`: the server sorts paths (model_registry.rs:141), so the reviewer's
  `esrgan`/`anime_esrgan` order is wrong. `esrgan.onnx` sorts before `real_esrgan.onnx`, though, so
  the bug is reachable. The effect is display only (the stored path is unchanged until the user
  picks).
- Minimal fix: refetch on mount of the editor page (or drop the module cache and fetch per
  `useModelCache` mount with a shared in-flight promise). Match basename with `split(/[/\\]/)` and
  equality only. File: `web/src/pages/editor/CustomNode.tsx`.

### F36 - SettingsPage reload vs Save

- The race is real. `requestId` lives inside the effect (SettingsPage.tsx:142-143); `handleSave`
  and `reloadConfig` do not bump it. With a clean draft, `reconcilePasswordChangedReload` (:90)
  replaces it with whatever the GET returned.
- It needs the GET (sent on `videnoa-password-changed`, from AccessSettings on the same page or
  from another tab via AuthGate) to be read by the server before the PUT, and answered after the
  PUT's response. With a local Worker the window is milliseconds.
- Consequence: the form shows v1 with etag v1, and the server keeps v2. The next Save gets 412
  `config_changed`, which reloads v2 and shows an error. The server copy is never reverted.
- Minimal fix: hoist the request id into a `useRef`, and bump it in `handleSave` and
  `reloadConfig` before their requests. File: `web/src/pages/settings/SettingsPage.tsx`.

### F37 - missing updateNodeInternals on handle swaps

- @xyflow/system 0.0.84 `updateNodeInternals` re-measures only when
  `dimensionChanged || !handleBounds || force` (index.js:1897-1900). In @xyflow/react 12.12.1,
  `useNodeObserver` forces it only on a type, sourcePosition or targetPosition change. `Handle` has
  no mount effect.
- `getEdgePosition` looks the handle up in `internals.handleBounds`; a missing id calls
  `onError('008')` and the edge is not drawn. A connection drag still succeeds, because
  `isValidHandle` reads the DOM handle under the pointer, so the edge is stored but invisible.
- VideoOutput rows: the label is `truncate flex-1 min-w-0`, the row height is `min-h-7`, and
  every control has a fixed width (Int `Input w-[80px]`, enum `SelectTrigger w-[110px]`,
  CustomNode.tsx:318; the model Select is `w-[150px]`). crf/cq_value are both Int and
  x265_preset/nvenc_preset are both enums. The codec handler also rewrites `pixel_format`, but that
  Select has the same fixed width, so the node size does not change and the ResizeObserver does not
  fire. The Workflow-node case with the same port count behaves the same way.
- Established from source; not rendered in a browser. Fix: in `CustomNodeComponent`, call `useUpdateNodeInternals()(id)` in an
  effect keyed on the joined handle-id list. File: `web/src/pages/editor/CustomNode.tsx`.

### F38 - PortField numeric inputs

- react-dom 19.3.1 `updateInput` for `type="number"` runs
  `if ((0 === value && "" === element.value) || element.value != value) element.value = ...`, and
  React restores controlled inputs after each change event. The prop is `String(value)`, so this
  is a string-vs-string `!=`:
  - Backspace on "4": DOM "" gives NaN, so onChange is skipped; the restore sees `"" != "4"` and
    writes "4" back.
  - "1.": parseFloat gives 1, the prop becomes "1", and `"1." != "1"` rewrites it to "1". The next
    keys give "10" and then "105".
  - "-": DOM "" gives the restore of the old value.
- The same pattern is in CustomNode `ParamEditorControl` for Float params (`paramText(value)`),
  so the decimal problem also hits node parameters in the editor.
- Minimal fix: keep a raw string draft in `PortField`, parse on submit (or on blur) with the
  BatchPanel-style strict parser. Files: `web/src/components/shared/PortField.tsx`, and
  `port-field-utils.ts` `convertParam` for submit-time parsing.

### F39 - double-submit guards: REJECTED

- RunFromEditorDialog.tsx:56, RunWorkflowDialog.tsx:116, BatchPanel.tsx:452 and JobsPage.tsx:240
  all call `setX(true)` synchronously before their first `await`. The button is `disabled` on that
  state (RunFromEditor :131, RunWorkflow :254, BatchPanel :649, JobRow `actionsDisabled`
  :322/:340).
- React 18+/19 run click updates in SyncLane and flush them before control returns to the event
  loop, so the next physical click (a new task) hits a disabled button. Disabled buttons do not
  fire click.
- f75e545 was needed because EditorToolbar's Run had no busy state at all; the four paths here do.
- No other entry path: each handler is called only from its button's `onClick` (RunFromEditor :129,
  RunWorkflow :252, BatchPanel :648, JobRow :325). There is no `onSubmit` or Enter `onKeyDown`
  handler that bypasses the disabled button.

### F40 - PathAutocomplete reopen

- `fetchSuggestions` sets `open=true` when its timer or fetch resolves, and only `dismiss()` bumps
  `fetchIdRef`. `onOpenChange={setOpen}` (outside click or focus-out from Radix) and leaving the
  input (no onBlur) do not call `dismiss()`.
- Trigger: type a path and press Tab within 300 ms; the dropdown opens over the next field.
- Fix: `onOpenChange={(o) => (o ? setOpen(true) : dismiss())}` plus `onBlur={dismiss}` on the
  input (the suggestion buttons already `preventDefault` on mousedown). File:
  `web/src/components/shared/PathAutocomplete.tsx`.

### F41 - prefetch blank saves 0

- SettingsEditor.tsx:119 uses `Number(fields.prefetch)`, and the schema allows 0
  (settingsSchemas.ts:33). The NumberField is `type="number"` inside a `noValidate` form, and a
  blank input reads as "".
- Fix: a strict integer parse (`/^\d+$/` after trim, else NaN) for every numeric field in
  `submit()`. File: `controller-web/src/settings/SettingsEditor.tsx`.

### F42 - CSRF double refresh

- client.ts:162-166: `refreshProof()` coalesces only while a refresh is in flight (`proofRefresh`
  goes back to null in `finally`). A 403 that arrives later refreshes again, and every
  `GET /api/auth/session` rotates the server's single proof.
- It needs a second tab rotating first, plus two overlapping mutations from this tab with
  staggered responses. The Controller UI rarely has two mutations in flight (batch create is
  sequential). The outcome is one failed action with a "forbidden" message.
- Fix: in `request()`, if `csrfProof !== null && csrfProof !== sentProof`, retry with the current
  proof without refreshing. File: `controller-web/src/api/client.ts` (+ test).

### F43 - BatchTaskDialog after unmount: REJECTED

- The loop keeps POSTing after a route change. That finishes exactly the batch the operator
  confirmed, and the dialog disables close during creation for this reason. Each row carries its
  own idempotency key. Stopping on unmount would leave a partial batch with no UI to resume it.
  React 18+ ignores setState after unmount, and `onCreated` is `data.retry` (TasksPage.tsx:157),
  which is harmless.
- This is a design call, not a proven guard. One real gap: if a row fails after the dialog is
  gone, the loop breaks and the error is never shown, so the operator does not learn the batch
  stopped part-way (the tasks list shows what was created). If an abort on navigation, or a toast
  for a failure after unmount, is wanted, that is a product decision.

### F44 - Worker URL validation mismatch

- The HTTP field is `type="url"` (WorkerFormDialog.tsx:136; Field spreads props onto `<input>`).
  The HTML value sanitization for url inputs strips leading and trailing whitespace, so
  `" https://..."` reaches the code trimmed. That half of the finding is not reachable.
- Uppercase scheme: `new URL("HTTPS://h:3000")` is accepted (protocol "https:"), while the
  backend `endpoint_fields::deserialize` (domain/worker.rs:154) checks a case-sensitive
  `starts_with`. The JSON rejection maps to `OperationsError::InvalidRequest`
  (operations/workers.rs:54,70), a 400 with no field errors.
- Fix: in `workerApiUrlSchema`, also require the raw value to start with lowercase
  `http://`/`https://` (one line), or accept any case in the backend. Files:
  `controller-web/src/api/workerSchemas.ts` (frontend-only option).

### F45 - Dockerfile downloads

- Confirmed: no checksum (Dockerfile:71, :86). This is already recorded in
  `.omo/knowledges/subagent-review-2026-12-09.md` ("ONNX Runtime tarball and TensorRT wheel are
  downloaded without checksums"), so it is not new. The GitHub asset digest for
  `onnxruntime-linux-x64-gpu-1.23.2.tgz` is
  `sha256:2083e361072a79ce16a90dcd5f5cb3ab92574a82a3ce0ac01e5cfa3158176f53`, which matches the
  reviewer.
- `tensorrt-cu12-libs` declares `Requires-Dist: nvidia-cuda-runtime-cu12` (checked in the local
  10.7 metadata; 10.9 not fetched because PyPI was unreachable from here). It is unused and
  unpinned but small.
- The layer-size point applies only to the `trt-download` build stage; the runtime image copies
  just the four .so files. It costs runner disk during the build and nothing in the shipped
  image. CI builds pass today.
- Fix: `ARG ORT_SHA256` + `sha256sum -c`, and `wget --tries/--timeout` as in the media-tools
  stage. For TRT: `pip download --no-deps` of the pinned wheel with a hash check, or
  `--no-deps --require-hashes`. File: `Dockerfile`.

### F46 - Docker Hub login after builds

- release.yaml:455-460: login comes after both builds since 3addd98. The workflow contract
  (`scripts/workflow_contracts/release.mjs`) has no rule on login order.
- An expired or revoked token fails after both builds (timeout 90 min), and nothing has been
  pushed at that point, so the failure is safe. The anonymous-pull argument is weak:
  `unittest.yaml` docker-build-smoke and controller-docker-smoke build both Dockerfiles
  unauthenticated on every CI run.
- Fix: move the "Login to DockerHub" step right after the credential preflight. This is
  compatible with the kept decision "push both images only after both build" (login does not
  push). File: `.github/workflows/release.yaml` (+ the contract test if it pins step order).

### F47 - aria2 fallback exit code

- GitHub's `pwsh` shell appends `if ((Test-Path -LiteralPath variable:\LASTEXITCODE)) { exit $LASTEXITCODE }`,
  so a failed `choco install aria2` would fail the step despite the warning branch.
- Latest unittest run 48477062883, job "Package smoke (Windows)": the Install dependencies step
  ran in 0.4 s with no choco output, and package_dist used aria2c. The runner image ships aria2c
  and 7z, so the choco branch is dead today. Latent.
- Fix: `$global:LASTEXITCODE = 0` in the warning branch (or `choco ...; if ($LASTEXITCODE) {...}`)
  in both `.github/workflows/release.yaml` and `.github/workflows/unittest.yaml`.

### F48 - package_dist source copy

- package_dist.sh:441 uses `cp -a "$local_source"/. "$CLONE_DIR"/`; package_dist.ps1:688 calls
  `Copy-DirectoryContents`. Both copy everything, including the ignored `target/`, `/lib/`,
  `/bin/`, `/models/` and `/data/`. A work dir inside the source dir fails, since GNU cp refuses
  to copy a directory into itself and `set -e` stops the script.
- CI (`--source-dir "$GITHUB_WORKSPACE"`, release.yaml:202, unittest.yaml:381, release.yaml:279)
  works because the checkout is clean. This hurts only local runs on a dev tree.
- Copying uncommitted files is intentional (package_dist.sh:166 suggests --source-dir for
  unpushed work), so excluding untracked files outright would be wrong. `--source-dir` also does
  not have to be a git checkout, so a `git ls-files` copy would need a fallback.
- Minimal fix: copy with an explicit exclude list that mirrors `.dockerignore` (`target`, `data`,
  `lib`, `models`, `trt_cache`, `ort-dist`, `bin`, `**/node_modules`, `**/dist`; e.g. `tar
  --exclude` or `rsync --exclude` in sh, and the same names in `Copy-DirectoryContents`). Also
  reject a `--work-dir` that resolves under `--source-dir`. Excluding `web/dist` is safe: the sh
  script always rebuilds it, and the ps1 `-FrontendDist` path is read from the source workspace
  (unittest.yaml:455), not from the copied tree. The Windows CI already keeps `target/` out of the
  workspace with `CARGO_TARGET_DIR`. Files: `scripts/package_dist.sh`, `scripts/package_dist.ps1`.

## Verification of agy review P3 findings F49-F69

Repo `~/GitRepos/videnoa`, branch `dev`, HEAD `3e0ab7b`. Read-only; the only
experiments are in `<scratch>`
(`redact.rs`: a verbatim copy of the redaction functions from
`crates/core/src/logging.rs`; `inst.rs`: std `Instant + 100 years`).

Verdict counts over 31 items (17 single ids plus the sub-issues of F63, F67,
F68, F69): 20 CONFIRMED (most trivial or cosmetic), 2 PLAUSIBLE, 9 REJECTED.
Single ids: CONFIRMED F49 F50 F52 F54 F55 F56 F58 F60 F64 F65 F66; PLAUSIBLE
F53; REJECTED F51 F57 F59 F61 F62. Split ids: F63.1-4 CONFIRMED; F67.1
REJECTED, F67.2-3 CONFIRMED; F68.1 CONFIRMED, F68.2 REJECTED; F69.1 and F69.3
CONFIRMED, F69.4 PLAUSIBLE, F69.2 and F69.5 REJECTED.

---

### F49 handle_ws sends without a deadline — CONFIRMED (low; "leaking buffers" overstated)

`crates/core/src/server/mod.rs:3139,3152`: both `socket.send(...).await` have
no timeout, and while parked in `send` the loop polls neither `rx.recv()` nor
`socket.recv()`. Note that `/api/jobs/{id}/ws` is registered after the
`auth::protect` route_layer (`mod.rs:1566`) and is unauthenticated on purpose
(`auth/tests.rs:353-363` asserts it), so anyone who knows a job id can open one.

- Trigger: a client that keeps the TCP connection alive but stops reading
  (zero receive window). Once kernel buffers fill, the task parks in `send`
  for good, including after the job ends. A peer that vanished is cleaned up
  by the kernel's retransmission timeout (~15 min on Linux), so only a live,
  non-reading peer holds it forever.
- Cost: one task, one socket, one broadcast receiver. Memory does not grow:
  the broadcast channel is fixed at 64 slots (`mod.rs:1002`) and a lagging
  receiver only gets `Lagged`.
- Fix (S): wrap both sends in `tokio::time::timeout(Duration::from_secs(15), ...)`
  and return on timeout. File: `crates/core/src/server/mod.rs`.

### F50 long file names fail with ENAMETOOLONG — CONFIRMED (low)

- `replace_workflow_file` (`mod.rs:3361-3367`): the staging name is
  `.` + name + `.` + 6 random + `.videnoa-save`, i.e. name + 21 bytes. On
  Linux a workflow file name of 235-255 bytes can be created
  (`write_new_workflow_file` uses the name as is) but not overwritten
  (500). For example 80 CJK chars = 240 bytes + `.json` = 245. `save_workflow`
  has no length limit. Windows counts 255 UTF-16 units, so CJK names reach the
  limit later.
- `upload_file` (`files.rs:66-73`): name + 23 bytes. The Controller always
  uploads `{task_id}/input.{ext}` (`scheduler/upload.rs:75`), so only a
  direct API client with a 233+ byte name hits it.
- Fix (S): use a fixed short prefix (for example `.videnoa-save.` /
  `.videnoa-upload.` with the random part) instead of embedding the target
  name. The test at `mod.rs:10486` only filters on the `.videnoa-save` suffix,
  so a suffix-preserving change keeps it working. Files:
  `crates/core/src/server/mod.rs`, `crates/core/src/server/files.rs`.

### F51 Client::forward exits its accept loop on any error — REJECTED (premise "permanent" is wrong)

`crates/transport/src/tunnel.rs:449-452` does `break` on any accept error.
But the `Lease` that owns the forwarder belongs to one `VidenoaClient`
(`remote/client.rs:49`), and every caller builds a fresh client per operation
(upload, download, health probe, reconcile pass, task actions;
`VidenoaClient::new_with_password` call sites). Nothing caches clients. So
after a transient `EMFILE`/`ECONNABORTED`, only the remaining requests of that
one operation see `ConnectionRefused`, classified as `Network` (transient),
and the next operation binds a new lease. During `EMFILE` everything else is
failing anyway. An optional hygiene change is `continue` on
`ConnectionAborted`/`ConnectionReset` and a short cancellable sleep on other
errors (S), but there is no lasting outage to fix.

### F52 check_size aborts a healthy sample on a sibling unlink — CONFIRMED (very rare, minor impact)

`preview_cache.rs:57-66` does `entry?.metadata()?` with no `NotFound` skip.
`extract_seeked_frames` (`mod.rs:4083-4130`) runs up to 4 FFmpeg children
concurrently in the same session directory, and a failing one deletes its
partial PNG (`mod.rs:4114`). If that delete lands between another sample's
`read_dir` and `metadata()` (100 ms monitor or post-exit check,
`preview_cache.rs:238,247`), the healthy sample fails, its child is killed and
its output deleted. Needs a sample failure that left a partial file, plus a
microsecond-wide window. Result: one more preview frame missing (the request
still succeeds if any frame was written).
Fix (S): in `check_size`, skip entries whose `metadata()` returns
`ErrorKind::NotFound` (and `entry` errors of the same kind). File:
`crates/core/src/server/preview_cache.rs`.

### F53 NTFS ADS colons allowed in /api/files paths — PLAUSIBLE (Windows only, not run; no escape from the workspace)

`files/path.rs:126-178` rejects only a leading `X:`; Rust's Windows path parser
treats a `:` after the first component as a normal character, so
`task/clip.mkv:ads` is `Normal("clip.mkv:ads")` and NTFS opens a stream.
The joined path is still under the canonical workspace root, so there is no
traversal, only hidden streams on files and directories inside the workspace.
The Controller uses fixed names. Same class as the workflow-name fix the
2026-12-09 note records. Fix (S): reuse `has_ntfs_stream_colon`
(`cfg!(windows) && contains(':')`) per component in
`parse_workspace_relative_path`. Untestable here (no Windows).

### F54 get_file_or_stat stats by path before open — CONFIRMED (race real, practically unreachable)

`files.rs:136-153` takes `metadata(path)` and then `File::open(path)`; an
atomic replace (`upload_file` persists by rename) in between yields a
`Content-Length` for the old file and a body of the new one, so the response
breaks. No normal flow does this: the Controller uploads `input.<ext>` and
downloads the output file after the job finished. Fix (S): open first, then
`file.metadata().await` for both the `is_file` check and the length. File:
`crates/core/src/server/files.rs`.

### F55 sidecar replay keeps stale cancel fields on a Completed job — CONFIRMED (cosmetic, needs three conditions)

The cancel request is written to `jobs.db` at request time
(`persistence.rs:413`). `finish_job` (`mod.rs:4522-4538`) builds a Completed
(or Failed) transition with no cancel fields; `update_job`'s terminal branch
writes them as NULL (`persistence.rs:274-286`), but
`replay_pending_terminal_sidecars` uses `COALESCE(?6, cancel_requested_at)`
(`persistence.rs:748-749`), so the old values survive. Trigger: a cancel that
arrives after the pipeline already succeeded, then a failed terminal DB write
(sidecar written), then a restart before the background retry succeeds. Effect:
`GET /api/jobs/{id}` shows `cancel_requested: true` on a Completed job; the
Controller ignores cancel fields for Completed (`recovery/processing.rs:75-90`).
Fix (S): assign `cancel_requested_at = ?6, cancel_reason = ?7` directly; the
transition always carries the authoritative values. File:
`crates/core/src/server/persistence.rs`.

### F56 remember_iroh_peer does not retry a failed persist — CONFIRMED but negligible (severity overstated)

`server/auth/mod.rs:469-480` inserts into memory first and only logs a failed
`INSERT`. But the DB is the Worker's own `auth.sqlite3` with a 5 s
`busy_timeout` (`auth/mod.rs:250`), so a failure needs an I/O fault or an
outside writer. The effect is limited to the next restart: the peer starts in
the shared unknown bucket (the behaviour before `de6692b`), and its first
successful authentication after that restart calls `remember_iroh_peer` again
(it is no longer in the in-memory set) and persists it. It only matters if
attackers fill the shared bucket during exactly that window. Optional fix (S):
on persist error, remove the id from `known_iroh_peers` so the next success
retries. Not worth a change on its own.

### F57 SuperRes accepts tile_size 1..=32 and fails only after TensorRT compile — REJECTED (premise wrong for shipped models)

The early check is indeed only `< 0` (`super_res.rs:715-721`), and the
`step == 0` check is at the top of `tiled_inference*` (`:1604-1608`,
`:1753-1757`), on frame 0. But all shipped SR/FI models have dynamic input
shapes, for which the TensorRT EP builds the engine at the first `run`, not at
session creation (`nodes/backend.rs:272-275`, `:523-528`). The tile-size check
runs before the first `run_tile`, so the job fails on frame 0 within seconds,
without compiling. Nothing runs the session earlier: a grep of `crates/core/src/`
for `warmup|warm_up|prewarm|dummy|profile_min|profile_opt|profile_max|with_profile`
finds only a test `DummyNode` in `registry.rs`, and the only `run`/`run_binding`
call sites in `super_res.rs` are the per-frame paths (`:470` is the
micro-stage path, used only when `tile_size == 0`, `:189`). Only a user model
with static shapes would compile first, and a static model would not work with
tile 32 anyway. Residual: validation
could move to `execute` for an earlier, clearer error (S, cosmetic).

### F58 log redaction gaps — CONFIRMED (both sub-issues reproduced)

Reproduced with a verbatim copy of `redact_sensitive_text` (`verify-d/redact.rs`):

```
{"password":"foo\"bar_secret"}            -> {"password":"***REDACTED***"bar_secret"}
token=&path=/video.mkv error=timeout       -> token=***REDACTED***
```

- Escaped quote: quoted scan (`logging.rs:540-548`) stops at the first quote
  char, so the rest of a secret containing `\"` leaks.
- Empty unquoted value: `find_unquoted_value_end` (`logging.rs:614-618`)
  returns `input.len()` when `index == start`, wiping the rest of the line.
Both are defence-in-depth gaps; triggers need a secret with an escaped quote in
logged JSON, or an empty `token=`/`api_key=` in a logged URL. Fix (S): skip
`\` + quote in the quoted scan; return `start` (no redaction) for an empty
unquoted value. File: `crates/core/src/logging.rs` (+ two unit tests).

### F59 ModelRegistry::download keeps tmp_file open across remove/rename — REJECTED

Rust std opens files on Windows with
`FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE`
(`library/std/src/sys/fs/windows.rs:206`), so `remove_file` and `rename` of a
file that is still open succeed. And `download()` has no caller outside
tests (`model_registry.rs:569,583,632`). Dropping `tmp_file` after `sync_all`
is harmless tidiness, not a fix.

### F60 cancel during POST /api/run waits out a submission backoff — CONFIRMED (low; reviewer's 10-600 s is config-dependent)

When a cancel lands while `POST /api/run` is in flight, `PersistSubmission`
(`recovery/submission.rs:116-123`) or `fail()` (`recovery/remote_failure.rs:80-84`)
conflicts and calls `retry_submission`, which bumps `retry_count` and sets
`next_retry_at = now + initial * 2^retry_count` (capped at `maximum`)
(`submission_ownership.rs:48-84`). `cancel_submission` then calls
`claim_submission`, which returns `Owned` (defer) while `next_retry_at > now`
(`submission_ownership.rs:20-27`). The comment at `remote_failure.rs:78-79`
says the intent is to release the claim so the cancellation can proceed, so
the backoff is a side effect. With the defaults (`initial_seconds = 1`,
`maximum_seconds = 60`, `config/raw.rs:128-129`) the delay is 1 s, up to 60 s
after earlier transient retries of the same attempt; the remote GPU job runs
on meanwhile. Fix (S/M): add a store method that clears `submission_owner`
without setting `next_retry_at` or bumping `retry_count`, and use it for the
two local-CAS-conflict paths. Do not make `cancel_submission` ignore
`next_retry_at` outright: its own transient lookup failures rely on that
backoff (`submission.rs:220-224`). Files:
`crates/controller/src/recovery/submission_ownership.rs`,
`recovery/submission.rs`, `recovery/remote_failure.rs`,
`persistence/submission_claim.rs`.

### F61 capabilities swallows 401/403/429 from validate_run — REJECTED (intentional and tested)

`remote/catalog.rs:135-145` logs and keeps every validate error, and
`tests/videnoa_client.rs:303-333` explicitly asserts that 404, 500 and 401 on
`RunValidate` keep workflows eligible. To get a burst of failing requests the
password must change in the milliseconds between the listings (which would
fail first and abort `capabilities()`) and the validate loop. The next probe
fails on the listing with a single 401. 429s are not counted as failures by
the Worker's limiter (it checks the limit before verifying). Repeated probes
after a password change reach the limiter anyway, so the loop changes nothing
material.

### F62 Instant + stall can panic near MAX_DURATION_SECONDS — REJECTED

`remote/upload.rs:75` uses `tokio::time::Instant + Duration`, which is
`std::time::Instant + Duration` and panics on overflow
(tokio 1.54.1 `time/instant.rs:160-161`). But std's `Instant` cannot overflow
by 100 years (3.15e9 s) on any supported platform:

- Unix (all, including 32-bit): `Timespec { tv_sec: i64, .. }`
  (`std/src/sys/pal/unix/time.rs:21-24`), so the limit is ~2.9e11 years.
- Windows: `Instant { t: Duration }` (`std/src/sys/time/windows.rs:14-17`),
  added with `Duration::checked_add` (u64 seconds). The QPC frequency only
  matters when converting the counter in `Instant::now()` via `mul_div_u64`,
  not when adding.

Checked on this Linux host: `Instant::now() + 100 years` returns normally
(`verify-d/inst.rs`). `sleep_until` with a far deadline is clamped by tokio.
Using `checked_add` would be harmless but fixes nothing.

### F63 Controller edge cases (four sub-issues)

1. **`**` preview aborts on an unreadable directory — CONFIRMED (low).**
   `paths/batch.rs:152-156` maps any `Root::open(&child)` error to
   "A matched directory is unsafe or unavailable." and aborts the walk.
   `**` matches every entry (`recursive || ...`, dot names included), so with
   the Controller running as a non-root user and an input root that is a mount
   root, `lost+found` (0700 root) fails `open(O_DIRECTORY)` with EACCES. The
   user can only work around it by not using `**` at that level.
   Fix (S): when the open fails with `PermissionDenied`, skip the directory
   (keep failing closed for symlink/escape errors). This needs the io error
   kind to come through `Root::open`'s error type.
2. **Raw NUL byte in `completion.rs` — CONFIRMED (cosmetic, trivial).**
   `crates/controller/src/paths/completion.rs:35` contains a literal 0x00
   inside `'…'`; `file` reports the source as `data`, so git diff and grep
   treat it as binary. Fix (S): write `'\0'`.
3. **std `RwLock` write guard held across file persist — CONFIRMED but
   negligible.** `config/manager.rs:142-150` holds the write guard while
   `persist_document_at` writes, fsyncs and renames, on a Tokio worker thread
   (called from `operations/settings.rs:119`). Readers of `config()` block for
   the fsync time (milliseconds; more on slow storage) during a rare operator
   save. Holding the lock keeps CAS + persist atomic, which is the point.
   Leave as is; a fix would be M (persist under the admission lock, then swap
   under the write lock) for little gain.
4. **Login returns Axum's plain-text JSON rejection — CONFIRMED (cosmetic).**
   `auth/http.rs:133` is the only Controller handler using a bare
   `Json<LoginRequest>`; every other one takes
   `Result<Json<_>, JsonRejection>` (`auth/setup_http.rs:22`,
   `operations/*.rs`, `tasks/routes.rs`). Only malformed API requests reach
   it; the UI always sends valid JSON. Fix (S): take
   `Result<Json<LoginRequest>, JsonRejection>` and map it the way
   `setup_http.rs` does.

### F64 AuthGate expiry handler bypasses authEpoch — CONFIRMED (narrow, self-healing)

`web/src/auth/AuthGate.tsx:20-26` sets the store directly, so `authEpoch`
(`store.ts:19-36`) is not bumped and an in-flight `refresh()` started earlier is
still accepted. For it to resolve `authenticated: true` after the expiry event,
the server must have answered the session check before the session died and
the other request after: an expiry or password change landing between two
in-flight requests. The resulting shell is not stuck: the next API call 401s
and fires the event again. Fix (S): call
`useAuthStore.getState().accept({ password_enabled: true, authenticated: false })`
instead of the direct `setState` + `setCsrfToken(null)` in `AuthGate.tsx`.

### F65 BatchPanel treats default_value null as "null" — CONFIRMED (needs a hand-edited or imported workflow)

`BatchPanel.tsx:218,265` compare with `undefined`, and
`workflow-store.ts:493` keeps an explicit `null`. With a blank cell the row
skips the required check and submits `String(null)` = `"null"`, while the
Worker (`Option<Value>` deserializes `null` to `None`) treats the port as
required. The editor never writes `default_value` for WorkflowInput ports
(`CustomNode.tsx` port editor only sets `name`/`port_type`), and shipped
presets have none, so the input has to come from a hand-edited/imported
workflow JSON. (The `default_value: null` literals in `CustomNode.tsx` are
display-only `PortDescriptor`s, not the `ports` param.) Fix (S): use
`== null` / `!= null` in `BatchPanel.tsx`, or drop null in
`workflow-store.ts:493`.

### F66 PerformancePage poll has no sequence guard — CONFIRMED (cosmetic)

`PerformancePage.tsx:690-737`: overlapping 5 s polls can resolve out of order;
a slow older tick can overwrite fresher metrics, or clear `overview` /
`performanceExport` to `null` on error. Fixed by itself at the next tick (≤5 s).
Fix (S): a monotonic request id in the effect; ignore results older than the
latest applied (or skip a tick while one is in flight).

### F67 Controller Web concurrency/display (three sub-issues)

1. **Missing double-submit ref guards — REJECTED.** Every cited handler sets
   its busy state synchronously before its first `await`
   (`useWorkersData.ts:182` `setMutating(true)`, `useSettingsData.ts:89`,
   `TaskDetailPane.tsx:102` `setAction(kind)`, `LoginPage.tsx:41`,
   `SetupPage.tsx:63`), and the buttons/inputs are disabled from that state
   (`WorkerFormDialog.tsx:147`, `SettingsPage.tsx:27,95`,
   `TaskDetailPane.tsx:181-234`, `LoginPage.tsx:76,80`, `SetupPage.tsx:98-122`).
   React 18/19 (here 19.2) flushes updates from discrete events (click,
   keydown, submit) before the next discrete event, so the second click or
   Enter meets a disabled button; implicit form submission is also blocked
   when the default button is disabled. `WorkersPage.confirmDelete` closes the
   dialog synchronously before awaiting. One true leftover: because the dialog
   closes first, `WorkerDeleteDialog.tsx:71`'s "Deleting..." label is never
   seen (dead text, cosmetic).
2. **`loadMore` drops clicks during refreshes — CONFIRMED (minor).**
   `useTaskDetail.ts:99-111` bumps `generationRef` on each same-task refresh,
   while `detailOwnerRef` is updated only when that refresh succeeds, and
   `loadMore` returns silently when they differ. A click during an in-flight
   refresh is lost, and after a failed refresh "Load more" stays inert until
   another refresh succeeds (the next 1 Hz update for a running task, or
   Retry for an idle one). Fix (S): compare `loadMore` against a counter
   bumped only on task change and `reload()`, or keep the last owner valid
   across same-task refreshes.
3. **`formatDuration` "1m 60s" — CONFIRMED (trivial).** `tasks/format.ts:19-25`:
   119.6 → `1m 60s`, 59.6 → `60s`. Fix (S): round the total seconds first,
   then split into minutes and seconds.

### F68 Dockerfile (two sub-issues)

1. **HEALTHCHECK ignores PORT — CONFIRMED (low).** `Dockerfile:174-175`
   hardcodes port 3000, while the server honours `--port`, then `PORT`, then
   `server.port` (`crates/app/src/lib.rs:328-330`, README:134-136). Setting
   `PORT` or `server.port` inside the container marks a healthy container
   unhealthy. (Also in the 2026-12-09 note's unchecked list.) Fix (S): shell
   form `CMD curl -fsS "http://127.0.0.1:${PORT:-3000}/api/health" || exit 1`.
   A `server.port` set only in `config.toml` is still not covered; say so in
   the README or accept it.
2. **bookworm builder (glibc 2.36) for an Ubuntu 22.04 runtime (2.35) —
   REJECTED as stated.** A binary that needed `GLIBC_2.36` would fail at load
   time, and CI's `docker-build-smoke` job runs
   `docker run --rm videnoa-ci-smoke videnoa --help` on the built image
   (`unittest.yaml:519-520`), so it would not "build green and fail at
   startup" in production. Building on the runtime's glibc is still good
   hygiene, but not a defect today.

### F69 CI and packaging gaps (five sub-issues)

1. **`videnoa-desktop` tests never run — CONFIRMED (low).** `unittest.yaml`
   runs tests for protocol, transport, core, app and controller only (`:73-82`,
   `:200-223`); `crates/desktop/src/main.rs:368,375` has two tests (the
   loopback URL test and the single-instance focus-order test). Clippy
   `--workspace --all-targets` (`:167`) compiles but does not run them.
   Fix (S): add `cargo test --locked -p videnoa-desktop` in the
   `workspace-quality` job, which already builds the desktop crate and has
   its system dependencies.
2. **`$LASTEXITCODE` unchecked after `package_controller.ps1` —
   REJECTED in effect.** True that the first `pwsh -File` (`unittest.yaml:305`)
   is not checked, but the script throws on every failure before the zip
   exists (`Test-WindowsBinary` runs before `New-DeterministicZip`,
   `package_controller.ps1:254-256`), which then fails the `Test-Path` check,
   and the only work after the zip is `Test-ControllerArchive`, which the
   last line of the step runs again and whose exit code becomes the step's.
   Adding the check is a one-liner but nothing is masked today.
3. **Release Windows archive gets `7z l` but no `7z t` — CONFIRMED (minor
   gap).** `release.yaml:319` only lists; `unittest.yaml:493` (package-win64-smoke)
   does `7z t`. `7z a` exit code is checked (`release.yaml:297-300`), so
   corruption is unlikely, but the release path tests less than the smoke
   job. Fix (S): add `7z t $firstVolume` + `$LASTEXITCODE` check before the
   listing.
4. **Broad DLL regex in `package_controller.ps1:137` — PLAUSIBLE (latent,
   fails closed).** `[^\x00]*\.dll` spans arbitrary NUL-free runs, and Rust
   packs string literals without NULs, so a future UI text mentioning
   "TensorRT"/"onnxruntime" followed later in the same run by any `.dll`
   could false-positive. Today no Controller/transport/protocol/controller-web
   source mentions those names, so it passes. A false positive breaks
   packaging loudly rather than shipping something wrong. Fix (S): limit the
   gap to file-name characters, e.g.
   `(?i)(onnxruntime|cudnn|nvinfer|tensorrt|cudart)[a-z0-9_.-]*\.dll`.
5. **version-gate omits transport/protocol and accepts `+build` — REJECTED
   in effect.** Every crate (including transport and protocol) uses
   `version.workspace = true`, so they cannot differ. The gate's regex
   (`release.yaml:85`) accepts `+meta`, which `package_controller.{sh,ps1}`
   reject (`package_controller.sh:60`, `.ps1:64`), so such a version fails
   closed later in the release. Optional tidy-up: list all crates and drop
   `+` from the gate regex (S).

---

### Severity notes

- Overstated: F51 ("permanently"), F56, F57 ("8-12 min compile"), F60's
  "10-600 s" (defaults give 1-60 s), F62 (no overflow on any target),
  F67.1, F68.2, F69.2, F69.5.
- None looks understated. F49 is the only one an unauthenticated client can
  trigger (it needs a job id), and its cost is bounded per connection.

## Fix status (2026-12-11)

All confirmed findings were fixed by an agy `/teamwork` run (Gemini 4 Neon,
driven from Herdr with a written brief) as 50 commits after `5a1d50a`
(`a39dca7..047034a`). Skipped on purpose: F5 (only a sentence in
`docs/controller.md`: a data root cannot move between Windows and Linux),
F56, F63.3, every PLAUSIBLE and every REJECTED item.

`/teamwork` is agy's heavier multi-agent mode: an interviewer (answer "skip
the interview" when the brief is complete), a coordinator, an orchestrator,
a spec miner, implementers, a test writer, reviewers and a final verifier.
It runs its own build/test gate. Like `/swarm`, the agy pane goes idle while
its agents work, so wait for a marker file named in the brief.

A read-only review by four subagents found no regressions in normal use,
but eleven gaps, fixed in follow-up commits:

- Frame rate: above 210 fps with no usable average, the run defaulted to
  23.976 (dropping ~90% of a real 240 fps source). It now fails with a
  clear error; 0/0 with 0/0 still defaults to 23.976.
- File download: opening before the stat made a FIFO in the workspace hang
  the request. Stat first, then take length and type from the open handle.
- `MigrationDestination` lost its derive when a new enum was inserted above
  it; restored.
- The Controller got a copy of the Worker's Cookie parser; both now use
  `videnoa_protocol::cookie_value`.
- PerformancePage dropped every response once a newer poll had started, so
  polls of 5 s or more never updated the page. It now drops only responses
  older than the last one applied.
- Worker Edit dialog: after a 409 from another operator's change, every
  later Save in the same dialog got 409 again. The form now reloads from the
  live row when a shown field changed; a version-only conflict keeps the
  typed values (the Controller E2E suite expects that).
- Clear messages for an uppercase Worker URL scheme and for blank or decimal
  integer settings; Run dialogs use the port default for a blank number and
  translate the error.
- `package_dist.sh`: the work-dir containment check resolved `..` textually,
  so a symlink followed by `..` slipped through; it now resolves physically.
  Its regression test now runs in the `workflow-contracts` CI job.

Known and left: the PowerShell work-dir check does not follow junctions
(CI never passes `-WorkDir`). Untested on Windows: the root migration
read-only handling and directory attributes, the PowerShell aria2 fallback,
`package_dist.ps1` exclusions, the release `7z t`.
