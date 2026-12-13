# v0.1.12 release preparation

## Candidate

- Release branch: `release/0.1.12`, cut from `dev` at `d271b8e` (344 commits
  ahead of `v0.1.11` / `3a5e8da`).
- Major changes included since `v0.1.11`:
  - Post-quantum hybrid key exchange (`X25519MLKEM768`) across `iroh 1.7.0`
    tunnels and `reqwest 0.13.5` + `rustls` (`prefer-post-quantum`) outbound
    HTTPS; OpenSSL and `native-tls` removed
    (`post-quantum-transport-2026-12-13.md`).
  - Whole-repo review fixes across Worker, Controller, both WebUIs, Windows
    packaging/runtime, and desktop single-instance handling
    (`agy-review-verified-2026-12-11.md`).
  - Rust toolchain `1.100.0`, workspace license `AGPL-3.0-only` + `cargo-deny`
    CI enforcement, `ort` crate `2.0.0-rc.15` (holding ONNX Runtime `1.23.2`
    and TensorRT `10.9` per `ort-1.32-trt-10.16-benchmark-2026-11-16.md`).
  - Tier 1 + Tier 2 frontend and Rust dependency upgrades resolving
    `RUSTSEC-2026-0459` and all `npm audit` findings
    (`dependency-upgrades-2026-12-13.md`).
- Version bump: `[workspace.package] version = "0.1.12"` in `Cargo.toml`,
  followed by `cargo update -w --offline` (updating all 6 workspace entries
  in `Cargo.lock`). `crates/desktop/tauri.conf.json` inherits the workspace
  version; frontend `package.json` files remain `0.0.0`.
- Publication follows the `master`-triggered Release Workflow after candidate
  CI passes on `release/0.1.12`. Afterwards, replace the auto-generated
  GitHub Release body with `release-v0.1.12-body.md`.

## Candidate verification

- `dev` (`d271b8e`) passed full `Unittest Workflow` (run `49109981635`,
  15/15 jobs) before cutting `release/0.1.12`.
- Local candidate checks on `release/0.1.12`:
  - `cargo update -w --offline` (clean diff of 6 workspace crate versions in
    `Cargo.lock`)
  - `cargo deny --locked check advisories licenses`
  - `scripts/tests/controller_docs_test.sh`
  - `scripts/tests/docker_slimming_contract_test.sh`
  - `scripts/validate_ci_release_workflows.mjs` (validated against the main
    checkout's `controller-web/node_modules`)
- Candidate CI (`Unittest Workflow`) on `release/0.1.12` must pass all 15/15
  jobs before merging to `master`.

## Compatibility checked for the upgrade notes

- **Protocol and Controller DB:** `PROTOCOL_VERSION` remains `2`;
  `crates/controller/migrations/` has zero new migrations since `v0.1.11`.
- **TensorRT cache:** ONNX Runtime (`1.23.2`) and TensorRT (`10.9`) did not
  change, so existing `trt_cache/` engines are reused without rebuilding.
- **Worker SQLite:** `jobs.db` auto-migrates to schema v4 (`job_staged_files`
  tracking); `auth.sqlite3` adds `instance` (per-instance cookie scope — one
  fresh Worker WebUI login required when password-protected) and `iroh_peers`.
  Existing `argon2 0.5.3` password hashes remain valid under `argon2 0.6.0`.
- **TLS / certificate validation:** Outbound HTTPS in both Worker and
  Controller now uses `rustls-platform-verifier` (OS certificate store).
  Linux Worker outbound HTTPS requires SAN entries and TLS 1.2+.
- **iroh PQC interoperability:** `iroh 1.7.0` negotiates `X25519MLKEM768`
  with `1.7.0+` peers and relays, and falls back to `X25519` for `v0.1.11`
  peers. Self-hosted `iroh-relay` deployments should upgrade to `1.7.0+`.
- **Workflow / HTTP / CLI stricter checks:** Multiple edges into one input
  port are rejected at submission; `HttpRequest` does not resend non-idempotent
  methods after connect/redirect; CLI `videnoa run` accepts `--param
  key=value` (ad-hoc dynamic `--<key>` flags removed).
- **Cross-OS Controller data roots:** Explicitly documented as unsupported
  between Windows and Linux because `sqlx` hashes raw migration bytes.
