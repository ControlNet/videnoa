# rustls offers X25519MLKEM768 first by default (2026-12-16)

This replaces the "`prefer-post-quantum` must be wired per package" bullet in
`post-quantum-transport-2026-12-13.md`.

- In rustls 0.23.49, `DEFAULT_KX_GROUPS` in `src/crypto/aws_lc_rs/mod.rs`
  starts with `X25519MLKEM768`, whatever features are on. `src/lib.rs`
  documents `prefer-post-quantum` as obsolete with no effect.
- Only `tests/tls_post_quantum.rs` in core and the Controller names rustls, so
  it is a dev-dependency of both, with `default-features = false` and
  `aws_lc_rs` + `std`. Production builds get rustls through reqwest and iroh.
- The `0.23.49` floor in the root `Cargo.toml` still matters. Workspace
  dev-dependencies take part in lockfile resolution, so it stops `Cargo.lock`
  from going back to a release that needs the feature.
- Both `tls_post_quantum` tests still negotiate `X25519MLKEM768` without the
  feature. To list the features a production build enables:

  ```bash
  cargo tree --locked -p videnoa-app -e normal,features -i rustls --depth 1
  ```
