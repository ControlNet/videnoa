# videnoa (Video Enhancement Node-Orchestrated Automation)

<div align="center">
  <img src="https://img.shields.io/github/stars/ControlNet/videnoa?style=flat-square">
  <img src="https://img.shields.io/github/forks/ControlNet/videnoa?style=flat-square">
  <a href="https://github.com/ControlNet/videnoa/issues"><img src="https://img.shields.io/github/issues/ControlNet/videnoa?style=flat-square"></a>
  <img src="https://img.shields.io/github/license/ControlNet/videnoa?style=flat-square">
</div>

Node-based AI video enhancement pipeline automation, built in Rust and React.
Videnoa supports super-resolution (Real-ESRGAN / RealCUGAN) and frame interpolation (RIFE) with ONNX Runtime CUDA / TensorRT acceleration.

## Features

- **One workflow engine** for CLI, web server, and batch jobs
- **Super-resolution** (2x/4x) via Real-ESRGAN / RealCUGAN ONNX models
- **Frame interpolation** via RIFE (integer multipliers >= 2)
- **Web GUI** with node editor, presets, job history, and batch submission
- **CLI execution** with workflow parameter injection (`--param key=value`)
- **Jellyfin integration** through built-in workflow nodes
- **TensorRT support** with engine cache and optional IoBinding

## Docker

### Videnoa Worker

Use the prebuilt Docker Hub image on Linux x86-64 with a compatible NVIDIA GPU, driver, and [NVIDIA Container Toolkit](https://docs.nvidia.com/datacenter/cloud-native/container-toolkit/latest/install-guide.html). CUDA and TensorRT are included; no local build or host CUDA installation is needed.

Place your models in `./models`. Persist Worker configuration and data alongside the model files and TensorRT cache:

```bash
mkdir -p ./models ./trt_cache ./data
docker run -d --name videnoa --gpus all -p 3000:3000 \
  -v "$PWD/models:/app/models" \
  -v "$PWD/trt_cache:/app/trt_cache" \
  -v "$PWD/data:/app/data" \
  controlnet/videnoa:latest
```

Open `http://localhost:3000`. The `/app/data` mount persists Worker configuration
at `./data/config.toml` on the host, together with the default `./data/workflows`
directory and other Worker data. Reuse these host directories when recreating or
upgrading the container. TensorRT builds engine caches on first use and reuses
`./trt_cache` on subsequent runs.

`docker stop` (SIGTERM) and Ctrl-C stop the Worker in order: it refuses new
jobs, cancels running ones (reported as `cancelled` with `cancel_reason`
`shutdown`), waits up to 6 seconds for them to stop, and exits within Docker's
default 10-second grace period. A second Ctrl-C exits without waiting. A job
that was still running at exit is marked cancelled on the next start, and the
hidden staged files it left beside its output (`.<name>.XXXXXX.videnoa-*`)
are removed.

If workflows need access to existing host media, additionally mount the media
directory by adding `-v "$HOME/Videos:/media"` before the image name, then use
`/media/...` paths in the Worker. This media mount is separate from `/app/data`.

Setting the `PORT` environment variable updates both the Worker server and the
built-in container healthcheck, whereas changing `server.port` only in
`config.toml` leaves the healthcheck probing port 3000.

To build locally instead, run the following and replace `controlnet/videnoa:latest` above with `videnoa`:

```bash
docker build -t videnoa .
```

### Videnoa Controller

Manage tasks across Videnoa workers; no GPU required. Replace `$HOME/Videos` with your media directory.

```bash
mkdir -p ./controller-data
docker run -d --name videnoa-controller \
  --user "$(id -u):$(id -g)" \
  -p 3001:3001 \
  -v "$PWD/controller-data:/workspace/data" \
  -v "$HOME/Videos:/media" \
  controlnet/videnoa-controller:latest
```

Open `http://localhost:3001`, set an administrator password, and add your Videnoa workers.
State persists in `./controller-data`; use `/media/...` paths for tasks.

View startup, task stages, Worker availability, and retries with `docker logs -f videnoa-controller`.
Logs default to `INFO`; add `-e RUST_LOG=warn,videnoa_controller=debug` to `docker run` for request and recovery diagnostics.

## Configuration

Worker runtime config lives at `data/config.toml` (or `${VIDENOA_DATA_DIR}/config.toml`).
In the standard Docker setup above, this is `/app/data/config.toml` inside the
container and `./data/config.toml` on the host. If you override `--data-dir` or
`VIDENOA_DATA_DIR`, mount the selected directory too. Controller uses its own
`data/controller.toml`; its persistence mount is shown in the Controller example.

```toml
version = 2
locale = "en"

[paths]
models_dir = "models"
trt_cache_dir = "trt_cache"
presets_dir = "presets"
workflows_dir = "workflows"

[server]
port = 3000
host = "0.0.0.0"
allowed_hosts = []

[performance]
profiling_enabled = false
```

While no Worker password is set, the Worker accepts a request only when its
`Host` names an IP address (for example `192.168.1.20:3000`), `localhost` or a
`*.localhost` name, this machine's own host name (its full name, first label, or
`<first label>.local`), or a name listed in `server.allowed_hosts`. Other names
get HTTP 403, including on WebSockets, `/api/health` and first-password setup;
this stops a web page that rebinds its own domain to the Worker's address
(DNS rebinding) from using the open API. If you reach a passwordless Worker
through any other DNS name, for example `http://nas.local:3000` when the
machine's own name is different (always the case inside Docker, where the
container has its own host name), or register it in the Controller by such a
name, add the name without scheme or port:

