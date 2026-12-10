# Whole-project review by nine read-only subagents (2026-12-09)

Review of `dev` at `c805483`, four days after the agy review
(`agy-review-verified-2026-12-05.md`). Nine reviewers, one per area, were told
to skip everything in that note. 46 findings came back; the main session read
the quoted code for each one listed under "Checked" below. Nothing was fixed.
Items that rest on Windows or browser behaviour were not run (no Windows
machine, no browser session).

No reviewer found data loss, a crash or a hang in the streaming executor, the
Worker job machinery, the file API, publication, or crash recovery.

## Fix first

1. **Timebase frame rate gives a 1 ms video.** `nodes/video_input.rs:279-297`
   prefers `r_frame_rate`; a VFR MP4 reports `90000/1` (WebM/FLV `1000/1`).
   The decoder's `-vsync cfr` (`:548`) has no `-r`, so FFmpeg decodes at the
   average rate while the encoder gets `-r 90000/1`. Reproduced by the
   reviewer with `bin/ffmpeg`: 4 s clip, output video `duration=0.001`, job
   succeeds. Fix: pass the chosen rate to the decoder as `-r`, and prefer
   `avg_frame_rate` when `r_frame_rate` > ~210 and the average < ~70.
2. **iroh password guessing is not limited.** The limiter key is
   `AuthPeer::Iroh(endpoint id)` (`server/auth/mod.rs:324`), and a dialer
   makes a new id for free, so the five-failure bucket is always empty.
   Fix: one shared bucket for ids that never authenticated.
3. **A Bearer cache hit clears the peer's failures**
   (`server/auth/mod.rs:452-455`). Behind a proxy the Controller's polling
   resets an attacker's count about once a second. Fix: clear only after a
   full Argon2 verification, as the Controller does.
4. **Settings can save a `data_root` the next start rejects.**
   `operations/settings/validate.rs:116` checks only "absolute, no `..`".
   `migrate_data_root` (`config/root_locator.rs:66`) then fails on a non-empty
   or nested destination at every start, after `private::prepare_root` has
   already set the directory to 0700. `cache_root` gets the same chmod.
   Fix: run the startup acceptance checks in the settings `apply`, and check
   emptiness/marker before `make_private_directory`.
5. **Tiled SuperResolution allocates before checking `scale`.**
   `nodes/super_res.rs:1568-1570` (FP32) and `:1704` (FP16) allocate
   `H*scale x W*scale` first; `scale` is unbounded. `scale=40` on 1080p asks
   for ~40 GB and aborts the Worker. Same class as the Rescale cap. Fix: cap
   the output side at compile time; check the first tile before allocating.
6. **Cancel cannot interrupt a stalled download.** reqwest blocking `timeout`
   is per `send()` and per `read()` (`blocking/response.rs:435`), and
   `DOWNLOAD_REQUEST_TIMEOUT` is 30 min (`nodes/downloader.rs:18`). A stalled
   source holds the job and its GPU permit for 30 min (90 with retries).
   HttpRequest has the same shape with `timeout_ms`.
7. **An operator click between two SELECTs stops the Controller.**
   `scheduler/transfer_executor.rs:147-170` and `recovery/reconciler.rs:77-88`
   read task and attempt separately; a cancel or abandon in between gives
   `LifecycleError::AttemptMismatch`, which `StageError::retryable()`
   (`orchestration.rs:91`) treats as fatal although `code()` classes it as
   Conflict. Rare (about 1 in 10,000 clicks), restart recovers.
8. **mkvmerge step loses the source start offset.**
   `nodes/video_output.rs:229-243`: the re-encoded video starts at 0, copied
   tracks keep the source timestamps. Reproduced: source starting at 5.0 s
   gives audio 5 s late. Fix: `--sync` from `format.start_time`.
9. **HttpRequest transport errors carry the full URL.**
   `nodes/http_request.rs:294-299`: `reqwest::Error` Display appends
   `for url (...)`; `sanitized_context` masks only known key names. Fix:
   `err.without_url()`.

## Worker UI (`web/`)

- Edges on removed ports survive for StringTemplate `num_input` and Workflow
  node interface changes (`stores/workflow-store.ts:510`); invisible, every
  run fails validation.
- The `beforeunload` guard lives in `EditorPage.tsx:173`; Run navigates to
  Jobs, where a reload drops the unsaved canvas without a prompt.
- Preview sends `selectedFrame` (array position) instead of
  `frames[selectedFrame].index` (`ComparisonViewer.tsx:574`); wrong after a
  skipped sample.
