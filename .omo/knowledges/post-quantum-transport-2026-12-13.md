# Post-quantum transport: iroh 1.7.0 and reqwest 0.13.5 (2026-12-13)

Every TLS handshake Videnoa starts now offers the hybrid `X25519MLKEM768`
first: iroh tunnels, relay and pkarr connections, and outbound reqwest HTTPS
in the Worker and the Controller. Branch `feat/pqc-transport`. Decisions a
later change could undo by accident:

## iroh 1.7.0

- **Backend is `tls-ring-ml-kem`, iroh's default.** `iroh_relay::tls::default_provider()`
  is ring's provider with noq's pure-Rust `X25519MLKEM768` prepended; ring's
  classical groups follow, so older peers and relays fall back to `X25519`.
  Check with `cargo tree --locked -p <bin> -e no-dev -f '{p} [{f}]' -i iroh-relay`:
  it must list `tls-ring-ml-kem` and not `tls-aws-lc-rs`.
- **One provider for everything.** `Builder::bind` passes the endpoint
  provider to QUIC, relay HTTPS/WebSocket, the pkarr reqwest client
  (`tls_backend_preconfigured`) and the DNS resolver's DoT/DoH config. The
  default resolver uses the system nameservers over UDP/TCP, so ordinary DNS is
  not covered.
- **aws-lc-rs in the graph does not switch iroh.** iroh's `cfg` reads
  iroh-relay's own `tls-aws-lc-rs` feature, not rustls features. Enabling
  `iroh/tls-aws-lc-rs` would switch the backend to aws-lc-rs. It would also turn
  on rustls `prefer-post-quantum`, so it is not needed for PQ.
- **Relay hop vs peer path.** Controller↔Worker QUIC is end-to-end through a
  relay, so it is PQ whenever both peers are on 1.7.0. The client↔relay TLS hop
  is PQ only with iroh-relay ≥ 1.7.0.
- **Reading the group.** iroh's `Connection::key_exchange_group()` is
  `#[cfg(test)] pub(crate)`. `tunnel::key_exchange_group` downcasts
  `handshake_data()` to `noq::crypto::rustls::HandshakeData`, which is why
  transport depends on `noq = "=1.7.0"` (`default-features = false,
  features = ["rustls"]`). Keep the noq pin equal to iroh's.
- **Logging.** Client logs `iroh tunnel connection established`, Server
  `... accepted`, at debug with `peer` (short id) and `kx_group`. Debug is
  deliberate: the server line fires per handshake, before authentication.
- **Tests.** `relayed_round_trip` asserts `X25519MLKEM768` on production-built
  endpoints, and `key_exchange_tests` covers both directions with an X25519-only
  peer. A log-capture test with `tracing::subscriber::set_default` did not
  work: callsites first hit by other parallel test threads stay disabled for a
  thread-local subscriber, so it captured nothing. Do not retry that approach.
- iroh 1.7.0 dropped `paste` (RUSTSEC-2024-0436 ignore removed) and
  tokio-rustls-acme 0.11 no longer depends on chrono. chrono still arrives
  through netwatch and wmi.

## reqwest 0.13.5 and rustls

- **One reqwest.** Core moved off 0.12 native-tls (OpenSSL on Linux, schannel
  on Windows) and the Controller off 0.12.28 `rustls-tls`. native-tls, openssl,
  openssl-sys, hyper-tls and tokio-native-tls are gone, and so is `libssl-dev` from the
  worker Dockerfile builder stage.
- **Features.** The workspace reqwest uses defaults (`rustls` = aws-lc-rs +
  platform verifier, `charset`, `http2`, `system-proxy`) plus `json`,
  `blocking` and `query`. `query` became opt-in in 0.13; `jellyfin.rs` needs it.
  The Controller keeps `default-features = false` + `json`, `rustls`, `stream`.
- **`prefer-post-quantum` must be wired per package.** reqwest turns rustls
  default features off, which drops `prefer-post-quantum`. aws-lc-rs then
  offers X25519 first and the hybrid last. The workspace has
  `rustls = { version = "0.23.46", default-features = false, features = ["prefer-post-quantum"] }`
  as a normal dependency of core and the Controller. Cargo resolves features
  per build, and Docker builds `-p videnoa-app` / `-p videnoa-controller`
  alone, so a single crate enabling it is not enough. A rustls dev-dependency
  with default features would mask a missing normal feature in tests, so keep
  any rustls dev-dependency at `default-features = false`.
- **Certificates come from the OS store.** reqwest 0.13 `rustls` uses
  rustls-platform-verifier. On Linux that means the system store, so both
  runtime images must keep `ca-certificates`. On Windows the OS verifier is
  used. The Controller used to trust bundled webpki roots, so it now also
  trusts locally installed CAs. On Linux the Worker went from OpenSSL to
  webpki: hostnames match only subjectAltName, with no Common Name fallback,
  and TLS 1.2+ only.
- **Tests.** `tests/tls_post_quantum.rs` in core and the Controller runs a
  std-thread rustls TLS 1.3 server with `[X25519, X25519MLKEM768]`, X25519
  first. A rustls server picks the first client-offered group it supports
  (`server/hs.rs` `choose_suite_and_kx_group`), so the result reflects the
  client. The tests assert the group on the server side and use `.no_proxy()`.
  Removing the feature makes the test report `X25519`; that was checked by
  mutation.

## Verification (2026-12-13)

All passed with `CARGO_TARGET_DIR` set to a separate target directory:
- `cargo tree -i rustls` shows `prefer-post-quantum`
- `cargo tree -i reqwest` shows only 0.13.5
- `cargo tree -i native-tls` and `cargo tree -i openssl` match no packages
- fmt and per-file rustfmt
- workspace clippy `-D warnings`
- cargo-deny
- tests: protocol 13, transport 18 (+1 ignored), core `--lib --tests` 1076, app 28, desktop 2, controller `--all-targets` 809
- docker slimming contract

cargo-deny needs `cargo deny --locked check advisories licenses`. Putting
`--locked` after `check` is rejected.

## Open boundaries

- **Windows.** No local Windows build. aws-lc-sys was already in all three
  binaries' MSVC graphs before this change, and rustls enables aws-lc-rs
  `prebuilt-nasm`, so no new native toolchain is expected. CI on
  `windows-latest` is the real check.
- **Docker images.** Not rebuilt locally after dropping `libssl-dev`.
- **Signatures.** Peer authentication is still Ed25519 (`iroh.key`), and server
  certificates are still classical. Only the key exchange is post-quantum.
- **Inbound listeners stay plaintext HTTP/1.1.** HTTPS for browsers depends on
  the reverse proxy's TLS stack (Caddy 2.10+, Nginx with OpenSSL 3.5+).