```toml
[server]
allowed_hosts = ["nas.local", "videnoa.home.arpa"]
```

Matching ignores case and port. Restart the Worker after editing
`config.toml`; changes saved through `PUT /api/config` apply immediately.
Alternatively set a password: with a password, every host
name is accepted as before, because session cookies and Bearer credentials
already stop rebinding.

CLI flags override config values (`--host`, `--port`, `--data-dir`). For the
server port the precedence is `--port`, then the `PORT` environment variable,
then `server.port` from the config. `videnoa run` (CLI) reads the same config
and stores TensorRT engines in `paths.trt_cache_dir`.

Relative paths have fixed anchors, independent of where Videnoa is started from:

- `workflows_dir` (saved workflows) is relative to the data directory.
  Workflows an older release saved in `./data/workflows` are copied over on
  first start when the data directory is elsewhere; the originals stay.
- `models_dir`, `presets_dir` and `trt_cache_dir` are relative to the first of
  the working directory, the executable's directory, and its parent that
  contains `presets_dir` (Docker's `/app`, the repository root, or the release
  folder).
- A relative `model_path` in a workflow is looked up in `models_dir`, also
  without a leading `models/`.

`config.toml` records a `version`. Keys this release does not know (written by
a newer one) are kept when settings are saved.

Only one Worker can use a data directory at a time; a second one started on
the same directory exits with an error and leaves it untouched.

The HTTP server closes an HTTP/1.1 connection whose request head (request line
and headers) does not arrive within 30 seconds, including the next request on an
idle keep-alive connection. Request bodies, uploads, event streams, and
WebSockets are not limited by this timeout.
The server speaks HTTP/1.1 only; cleartext HTTP/2 (h2c) is not accepted.

Outbound HTTPS requests (the HTTP request and download nodes, Jellyfin and model
downloads) prefer the hybrid post-quantum key exchange `X25519MLKEM768` and
verify certificates against the operating system's certificate store, which is
the `ca-certificates` package on Linux and is included in the Docker image. A
certificate must name its host in subjectAltName; a Common Name alone is not
accepted. The Worker's own listener is plain HTTP, so when a reverse proxy
terminates HTTPS in front of it, enable `X25519MLKEM768` on the proxy. Caddy 2.10
or later offers it by default, as does Nginx built against OpenSSL 3.5 or later
unless `ssl_ecdh_curve` replaces the default list.

## Video processing notes

### Colour handling

- Output is always encoded as BT.709 limited range and tagged as such.
- Sources tagged with a colour matrix are decoded with that matrix.
- Untagged sources are decoded as BT.709 at every resolution (since v0.1.8;
  v0.1.7 used BT.601 for frames narrower than 1280 and at most 576 high, and
  earlier versions always used BT.601).