- Batch validation uses `parseInt`/`parseFloat` (`BatchPanel.tsx:128`):
  `0,5` runs as 0, `2.9` as 2.
- Toolbar Run has no in-flight guard (`EditorToolbar.tsx:104`).
- The `videnoa-password-changed` reload resets unsaved Settings edits
  (`SettingsPage.tsx:60`).

## Controller UI (`controller-web/`)

- Delete Worker sends the version captured when the dialog opened
  (`WorkersPage.tsx:53-69`); every health probe bumps the version, so a probe
  during the confirmation gives 409.
- Response schema bounds (`api/settingsSchemas.ts:8,47`) are tighter than
  startup validation (`config/validate.rs:70`): `transfer_seconds` above
  604800 or `max_attempts` above 100 makes the Settings page unloadable.
- `ManualTaskDialog.tsx:51`: any edit after an uncertain create drops the
  idempotency key, including an edit that is undone.
- Ticking "Require secure session cookie" over plain HTTP saves and then
  loops at login.
- Add Batch stops at the first failed row and can never skip it
  (`BatchTaskDialog.tsx:104-108`).
- Raw codes such as `network_failure` shown as messages (`api/client.ts:15`).
- Task detail header splits only on `/` (`TaskDetailPane.tsx:176`).

## Worker engine and nodes

- `model_registry.rs:167-189`: discovered files are always `SuperResolution`,
  so a user RIFE model cannot be picked in a FrameInterpolation node.
- `server/mod.rs:4583`: `discover()` runs once at startup; new models or a
  changed `models_dir` need a restart.
- `compile.rs:64,360`: a cancel after publication still ends the job as
  cancelled when nodes follow VideoOutput (incomplete `f6393ff`).
- `VideoOutput.source_path` is required and checked but never used
  (`compile_context.rs:248,321`).
- Even-size check for 4:2:0 only runs with a Resize/Rescale
  (`compile_context.rs:309`).
- StreamOutput is in the palette but nothing ever starts a stream
  (`stream_output.rs`, `descriptor.rs:302`).
- Jellyfin base path is dropped (`jellyfin.rs:148`, `jellyfin_video.rs:32`).
- No `CREATE_NO_WINDOW` on child processes (`subprocess.rs:26-41`); the
  release desktop build is a GUI-subsystem process, so each FFmpeg child
  should open a console window on Windows. Not run on Windows.
- `constant.rs:103`: Bool is `value == "true"`, anything else is false.
- Downloader scratch is `/tmp/videnoa/downloads` (`node.rs:73`), shared
  between OS users.

## Worker HTTP server

- `/api/fs/browse` truncates to 200 before the UI filters by prefix
  (`server/mod.rs:3562`).
- Windows: a workflow name with `:` is written to an NTFS stream.
- Cookie name `videnoa_service_session` is shared by Workers on one host
  (cookies ignore ports).
- `cookie()` uses `to_str()`; one non-ASCII foreign cookie disables session
  auth (`auth/mod.rs:135`).
- `entry.file_type()` reports symlinked directories as files
  (`server/mod.rs:3553,3452`).
- GPU metrics read the first `nvidia-smi` row only.

## Controller

- A 4xx from a Worker's workflow interface route takes the whole Worker
  offline (`remote/catalog.rs:79-92`); only two error kinds are tolerated.
- Idle health probes run every 2 x `health_seconds` (deadline computed after
  the probe, `workers/health.rs:192,274`).
- Windows publication calls `MoveFileExW` with non-verbatim paths
  (`paths/publication_finalizer.rs:83`); outputs of 260+ characters fail
  after all compute is done.

## CLI, desktop, release

- `videnoa run` suggests `--<port> <VALUE>` flags that clap rejects;
  `--data-dir` cannot be combined with `run` (`crates/app/src/lib.rs`).
- A second desktop launch panics with no message (no single-instance guard).
- `release.yaml:126-133`: any `git ls-remote` failure counts as "tag absent".
- The two Docker pushes are independent jobs; one `latest` can move alone.
- The Worker image ships ONNX Runtime and TensorRT libraries without their
  licence texts.

## Suspicions not traced to the end

- No `.gitattributes`; `sqlx::migrate!` checksums are over raw bytes, so a
  CRLF checkout on the Windows runner would give Windows builds different
  migration checksums. Check before ever adding line-ending normalization.
