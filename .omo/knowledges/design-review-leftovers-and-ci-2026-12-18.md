# Design-review leftovers and CI polish (2026-12-16 to 2026-12-18)

Fixes that landed together after the v0.1.12 release, with what to keep in
mind when touching the same code again.

## CI and release workflows (`0968af9`)

- `release.yaml` passes `preserve_order: true` to action-gh-release, so assets
  upload one at a time. Parallel uploads let a multi-GB archive time out from
  inactivity during the v0.1.12 release.
- The pinned `dtolnay/rust-toolchain` commit hardcodes 1.100.0 and declares no
  `toolchain` input. All 12 steps that passed one were dropped; each had raised
  an "Unexpected input(s)" annotation.
- `scripts/workflow_contracts/` checks both, with negative tests in
  `scripts/tests/validate_ci_release_workflows.test.mjs`.

## Dynamic-shape TensorRT engine cache (`0c62238`, `512946f`)

- ONNX Runtime loads or builds the engine of a dynamic-shape model on the first
  run, and builds again when a tile widens the shape range. Every run that can
  touch the cache now holds `<entry>.lock`. Runs within shapes the session
  already ran take no lock and do no disk I/O.
- `<entry>.building` marks a run that writes the cache. An entry whose marker
  survives (a killed build) is moved aside and rebuilt. A cached engine that
  fails on the first run is moved aside and the run is retried once on a new
  session.
- Only the first run of a session can blame the cached engine. A later failed
  widening build keeps the cache when it wrote nothing, and leaves the marker
  when it changed the engine or profile. After a failed build, the next run
  locks even for known shapes.
- The session is dropped before its entry is renamed: Windows refuses to rename
  a directory with open files.

## Unix media subprocess lifetime (`4120e65`, `d22e56d`)

- On Linux, FFmpeg, FFprobe, mkvmerge and mkvpropedit are forked from one
  never-exiting spawner thread with `PR_SET_PDEATHSIG(SIGKILL)`, so they die
  with the worker even on SIGKILL. The signal follows the thread that forked
  the child, which is why it must be a thread that never exits.
- Each media child is registered in `ACTIVE_CHILDREN`;
  `kill_active_children()` SIGKILLs their process groups when the server or
  desktop app exits with jobs still running.
- A PID leaves the registry under the registry lock while the child is still
  unreaped (`waitid` with `WNOWAIT` before the reaping wait), so a reused PID is
  never signalled. `TrackedChild` remembers whether it already reaped, so a
  second wait or drop never touches a PID that may belong to another child.
- `prctl` is variadic and reads four `unsigned long`s; pass all of them at that
  width.

## Advisory locks unlock on drop (`7bec135`)

- `flock(2)` locks belong to the open file description. Dropping a `File` only
  closes this process's descriptor, and a child forked by another thread keeps
  a copy until it execs. With media children now forked (above), the lock
  could stay held for a moment after its owner dropped it. Reloading iroh
  relays could then fail to reopen `iroh.lock` with "already in use", and
  parallel core tests failed to reopen `instance.lock`, `auth.lock` and
  `cache.lock`.
- `FileLock` in `crates/core/src/file_lock.rs` (and a private copy in
  `crates/transport/src/identity.rs`, since transport does not depend on core)
  calls `File::unlock()` on drop, which releases the lock for every copy of the
  descriptor at once. A crash still holds nothing, because the kernel releases
  the lock when the last copy closes.
- Any new advisory lock should use `FileLock`. Test probes that `try_lock()` a
  lock file should `unlock()` it before dropping it.

## Cancel fencing for keyed submissions (`40a8aea`)

- New worker route `DELETE /api/jobs/by-idempotency-key/{key}`: 200 with the
  job a keyed run created, otherwise 204. On 204 the key is recorded in the
  `cancelled_idempotency_keys` table (`jobs.db` schema v5), and a later
  `POST /api/run` with it gets 409 `submission_cancelled` and creates no job.
  Records survive a restart and are pruned at startup after seven days.
- Controller sends the `DELETE` when a task whose submission reply was lost is
  cancelled or discarded. Workers up to v0.1.12 answer 405, and Controller
  falls back to the `GET`, which leaves a small window for a late run. No 404
  counts as "not accepted". Protocol-1 workers still get the keyed run
  replayed. This is an additive change within protocol 2.

## Discarded tasks and retention (`b3e8aa3`, `d26e486`)

- Migration `0017_discard_worker_folder_pending.sql` adds
  `tasks.discarded_worker_folder_pending`. A discarded task whose Worker folder
  could not be deleted stays in history; each retention sweep retries the
  delete once the Worker is online and purges the task when the folder is gone.
- A sweep tries at most 100 folders and the next sweep starts after the last
  one it tried, so a large backlog cannot starve later tasks. A Worker that is
  offline or fails is skipped for the rest of the sweep, and one client per
  Worker is reused within the sweep.
- Protocol-1 Workers cannot confirm that a submission without a known job never
  started one, so those folders stay. Deleting the Worker from Controller
  releases its tasks to normal retention.
- `sweep_until` takes the shutdown token, so a sweep waiting on a slow Worker
  does not stall Controller shutdown; the next sweep resumes where it stopped.
