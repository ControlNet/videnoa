## What's new

- **Post-quantum hybrid key exchange (`X25519MLKEM768`) across tunnels and outbound HTTPS.** `iroh` moves from 1.4.1 to 1.7.0 (`tls-ring-ml-kem`), offering `X25519MLKEM768` first on Controller-to-Worker QUIC tunnels, relay connections, and `pkarr` HTTPS lookups while falling back to `X25519` for older peers and relays. Each new tunnel connection logs its negotiated `kx_group` at debug level (`RUST_LOG=info,videnoa_transport=debug`) with no credentials. Outbound HTTPS in both Worker and Controller moves to `reqwest 0.13.5` on `rustls` (`aws-lc-rs` with `prefer-post-quantum`), removing `native-tls` and OpenSSL from the build.
- **Cross-platform Windows Controller and Worker fixes.** A Linux Controller now drives Windows Workers without path-separator mismatches (no longer failing downloads with 404). On Windows, Controller downloads, temporary workspace removal, long-path publication (`MoveFileExW`), and plain absolute data/cache roots (such as `D:\videnoa`) now work reliably, child processes start with `CREATE_NO_WINDOW`, and Controller library tests run in Windows CI.
- **Hardened authentication, rate limiting, and tunnel boundaries.** Worker Bearer rate limiting runs before the in-memory password cache and cache hits no longer reset another client's failure window. Unknown iroh peers share a rate-limit bucket, known iroh peers persist across Worker restarts, unauthenticated tunnel connections close after their deadline, and settings changes or password removal are refused through the iroh tunnel so a client cannot sever its own tunnel. Both WebUIs refuse enabling `secure_cookie` over plain HTTP.
- **Single-instance desktop app and strict loopback binding.** `videnoa-desktop` enforces a single instance (restoring and focusing the existing window on a second launch) and opens its local server on `127.0.0.1` instead of `localhost`.

## Fixes and reliability

Worker

- **Variable-frame-rate and high-FPS video handling.** `VideoInput` ignores timebase-sized `r_frame_rate` values (such as `90000/1` on phone or screen recordings that previously produced 1 ms outputs), prefers lower `avg_frame_rate`, and fails clearly when a source above 210 fps has no usable average frame rate.
- **Safer muxing, cancellation, and overwrite protection.** `VideoOutput` passes source start-offset sync to `mkvmerge`, checks cancellation during FFmpeg wait and running `mkvmerge` muxes, and rejects an output path matching the decoder's source file even when `source_path` is wired elsewhere.
- **Super-resolution, interpolation, and download guards.** Tiled super-resolution validates scale and dimensions before allocating buffers, accepts FP16 tensor frames, enforces even 4:2:0 output dimensions when no resize stage is present, and checks model output shapes before cropping. `Downloader` uses a per-read stall timeout instead of a 30-minute total wall-clock cap (so large downloads no longer time out mid-transfer), isolates scratch directories per user, and caps filenames.
- **Workflow graph and persistence hardening.** A second connection into the same input port is rejected at submission; nested `Workflow` nodes are validated before queueing; saved workflows are replaced atomically by rename; terminal job state waits for durable SQLite commit with automatic retry; job staged outputs are tracked per volume for cleanup; and `models_dir` is discovered live per request (with RIFE models classified as `FrameInterpolation`).
- **`HttpRequest` safety.** Non-idempotent requests (such as `POST`) are no longer resent after a connection was established or redirected, custom headers stay on their original origin across redirects, response reading stops promptly on cancel, and transport errors omit URLs, credentials, headers, and request bodies.
- **CLI `videnoa run`.** Accepts `--data-dir` and parses `--param key=value` according to the `WorkflowInput` port type (`Int`, `Float`, `Bool`, `Str`/`Path`).
- **Session, logs, and file endpoints.** Worker session cookie names are scoped per instance, raw Cookie header bytes are parsed directly (shared with the Controller via `videnoa-protocol`), console logs and panic crash files are redacted like the log file, WebSocket sends are bounded by a 15-second timeout, non-file download targets (such as FIFOs) are rejected before opening, and `/api/fs/browse` applies prefix filtering before truncating.

Controller

- **Orchestration and cancellation safety.** Clicking **Abandon** while a slow Worker is still answering a cancellation request no longer triggers a fatal `IllegalCommand` exit. Local `Verify` and `Publish` steps no longer stall behind an authentication-blocked Worker. Task stages are bounded concurrently, shutdown stops accepting HTTP requests immediately and bounds connection drain, and malformed upload/download recovery fails cleanly instead of looping.
- **Data-root and cache-root migration.** Settings validates destination roots before persisting or changing directory permissions, startup accepts existing non-empty cache roots, and resuming an interrupted `Copying` migration removes stale SQLite `-wal` sidecars so old WAL frames cannot corrupt the destination database.
- **Session and Bearer auth.** Session lifetime bounds match between startup and Settings (up to 100 years), tightened idle lifetimes apply to existing sessions immediately, passive Bearer rechecks stay out of the login failure limiter, SSE streams run due auth rechecks before sending events, and non-ASCII Bearer passwords are accepted.

Worker WebUI

- Fixed `PerformancePage` never updating when polls take longer than the refresh interval (now only drops responses older than the last applied sample).
- Upgraded `eslint-plugin-react-hooks` to 7.1 and fixed the comparison-viewer drag cursor staying `"grab"` while panning.
- Deleting a node and its edges now undoes in one step; changing dynamic `StringTemplate` or `Workflow` ports preserves unaffected edges; editing numeric inputs keeps drafts while typing; and `RunWorkflowDialog` / `RunFromEditorDialog` use port defaults for blank numbers, guard against double submit, and ignore stale workflow fetches.
- Settings refuses enabling `secure_cookie` over plain HTTP, preserves unsaved edits across password or language reloads, and guards saves against stale responses.