- `inspect_model` holds the config read guard across `spawn_blocking`.
- `handle_ws` sends without a deadline.
- Dockerfile HEALTHCHECK is fixed to port 3000.
- ONNX Runtime tarball and TensorRT wheel are downloaded without checksums.

## Recorded decisions the reviewers respected

Controller login limiter not counting concurrent attempts
(`release-v0.1.10-final-notes-2026-10-24.md`), Docker image as root, icons,
preview Resize cap.

## Fix status (2026-12-10)

All 46 findings were fixed by an agy `/swarm` run (Gemini, nine authors on
separate working copies, three read-only verifiers) driven from Herdr, as 50
commits after `44b509b`. A second read-only review by four subagents found
regressions in that work, fixed in follow-up commits:

- StringTemplate: clearing the `num_input` field mid-typing pruned every
  `str*` edge. Pruning now skips an empty value.
- Workflow names: `:` was rejected on every platform, so an existing Linux
  workflow such as `anime: 2x.json` became unrunnable and undeletable (and the
  Controller listed it as invalid). Now Windows-only; the drive-prefix check
  (`C:x`) stays on all platforms.
- Post-publication cancel: the swarm ran nodes after `VideoOutput` with no
  cancellation at all, so a stalled Downloader there ignored Cancel. Now a
  cancel stops the remaining nodes and the run still returns Ok;
  `finish_job` marks an Ok run as Completed even when cancel was requested.
- Downloader: moving to async reqwest turned `.timeout(30 min)` into a cap
  on the whole transfer (blocking reqwest applies it per read). Use
  `.read_timeout`. HttpRequest's `timeout_ms` is now a total deadline, which
  is fine for a size-capped body.
- Constant Bool: strict parsing rejected `"0"`, the palette default for every
  Constant type. `0`/`1` and any-case `true`/`false` are accepted.
- Controller startup: the cache-root emptiness/marker check ran on every
  start, so an upgraded install whose separate cache root still held a task
  workspace (no marker yet) refused to start. Destination checks now live in
  the Settings change only; startup prepares the active cache root as before
  and writes the marker.
- Add Batch: the swarm let every row be removed or restored after creation
  started; the Controller E2E suite (not in the local gates) expects the list
  to stay fixed. Now only a failed row can be skipped or restored.

CI on Windows then exposed a bug from September: data root migration copied
each file and called `sync_all` on a read-only handle, which Windows refuses
(`FlushFileBuffers` needs write access, "Access is denied"), so moving the
Controller data root never worked on Windows. The copy is now reopened for
writing. Closing the test database before the restart does not help: SQLite
deletes `-shm` after `pool.close()` returns, racing the copy on Linux.

Local gates miss two CI legs: the Controller Playwright E2E suite
(`cd controller-web && npx playwright install chromium && npx playwright test`)
and the Windows Controller library tests.

Known and left as is:

- Untested on Windows: `CREATE_NO_WINDOW`, the `:` rejection, verbatim paths
  for `MoveFileExW`, desktop single-instance focus.
- The ONNX Runtime download works again; CI's Docker smoke built the image
  with the licence copies.
- Docker images are built with `provenance: false` and pushed with
  `docker push` after both build, so build attestations are gone. Kept: a
  `load: true` image cannot carry attestations, and getting them back means
  pushing before both images exist or building again after the cache prune.
- `refreshDerivedParams` drops edges on removed Workflow interface ports
  without an undo step.
- A real task/attempt status split (not the two-SELECT race) now retries
  every second forever, logged at debug.
- The Worker session cookie name changed, so existing browser sessions log
  out once after upgrade. Kept: the per-instance name stops two Workers on
  one host from overwriting each other's login, and reading the old name
  would be a compatibility shim.

Follow-ups (2026-12-10):

- Known iroh peers are stored in `auth.sqlite3` (`iroh_peers`) and cleared
  with the credential, so a Worker restart no longer drops the real
  Controller into the shared unknown-peer bucket.
- Startup and Settings share one duration bound, `MAX_DURATION_SECONDS`
  (one hundred years, what chrono can hold); retry attempts only need to be
  nonzero. Before, Settings capped at seven days and 100 attempts.
- Interlaced sources cannot hit the "29.97 fps, 59.94 tbr" duplicate-frame
  case: `extract_metadata` rejects `field_order` tt/bb/tb/bt before choosing
  a rate, and previews decode with variable frame rate. A local x264 MBAFF
  TS probes as `r_frame_rate=avg_frame_rate=30000/1001` with FFmpeg 8.1 anyway.
