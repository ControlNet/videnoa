# Core trade-off rulings (2026-12-20)

## Native library search (`<cwd>/lib`)

`runtime.rs` stays as it is. With `ORT_DYLIB_PATH` unset, `candidate_lib_dirs`
probes `<exe_dir>/lib`, `<exe_dir>/../lib`, `<cwd>/lib` (then `/usr/local/lib`,
`/usr/lib` on Unix), and `preload_libs_from_dirs` dlopens every CUDA/cuDNN/
TensorRT library it finds there. Setting `ORT_DYLIB_PATH` skips both the search
and the preload. The README documents this next to the `<cwd>/bin` note.

## Worker passwords and HTTP whitespace

HTTP header parsing drops leading and trailing whitespace, so a password like
`"secret "` works for JSON login but not as `Authorization: Bearer` or over the
iroh CONNECT path. Rule:

- `valid_new_password` (used only by `SetPassword`) adds `value.trim() == value`
  on top of `valid_password`. `trim` uses Unicode White_Space, so U+3000 counts.
- Login, Bearer and `verify` keep `valid_password`, so a password saved before
  the rule still signs in and can be changed or disabled.
- The WebUI never shows the server's 400 text: `authRequest` maps every status
  except 401/429 to `requestFailed`. The client-side check in
  `AccessSettings.tsx` (`/^\s|\s$/u`) is what the user sees.
- Tests building a direct `HeaderValue` keep edge spaces that a real HTTP parser
  would strip, so they can pass for passwords that fail in production.

## Downloader scratch under the data directory

- `ExecutionScratch::in_dir(parent)` roots an execution's scratch in `parent`
  (created `0700`, kept on drop). `ExecutionScratch::default()` still uses the
  system temp dir; CLI `videnoa run` and previews use that.
- Server jobs use `<data_dir>/scratch` (`SCRATCH_DIR` in `server/mod.rs`), a
  sibling of `workspace/`, so the files API cannot reach it.
- `remove_abandoned_scratch` runs in `AppState::new` only when the instance lock
  is owned. A second instance that fails the lock must not sweep, or it would
  delete a live job's downloads. It matches `videnoa-*downloads-*` names, uses
  `DirEntry::file_type` (no link following), and `remove_dir_all` does not
  follow inner links.
- The sweep refuses a `scratch` parent that is a symlink or not a directory
  (checked with `symlink_metadata` before `read_dir`): a link to `/tmp` would
  otherwise sweep live CLI or other-Worker scratch. `AppState::new` logs the
  error and starts anyway.
- One bad entry never stops the sweep: entry, `file_type` and removal errors
  are logged (quietly skipped when `NotFound`) and the loop continues.
- On Windows a directory symlink has `is_dir() == false` and `remove_file`
  fails on it with access denied; `FileTypeExt::is_symlink_dir` picks
  `remove_dir`, which removes the link without entering it. Only type-checked
  for `x86_64-pc-windows-gnu`, not run.
- No byte cap on downloads, by decision: large remuxes must not be cut off.
- `test_data_dir()` in server tests lives under `temp_dir()`, so assert "is
  under data_dir/scratch", never "is not under /tmp".
