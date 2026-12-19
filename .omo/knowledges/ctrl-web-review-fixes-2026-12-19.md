# Controller and controller-web review fixes (2026-12-19)

## Settings version across restarts
- Durable starts (`ConfigBootstrap::initialize`, `initialize_with_server_override`, both async now)
  bump the legacy `controller_settings.version` column (`UPDATE ... RETURNING version`) and seed
  the in-memory generation at `epoch << 20`. Every version of a run is above every version of an
  earlier run; the cap keeps versions below 2^53 for the browser.
- `ConfigManager::default()` and `initialize(.., None)` still start at 0. Tests must read the
  version from `GET /api/settings` instead of assuming 0 on a durable workspace.
- controller-web orders settings answers by request sequence, not by `version`.

## Worker job DELETE semantics
- `DELETE /api/jobs/{id}` cancels an active job and deletes a finished job's history; the Worker
  fences the key when it deletes history. There is no separate cancel route.
- Cancellation (`recovery/submission.rs`) now checks the job first and leaves a finished job's
  history until the Worker folder is deleted, so a later Discard can still prove the job ended.
  A job that finishes between the check and the cancel still loses its history; that window comes
  from the single DELETE route.
- MockVidenoa's non-slow DELETE removes an active job at once (cancel plus history). Use
  `Fault::SlowJobCancellation` and `request_cancel(.., settled = true)` to model a real stop.

## Identity check
- A remote job matches a task only when `workflow_source` matches too: `api_run_workflows` for
  saved workflows (names ending in `.json`), `api_run_presets` for presets. Mock fixtures must use
  these values.

## Formatting gotcha
- `cargo fmt` and per-file `rustfmt --edition 2021` disagree on some layouts (import order when a
  private `use` sits next to `pub use` lines, and long `.await?` call chains). Put private `use`
  lines in their own block and bind long arguments to a local first so both checks pass.
