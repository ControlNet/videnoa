# Core nodes and runtime review fixes (2026-12-19)

Branch `fix/review-core-nodes-runtime`, 14 findings from the wave 1 review of core nodes, TensorRT, subprocesses, HTTP and the CLI.

## Rules these fixes set

- A cancel must surface as `WorkflowCancelled` (`check_cancelled_rx` or `ExecutionContext::check_cancelled`). Ad-hoc error strings make `is_cancellation` report the job as failed.
- Interpolator stages (`run_interpolator_loop` and the parallel lanes in `streaming_executor/parallel_interpolator.rs`) put the pipeline's internal cancel receiver (`cancel_tx.subscribe()`) in their `ExecutionContext`. Processor stages still get no receiver. Because a failing stage cancels the others, `keep_first_failure` in `execute_pipeline_stages` keeps a real failure over a cancellation error that arrived first.
- `SessionConfig.cancellation` carries the job's cancel into `ManagedSession`. TensorRT cache-lock waits poll `try_lock` every 50 ms and check the cancel again right after taking the lock.
- `has_trt_cache_files` needs an `.engine`. A `.profile` alone counts as unbuilt. `trt_cache_files` still lists both, so snapshots and removal cover profiles. A cached first run is snapshotted but not marked, and it gets `.building` only if it fails after changing the files.
- Model hashing for cache keys opens with `O_NONBLOCK` on Unix, rejects anything that is not a regular file, caps the size at 4 GiB and reads in 64 KiB chunks.
- Job probes call `ensure_regular_file`, then `run_ffprobe_unless_cancelled` with `JOB_PROBE_TIMEOUT` (300 s). `estimate_total_frames` returns `Result<Option<_>>` so a cancel stops the job before the decoder starts.
- Dropping a running `TrackedChild` kills its process group under the `ACTIVE_CHILDREN` lock and reaps it. Untracked children rely on `Child` caching a reaped status, so a reaped PID is never signalled.
- No helper thread of a child panics when it cannot start. `read_to_end_on_thread` and `StderrTail::spawn` return `io::Result`, and `collect_with_timeout` starts its stdin writer through `thread::Builder`. On error the caller drops the child, which kills and reaps it. The test `output_without_threads_left_fails_and_reaps_the_child` forces EAGAIN in a helper process by lowering the soft `RLIMIT_NPROC`. Root is exempt, so the test skips under root.
- The Linux spawner keeps its sender in a `Mutex<Option<_>>` and caches only a successful start.
- Resize's 16384-pixel side limit (`resize::read_dimension`) applies to both `ResizeNode::execute` and the compiled output scale in `push_output_scale`. Rescale relies on `resize_rgb24` to check the frame length.
- Scalar string nodes go through `string_replace::BoundedString`: a 16 MiB cap, with a cancel check about every 64 KiB. The template brace scan uses a forward-only cache, so it runs in linear time.
- `FrameInterpolation` accepts multipliers 2 to 16 through `read_multiplier`, checked before the model loads. The expected output is `(N - 1) * m + 1` frames.
- HTTP clients use `.referer(false)`. `HttpRequest` stops any cross-origin redirect that would resend a non-empty body. reqwest 0.13.5 follows redirects through tower-http 0.6.11 (`follow_redirect/mod.rs`), which clears the body on a 303, and on a 301 or 302 only for POST. So 307 and 308 are stopped for every method, and 301 and 302 for every method except POST. `headers_json` allows at most 256 headers.
- `WorkflowInputNode::from_params` returns `Result` and rejects the port names `ports`, `interface_inputs` and `interface_outputs`.
- `main.rs` prints `Error: …` to stderr when no tracing subscriber is installed, which covers `auth reset`.

## Test notes

- A same-origin redirect connect failure that the origin can still count works through an https upgrade on the same host to an unused port. `is_same_origin_or_https_upgrade` ignores the port for upgrades.
- CI has no FFmpeg. The FFprobe-on-FIFO cancel test is `#[ignore = "requires ffprobe"]`. Run it with `cargo test -p videnoa-core --lib -- --ignored probe_blocked_on_a_fifo`.
- `PortData` and `Frame` don't implement `Debug`, so tests use `.err().expect(..)` instead of `expect_err`.
- The app crate has no dev-dependencies. `crates/app/tests/cli_errors.rs` uses only std and `CARGO_BIN_EXE_videnoa`.
