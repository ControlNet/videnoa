# Tier 1 & Tier 2 dependency upgrades (2026-12-13)

This pass clears every Rust crate listed as "still behind" in
`rust-1.100-and-dependency-advisories-2026-11-15.md` and brings `npm audit` to
0 vulnerabilities in both frontends, while leaving Rust `1.100.0`, ONNX Runtime
`1.23.2`, TensorRT `10.9`, and frontend cross-major framework upgrades (Vite 8,
Vitest 5, ESLint 10, TypeScript 7, React Router 8, XYFlow 13) untouched.

## Frontend (`web/` and `controller-web/`)

- **`web/`**: upgraded `i18next` (`^25.8.7 -> ^27.2.12`) and `react-i18next`
  (`^16.5.4 -> ^18.0.3`) to resolve `GHSA-6jcc-5g8w-32mx` (`i18next < 26.3.4`),
  plus in-range updates (`typescript-eslint 8.75.0`, `cross-spawn 7.1.2`,
  `minimatch 11.0.13`, Radix UI patches, `recharts 3.11.3`, `react-router 7.18.7`).
  - `i18next 27`'s `TFunction` no longer matches hand-written
    `(key: string, options?: Record<string, unknown>) => string` callbacks;
    `JobsPage.tsx` and `PerformancePage.tsx` now take `TFunction<"jobs">` and
    `TFunction<"common">`, matching `src/i18n/node-title.ts`.
  - Both `i18next 27` and `react-i18next 18` require Node `>= 22`; CI and both
    Dockerfiles already build on Node `24`.
- **`controller-web/`**: lockfile refresh (`typescript-eslint 8.75.0`,
  `cross-spawn 7.1.2`, `minimatch 11.0.13`, `react-router 7.18.7`,
  `@playwright/test 1.66.0`, `@axe-core/playwright 4.14.1`, `js-yaml 4.3.3`).
- Both apps now pass `npm audit` and `npm audit --omit=dev` with **0 vulnerabilities**.

## Rust workspace

### Database stack (`sqlx 0.9.1` + `rusqlite 0.43.0`)
- `sqlx-sqlite 0.9.1` accepts `libsqlite3-sys >=0.30.1, <0.41.0`, aligning with
  `rusqlite 0.43.0` (`^0.40.0`) on a single `libsqlite3-sys 0.40.0` (bundled
  SQLite `3.54.1`).
- That resolves `RUSTSEC-2026-0459`; the last real vulnerability ignore in
  `deny.toml` is gone. Only four unmaintained transitive-dependency ignores
  remain (`chrono`, `zvariant`, `zbus_names`, `zvariant_derive`).
- `sqlx 0.9` requires `&'static str` or `sqlx::AssertSqlSafe` for dynamic query
  strings; all 24 persistence queries in `crates/controller/src/persistence/`
  build SQL exclusively from static column/status constants with `?` parameter
  bindings and are wrapped in `AssertSqlSafe`. `sqlx` uses the `sqlite-bundled`
  feature (omitting unused `load-extension`, `deserialize`, and `unlock-notify`).
- Existing `crates/controller/migrations/*.sql` files were untouched; `sqlx 0.9`
  keeps raw `Sha384` migration checksums, verified against released database
  fixtures (`v0.1.9.sql`, `v0.1.10.sql`).

### Crypto & auth (`argon2 0.6.0`, `sha2 0.11.3`, `getrandom 0.4.4`, `base64 0.23.1`)
- `argon2 0.6.0` preserves identical `Argon2id` defaults (`v=19`, `m=19456`,
  `t=2`, `p=1`, 16-byte random salt via `getrandom`). Regression tests in both
  `videnoa-core` and `videnoa-controller` pin a real `argon2 0.5.3` PHC vector
  and verify it through production auth paths.
- `rand_core` was dropped from manifests because `0.10` no longer exports
  `OsRng`; the two Controller RNG sites (`auth/session.rs`, `lifecycle/retry.rs`)
  call `getrandom::fill` / `getrandom::u32` directly.
- `digest 0.11` removed `LowerHex` (`{:x}`) on digest outputs; formatting now
  uses `hex::encode` (workspace `hex 0.4.3`), pinned with a known-answer test
  for `RequestFingerprint`.

### Filesystem, config, HTTP & Windows (`toml 1.2`, `cap-std 4`, `rustix 1.1`, `tower-http 0.7`, `windows-sys 0.101`)
- `toml 1.2.3+spec-1.1.0` quotes Windows paths with single quotes (`'C:\...'`),
  which `figment 0.10.19` (`toml 0.8.23`) parses cleanly.
- `cap-std` / `cap-fs-ext` `=4.0.3`, `rustix 1.1.6` (with `unsafe_code = "forbid"`
  kept intact), `tower-http 0.7.1`, and `windows-sys 0.101.0` upgraded cleanly.
- `rustls 0.23.48+` deprecated `ring::default_provider()`; the X25519-only
  interop test in `videnoa-transport` now builds its classical peer on
  `aws_lc_rs` with `kx_groups = [X25519]`. Production `iroh` still uses
  `tls-ring-ml-kem`, and both `videnoa-app` and `videnoa-controller` keep
  `rustls 0.23.49` with `prefer-post-quantum`.
- `tauri 2.13.1` regenerated `crates/desktop/gen/schemas/*.json` (adding
  read-only `core:path` `allow-resolve-external-bin` and tray icon/menu helpers
  to `core:default`).

## Lessons to keep
- Always run **both** `cargo fmt --all -- --check` and per-file
  `git ls-files -z '*.rs' | xargs -0 -n1 rustfmt --edition 2021 --check`
  (`cargo fmt` does not traverse `include!`-ed Controller modules).
- Check both debug and `--release` with `cargo check --workspace --all-targets`:
  once `tower-http` stopped sharing a version with a transitive dependency,
  Cargo 1.100's `unused_dependencies` lint flagged it in release builds
  (addressed with `#[cfg(not(debug_assertions))] use tower_http as _;`, matching
  `rust_embed`).
- `cargo check --locked --target x86_64-pc-windows-gnu --all-targets` catches
  Windows `#[cfg(windows)]` symbol/feature regressions on Linux before pushing
  to `windows-latest` CI (needs `AWS_LC_SYS_PREBUILT_NASM=1` and
  `-D_WIN32_WINNT=0x0A00` for mingw headers).
