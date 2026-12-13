# v0.1.12 final release notes

## Published result

- Release: https://github.com/ControlNet/videnoa/releases/tag/v0.1.12
  (published 2026-12-13T15:21:49Z). The auto-generated body was replaced with
  `release-v0.1.12-body.md`.
- Candidate run on `release/0.1.12`:
  - `49113676994` at `17ffb98`: all 15/15 jobs passed on the first attempt
    (27m35s).
- Release Workflow run `49116539896` at `4c47895`:
  - Attempt 1: `Version Gate`, all 15 `Quality Gate` jobs, all 4 archive
    packaging jobs, tag `v0.1.12` creation, and `Publish Docker images`
    succeeded. `Publish GitHub Release` hit a transient GitHub upload timeout
    (`Upload body timed out due to inactivity`) while uploading
    `videnoa-win64-0.1.12.7z.001`, leaving an unpublished draft release.
  - Attempt 2 (`gh run rerun --failed`, 3m41s): `Publish GitHub Release`
    re-uploaded all 5 assets cleanly and finalized the release, and
    `Verify Release Outcome` passed (all 23 active jobs succeeded;
    "Release Skipped Summary" is skipped by design).
- Tag `v0.1.12` and `origin/master` both resolve to
  `4c478954f787db1cd844a41a003f1d9c8b7856b8`.

## Published assets

- `videnoa-linux64-0.1.12.7z.001` — 2,097,152,000 bytes
- `videnoa-linux64-0.1.12.7z.002` — 280,691,897 bytes
- `videnoa-win64-0.1.12.7z.001` — 1,733,981,743 bytes
- `videnoa-controller-v0.1.12-linux-x86_64.tar.gz` — 13,894,988 bytes
- `videnoa-controller-v0.1.12-windows-x86_64.zip` — 11,465,449 bytes

`docker buildx imagetools inspect` shows the same digest for the version tag
and `latest`:

- `controlnet/videnoa:0.1.12` and `:latest`: `sha256:55a6b8bade34737d70e1df136a905ce8ea87cab9b201343535becd06a01ffd29`
- `controlnet/videnoa-controller:0.1.12` and `:latest`: `sha256:30ff8f07ffda3833234bb47e9fd51a9af5bf7e1fa6fb23bebeae3978f3648c91`

## GitFlow completion

- `release/0.1.12` was merged into `master` (`--no-ff`) only after candidate
  CI passed; published `master` was merged back into `dev` (`--no-ff`); the
  `release/0.1.12` branch was deleted locally and on `origin`.
- No GitHub issues were tied to this release.

## Known unverified manual areas and intentional holds

- Desktop interactive window/tray smoke test after `tauri 2.13.1` (`wry 0.58.2`)
  was not manually run on a desktop session (CI build and unit tests passed).
- Physical-Windows-only edge paths listed in `agy-review-verified-2026-12-11.md`
  rely on `windows-latest` CI coverage.
- Intentional holds preserved: ONNX Runtime `1.23.2` + TensorRT `10.9`
  (`ort-1.32-trt-10.16-benchmark-2026-11-16.md`), desktop data-dir layout,
  nested workflow live file reads, Worker Docker root user, and cross-OS
  Windows/Linux Controller data-root migration documented as unsupported.