- Wide-gamut primaries (BT.2020, DCI-P3, XYZ) are not converted: such a source
  is processed and tagged as BT.709 without a colour-space conversion, and the
  Worker logs a warning.

### Workflow constraints

- `VideoOutput` has no `fps` port: the output frame rate is the source frame
  rate (multiplied by `FrameInterpolation` when present) and cannot be set.
- `Resize` / `Rescale` are compiled into the encoder's FFmpeg scale filter, so
  they must be the last processing nodes before `VideoOutput`; placing
  `SuperResolution` or `FrameInterpolation` after them is rejected when the
  workflow is validated.
- `Downloader` saves each file under its original name in a directory private
  to the job, so downloads of different jobs or URLs never overwrite each other.
  The directory is deleted when the job ends: process the file within the same
  workflow (for example into `VideoOutput`) rather than relying on its path
  afterwards. Jobs run by the server download into `scratch/` in the data
  directory, so that disk needs room for the largest file; the next start
  removes anything a killed run left there. `videnoa run` uses the system temp
  directory.

## Development setup

### Requirements

- Rust 1.100.0 (pinned in `rust-toolchain.toml`)
- Node.js 24 (the version CI and the Docker build use)
- FFmpeg, ffprobe, mkvmerge and mkvpropedit from the release media tools bundle
  (FFmpeg 8.1), installed into `bin/` by `scripts/setup_dev_media_tools.sh`
  (see step 1); a system FFmpeg is only a fallback
- NVIDIA GPU (required for CUDA or TensorRT acceleration)
- External ONNX Runtime shared library (required), TensorRT shared library (optional, recommended for speed)
- Dependency bundles are available in [misc files](https://github.com/ControlNet/videnoa/releases/tag/misc)

Rustup automatically selects the pinned toolchain in this checkout. To install it explicitly:

```bash
rustup toolchain install 1.100.0 --profile minimal --component clippy --component rustfmt
rustc --version
```

The version output should start with `rustc 1.100.0`.

### 1) Prepare runtime libraries, media tools and models

Download from [misc files](https://github.com/ControlNet/videnoa/releases/tag/misc), then place shared libraries in `lib/` and models in `models/`.

Install the release media tools bundle (FFmpeg 8.1, ffprobe, mkvmerge,
mkvpropedit) into `bin/` (gitignored). MKV outputs require mkvmerge:

```bash
bash scripts/setup_dev_media_tools.sh
```

Run Videnoa from the repository root afterwards: binaries are resolved from
`<cwd>/bin` and next to the executable before `PATH`. Without this step the
system FFmpeg is used; on Ubuntu 22.04 that is FFmpeg 4.4, whose
single-threaded swscale distorts encoder benchmarks and does not match the
FFmpeg 8.1 build shipped in the release archives and the Docker image.

Shared libraries are looked up the same way. When `ORT_DYLIB_PATH` is unset,
Videnoa searches `lib/` next to the executable, `../lib/` beside it, and
`<cwd>/lib/` for ONNX Runtime, then loads the CUDA and TensorRT libraries it
finds in those folders. A `lib/` folder in the working directory is therefore
code that runs inside Videnoa. Start an installed binary from a directory you
trust, or set `ORT_DYLIB_PATH` to the ONNX Runtime library you want; when it is
set, Videnoa skips this search.

### 2) Build

```bash
cargo build --release --workspace
```

### 3) Run

#### 3.1) Start web server:

> First TensorRT run may take several minutes to build engine cache. Later runs are much faster.

```bash
./target/release/videnoa --host 0.0.0.0 --port 3000
```

#### 3.2) Run a workflow from CLI without GUI:

```bash
./target/release/videnoa run presets/anime-2x-upscale.json --input input.mkv --output output.mkv
./target/release/videnoa run <your_workflow.json> --param <key1>=<value1> --param <key2>=<value2> ...
```

#### 3.3) Run desktop app:

```bash
./target/release/videnoa-desktop
```

### Optional access password

Configure an optional password in WebUI Settings. Controller workers support saved
access passwords. See [password access and recovery](docs/password-access.md) for
API authentication, session settings, public WebSocket behavior, and local recovery.

## Iroh worker connectivity

See [Iroh setup and authentication](docs/iroh.md) for Endpoint ID registration,
persistent identities, password behavior, and verification commands.
