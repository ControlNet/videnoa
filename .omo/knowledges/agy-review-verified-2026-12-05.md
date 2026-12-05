# Antigravity (agy) review, verified (2026-12-05)

An `agy` (Antigravity CLI, Gemini 4 Neon xhigh) read-only review of `dev` at
`9a7cb6f` reported 66 findings (4 P0, 26 P1, 31 P2, 5 bundled P3). Seven
read-only subagents checked every item against the code. Most severities were
overstated; several items were false.

## Status: fixed (2026-12-05)

Every confirmed and partial item below was fixed the same day in seven
parallel worktrees (one per review group) and cherry-picked onto `dev`; the
group notes are `agy-review-fixes-worker-transport-2026-12-05.md`,
`agy-review-fixes-controller-lifecycle-2026-12-05.md`,
`misc-asset-digests-and-icon-render-2026-12-05.md`, plus updates to
`controller-auth-bootstrap.md` and `controller-bearer-rate-limiting.md`. Behaviour changes worth knowing:

- Worker Bearer: the rate limiter runs before the password cache. Behind a
  reverse proxy every HTTP client shares one peer key, so five mistyped
  browser logins also block the Controller's Bearer for up to 300 s.
- iroh tunnel: a connection that has never authorized a stream must do so
  within 20 s and is closed after a rejected stream. `PUT /api/config` and
  `DELETE /api/auth/password` through the tunnel get 403.
- Worker jobs: a cancel that arrives after the pipeline succeeded reports
  Completed (`finish_job` gates Cancelled on an error result; jobs cancelled
  before they run pass `WorkflowCancelled`).
- HttpRequest: any custom header disables cross-origin redirect following
  (the 3xx is returned).
- Controller config: session lifetimes above 3,153,600,000 s and
  `retention_days` above 36,500 fail at startup. Tightening the idle lifetime
  applies to existing sessions.
- Controller publication: a directory fsync failure fails the task
  resumably (`publication_failed`) instead of stopping the Controller; this
  reverses `e0d9407`.
- Transfers refused by the Worker (401/403/host-not-allowed/429) defer the
  worker instead of spending task retries.
- Packaging and `setup_dev_media_tools.sh` verify `misc` assets against
  `scripts/misc_assets.sha256`; replacing a `misc` asset needs that file
  updated in the same change.
- Windows: Controller lib tests now run in the Windows `rust-tests` leg; the
  `cfg(windows)` code was first compiled there (no Windows target locally).