Controller WebUI

- Fixed batched SSE renders dropping earlier task or worker updates when multiple updates arrive in the same frame, and replayed SSE deltas that arrived during in-flight reads.
- After a 409 version conflict in **Edit Worker**, the form reloads the live values so the next save succeeds; deleting a Worker uses its live version and shows iroh Endpoint IDs.
- Batch task creation allows skipping failed rows, keeps committed rows fixed once creation starts, and preserves idempotency keys across 5xx, malformed, or undone uncertain responses.
- Mapped raw API error codes to readable messages, validated whole-number settings fields and lowercase worker URL schemes, handled Windows backslash paths in task headers, and fixed duration formatting (`1m 60s`).

Build, Docker, and dependencies

- Moved the Rust toolchain to `1.100.0`, declared `AGPL-3.0-only` across the workspace, and enforced `cargo-deny` advisories and license checks in CI.
- Upgraded `ort` crate to `2.0.0-rc.15` (keeping ONNX Runtime `1.23.2` and TensorRT `10.9` so existing `trt_cache/` engines are reused directly).
- Upgraded database, crypto, and system crates (`sqlx 0.9.1`, `rusqlite 0.43.0` with bundled SQLite `3.54.1`, `argon2 0.6.0`, `sha2 0.11.3`, `base64 0.23.1`, `toml 1.2.3`, `cap-std`/`cap-fs-ext 4.0.3`, `rustix 1.1.6`, `tower-http 0.7.1`, `windows-sys 0.101.0`, `rustls 0.23.49`, `tauri 2.13.1`), resolving `RUSTSEC-2026-0459` and leaving zero active vulnerability ignores in `deny.toml`.
- Upgraded frontend dependencies (`i18next 27.2.12`, `react-i18next 18.0.3`, `typescript-eslint 8.75.0`, `cross-spawn 7.1.2`); both `web` and `controller-web` report 0 `npm audit` vulnerabilities.
- Worker Dockerfile verifies the ONNX Runtime archive SHA-256, bundles ONNX Runtime and TensorRT license files, creates `/app/data` instead of unused `/app/config`, honors `PORT` in `HEALTHCHECK`, and drops `libssl-dev`.

## Downloads and Docker

Linux and Windows Worker bundles and standalone Controller archives are available below. Download all parts of a split Worker bundle before extracting the `.7z.001` file.

- Worker: `controlnet/videnoa:0.1.12`
- Controller: `controlnet/videnoa-controller:0.1.12`

Both image repositories also publish `latest`. The Controller does not require a GPU.

## Upgrade

Back up Worker configuration and data, and Controller data, before upgrading. Keep the same persistent directories when replacing containers. Protocol version stays `2` and the Controller database schema is unchanged from v0.1.11 (no new Controller SQL migrations).

- **Existing TensorRT engines are reused.** ONNX Runtime (`1.23.2`) and TensorRT (`10.9`) did not change, so `trt_cache/` does not need to rebuild.
- **Worker password logins need one fresh sign-in.** Worker session cookie names are now scoped per instance; existing password hashes (`Argon2id`) continue to verify normally. `jobs.db` migrates automatically to schema version 4 and `auth.sqlite3` adds tables for instance cookie scope and known iroh peers.
- **Post-quantum key exchange and self-hosted relays.** Upgrading both Controller and Worker enables `X25519MLKEM768` automatically on iroh tunnels while staying compatible with v0.1.11 peers over `X25519`. If you run a self-hosted `iroh-relay`, upgrade it to `1.7.0` or later for post-quantum key exchange on the relay hop. If you terminate browser HTTPS at a reverse proxy, enable `X25519MLKEM768` on the proxy (default in Caddy 2.10+ and Nginx on OpenSSL 3.5+).
- **Outbound HTTPS uses the OS certificate store.** Both Controller and Worker now verify outbound HTTPS certificates with `rustls-platform-verifier` (`ca-certificates` on Linux, included in the Docker images; OS verifier on Windows). Locally installed private CAs now work in the Controller too. On Linux, Worker outbound HTTPS (`JellyfinVideo`, `HttpRequest`, `Downloader`, model downloads) now requires certificates to list the host in `subjectAltName` (no Common Name fallback) and requires TLS 1.2+.
- **Stricter workflow and HTTP checks.** Saved workflows that wire two edges into one input port are rejected at submission (re-save in the editor to replace the extra edge). `HttpRequest` no longer resends `POST` or other non-idempotent methods after a connection was established or redirected. CLI `videnoa run` uses `--param key=value` (ad-hoc dynamic `--<key>` flags are removed).
- **Cross-OS Controller data roots are unsupported.** Moving a Controller data root between Windows and Linux is not supported because `sqlx` hashes raw migration file bytes.

See the [Worker and Docker instructions](https://github.com/ControlNet/videnoa/blob/v0.1.12/README.md), [Controller archive and Docker guide](https://github.com/ControlNet/videnoa/blob/v0.1.12/README-controller.md), [Controller reference](https://github.com/ControlNet/videnoa/blob/v0.1.12/docs/controller.md) and [iroh guide](https://github.com/ControlNet/videnoa/blob/v0.1.12/docs/iroh.md).

**Full changelog:** https://github.com/ControlNet/videnoa/compare/v0.1.11...v0.1.12
