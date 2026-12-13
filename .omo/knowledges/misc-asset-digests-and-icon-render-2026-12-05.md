# Pinned `misc` asset digests and icon rendering (2026-12-05)

## `scripts/misc_assets.sha256`

- `package_dist.sh`, `package_dist.ps1` and `setup_dev_media_tools.sh` check
  every `misc` release asset they download against this file and fail on a
  mismatch. The Worker `Dockerfile` keeps its own `MEDIA_TOOLS_SHA256`;
  `docker_slimming_contract_test.sh` fails when the two disagree.
- When an asset in `misc` is replaced, update the file in the same change:

  ```bash
  gh api repos/ControlNet/videnoa/releases/tags/misc \
    --jq '.assets[] | "\(.digest | ltrimstr("sha256:"))  \(.name)"'
  ```

  GitHub's `digest` field matched a local `sha256sum` of `models.zip` and a
  full `setup_dev_media_tools.sh` run against `bin_linux64.zip`.
- `setup_dev_media_tools.sh --zip/--url` only accepts the pinned
  `bin_linux64.zip` bytes now (a mirror works, a different build does not).
- An older commit cannot repackage after an asset is replaced, which is the
  point of the pin. Versioned asset names would remove that cost.

## Icons (`scripts/sync_icons.py`)

- `-background none` must come before the SVG input, or ImageMagick renders
  opaque white corners (fixed in the script).
- Do not regenerate the committed icons with ImageMagick 6.9.11 without
  `rsvg-convert`: it falls back to its built-in MSVG renderer, which ignores
  the highlight `clip-path` and the gradients and paints an opaque box behind
  the play button. The corner-pixel check still prints `srgba(0,0,0,0)` on
  that broken render, so look at the image. On a machine with `rsvg-convert`:

  ```bash
  python3 scripts/sync_icons.py --source assets/icon.svg --targets web,desktop
  convert crates/desktop/icons/icon.png -format '%[pixel:p{0,0}]' info:  # srgba(0,0,0,0)
  ```