Not done: the Docker image still runs as root (owner's choice); icons were not
regenerated (local ImageMagick lacks `rsvg-convert`); the preview Resize node
has the same unbounded-size risk as Rescale had (found during the fixes, not
part of the verified list).

## Confirmed, by real severity

### P1

- **Windows Worker paths (#2).** `crates/controller/src/remote/paths.rs`
  `sibling_output_path` splits only on `/`; a Windows Worker reports `\`
  paths (`crates/core/src/server/files.rs`), so the Controller sends a bare
  `output.<ext>`, the Worker writes into its cwd and the download 404s. Every
  task with a Linux Controller and a Windows Worker fails. The protocol does
  not carry the Worker's path style.
- **Windows Controller directory sync (#8.1).** The Windows directory sync
  calls `sync_all` (FlushFileBuffers) on a directory cap-std opened
  read-only: access denied, so every download fails at the evidence sync.
  `videnoa-controller-task-12.md` said Windows directory sync is a no-op;
  `cebf70a`/`ac9f105` replaced that. Same platform: `TempWorkspace::remove_all`
  holds its own handle on the directory it deletes (sharing violation, #8.2,
  P2); `RootedOutput::prepare_publication` skips `missing_directories` (#3,
  P2, latent behind #8.1); `config/private.rs` `canonical != path` rejects
  every plain Windows data/cache dir such as `D:\videnoa` because
  `canonicalize` returns `\\?\` (not in the agy report).
  Root cause: Controller Rust tests run only on Linux CI.
- **Worker Bearer cache oracle (#1).** After 5 failures from a peer, a wrong
  password gets 429 without Argon2 while the right one still gets 200 from the
  cached hash (`crates/core/src/server/auth/mod.rs`). Fix: check the limiter
  before the cache, as the Controller's `LoginLimiter` does. This reverses
  `worker-bearer-auth-correction-2026-09-07.md`, so it needs the owner's call.

### P2

- iroh tunnel: all 64 connection permits are taken before authentication with
  no deadline, and rejected streams do not close the connection
  (`crates/transport/src/tunnel.rs`, #7). Fix: auth deadline per connection,
  close on rejection. A per-peer cap is useless (identities are free).
- Cancel during `/api/run` plus a 4xx leaks `submission_owner`; the task keeps
  its compute slot until restart (#4a). Must ship together with any fix that
  makes `fail()` return `Conflict` for a requested cancel (#12/#4b).
- Disabled (draining) workers are never probed; after 5 failures
  `next_health_check_at` becomes None and their tasks freeze, across restarts
  (`recovery/worker.rs`, #15a).
- A directory fsync error during publication is fatal and recovery repeats it
  on every start: crash loop (#13a).
- A body dropped after the 201 headers of `POST /api/run` is classed
  `MalformedPayload`; the task fails ambiguous and the GPU job runs unwatched
  (#16). Fix in `run()` only; a test pins truncated downloads to
  `MalformedPayload`.
- `session_*_seconds` accept huge values; chrono `+` then panics on every
  login/cookie request, larger values break the next start (#14). Bound both
  validators (keep above 31,536,000, used by task14) and use
  `checked_add_signed` in `auth/session.rs`.
- controller-web: ky 1.14 `TimeoutError` is not an `HTTPError`, so a timed-out
  manual task is not marked uncertain and a second click creates a duplicate
  (#26).
- web: deleting a non-last WorkflowInput/Output port remaps edges by position
  and keeps edges on the deleted port (#28).
- web: the Save button sits inside the Save-as `PopoverTrigger`, so Save also
  opens Save-as (#58.3; from the Radix source, not clicked in a browser).

### Cheap P3 fixes worth bundling

- `StringTemplate`: an outer JSON `{` swallows `{str0}` (#54).
- `registry.rs:110` ignores Print `value_type` (#22).
- `keep_encoded_video` does not rename `.videnoa-direct` (#20).
- ffmpeg `\r` progress accumulates in `StderrTail` (~0.9 MB/h): add
  `-nostats` (#21).
- Rescale preview factor is uncapped; 50-100x allocates tens of GB and can
  abort the Worker (#50, the only process crash found in the nodes).
- `release.yaml` summaries use `\\` + backtick, so bash runs `v0.1.11\` as a
  command (#24; visible in the v0.1.11 release log, job stays green).
- Packaging scripts do not set `VIDENOA_WEB_PREBUILT=1`, so the frontend is
  rebuilt (#60.1); core `build.rs` misses the two `tsconfig.*.json` paths.
- `scripts/sync_icons.py` puts `-background none` after the SVG input, so
  committed icons have white corners.
- Controller shutdown waits on `close_tx.closed()` with no deadline (#37); a
  finished health probe holds its permit through the drain, so drain always
  waits 30 s (#5.1, must not be fixed by polling `runtime`, see #5.3).
- `download`/`delete_file` skip `forbidden()` for 403 (#64).

Decisions for the owner: #1 above; Docker Worker image runs as root (#61.2:
switching user makes existing root-owned `./data` and `./trt_cache` mounts
unwritable).

## False or not reproducible

#5.3, #8.3, #13d, #17, #39, #46.2, #47b, #64 split Cookie headers and
`touch_session`, #57.1 `endpoint_id`. #24 is not an injection risk: only
maintainers can trigger it. #19 (CLI option injection) needs an operator-typed
relative path starting with `-`; the Controller always sends absolute paths.

## Process notes

- Herdr `agent read` returns about 1000 lines; ask agy to write a long report
  to a file. agy shows `idle` while its subagents still run; wait until its
  status area lists no `Agent(` rows.

## Windows lessons from the fix rounds (CI only, no local Windows)

- `FlushFileBuffers` on a directory handle opened read-only fails with
  "Access is denied". The Controller fsynced the config directory after each
  atomic write, so Windows could not save settings at all. Directory fsync is
  now a no-op on Windows (`config::atomic_file::sync_directory`), matching
  `paths::publication_finalizer`.
- GitHub Windows runners give `%TEMP%` as an 8.3 short path
  (`C:\Users\RUNNER~1\...`), and the Controller stores roots in resolved long
  form. Tests must compare `paths::normalize_resolved(canonicalize(p))`, and
  a "paths unchanged" request must send the stored roots, not ones rebuilt
  from the temp dir.
- Windows lets `0.0.0.0:P` bind while another socket holds `127.0.0.1:P`, so
  a same-port host change from loopback to wildcard hot-applies there. The
  rejection test is Unix-only; on Windows it waited forever for a listener
  loop the test does not run, and the job hit its 60-minute timeout.
- `Path::new(".").join(x)` uses `\` on Windows; build expected strings the
  same way instead of hard-coding `./`.
