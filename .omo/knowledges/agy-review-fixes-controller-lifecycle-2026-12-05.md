# agy review fixes: Controller lifecycle, recovery and health (2026-12-05)

Fixes for the lifecycle, recovery, scheduler, retry and worker-health findings in `agy-review-verified-2026-12-05.md`. Conventions they set:

- `LifecycleService::fail` returns `Conflict`, not `IllegalCommand`, when the snapshot has `cancel_requested_at`. A stage that loses a race to a cancel therefore defers, and the next pass runs the cancellation. Any caller that ran a claimed submission has to release the claim on that conflict (`retry_submission`). If it does not, `cancel_submission` finds the attempt `Owned` forever.
- `reconcile_task` returns `Terminal` for completed, failed and cancelled tasks before it does anything else. `fail_recovery` has no terminal guard of its own.
- A failed directory fsync during publication fails the task with a resumable `publication_failed`. It is no longer a stage error, which used to stop the Controller and crash-loop on restart.
- Corrupted rows with no remote paths or job id fail the task as `remote_state_ambiguous`. `RecoveryError::MissingRemoteEvidence` is gone.
- Disabled workers are never probed by the health service:
  - When `defer_worker` exhausts its retries on a disabled worker, it writes `now + health_maximum`, not `None`.
  - When a disabled worker answers a task's health check, `recover_disabled_worker` clears its outage, unless the worker is auth-blocked.
  - At the retry bound, an expired deadline is renewed.
  - Enabled workers keep `None` at exhaustion, because the health service probes them.
- A health probe's `StagePermit` ends with the probe, and `persist` takes a fresh stage. The binary does not poll the runtime during the drain, so a permit parked in a JoinSet output held the drain for the whole 30 s bound.
- Server generations in `serve_reconfigurable` are child tokens of the shutdown token, so the listener closes without the loop being polled.
- `VidenoaClient::run` maps a body that breaks off after a 2xx to `Network`, so the same key is replayed. A body that is complete but does not decode stays `MalformedPayload`. Other JSON reads are unchanged.
- Transfer retry jitter is computed in milliseconds, so a 1 s base gives 500 to 1000 ms. Tests should retry at the stored `next_retry_at`, not at a fixed offset.
- The health loop follows the live `health_seconds` and rebuilds the cache and interval when it changes. A cached catalog is neither re-inserted nor re-stamped.
- Transfer stages return `TransferError::WorkerRejected` for 401/403, host-not-allowed and 429 without spending a retry. They also skip the follow-up stat. `advance_task_inner` passes the error to `Reconciler::defer_rejected_worker`: auth blocks the worker, and anything else backs it off.
- The orchestrator runs at most 64 stages at once (`MAX_ACTIVE_STAGES` in `recovery_scan.rs`).
