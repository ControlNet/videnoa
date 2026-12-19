#!/usr/bin/env bash
set -euo pipefail

DEFAULT_REPO="ControlNet/videnoa"
DEFAULT_RELEASE_TAG="misc"

REPO="$DEFAULT_REPO"
RELEASE_TAG="$DEFAULT_RELEASE_TAG"
PLATFORM="auto"
OUTPUT_DIR="$PWD"
WORK_DIR=""
SOURCE_DIR=""
KEEP_WORK_DIR="false"
FORCE_OVERWRITE="false"
WORK_DIR_EPHEMERAL="false"

usage() {
  cat <<'EOF'
Package Videnoa distribution folder.

This script will:
1) clone ControlNet/videnoa
2) run cargo build --release --locked -p videnoa-app -p videnoa-desktop
3) download platform assets from GitHub release (lib/bin/models) and
   check them against scripts/misc_assets.sha256
4) assemble a distribution folder named "videnoa"

Usage:
  scripts/package_dist.sh [options]

Options:
  --repo <owner/name>       GitHub repository (default: ControlNet/videnoa)
  --release-tag <tag>       Release tag for large assets (default: misc)
  --platform <auto|linux64|win64>
                            Asset platform selector (default: auto)
  --output-dir <path>       Parent directory for output folder "videnoa" (default: current directory)
  --work-dir <path>         Working directory (default: temporary directory)
  --source-dir <path>       Use a local source checkout instead of cloning from GitHub
  --keep-work-dir           Keep work directory after completion
  --force                   Remove existing output "videnoa" folder if present
  -h, --help                Show this help message

Examples:
  scripts/package_dist.sh
  scripts/package_dist.sh --output-dir ./dist --force
  scripts/package_dist.sh --platform linux64 --release-tag misc
  scripts/package_dist.sh --source-dir /path/to/local/videnoa --force
EOF
}

log() {
  printf '[package_dist] %s\n' "$*"
}

warn() {
  printf '[package_dist][warn] %s\n' "$*" >&2
}

die() {
  printf '[package_dist][error] %s\n' "$*" >&2
  exit 1
}

require_cmd() {
  local cmd="$1"
  if ! command -v "$cmd" >/dev/null 2>&1; then
    die "required command not found: $cmd"
  fi
}

build_frontend_assets() {
  local repo_root="$1"
  local web_dir="$repo_root/web"

  [[ -d "$web_dir" ]] || die "missing frontend directory: $web_dir"

  local install_cmd
  if [[ -f "$web_dir/package-lock.json" ]]; then
    install_cmd="ci"
  else
    install_cmd="install"
  fi

  log "installing frontend dependencies (npm ${install_cmd} --no-fund)"
  (
    cd "$web_dir"
    npm "$install_cmd" --no-fund
  )

  log "building frontend assets (npm run build)"
  (
    cd "$web_dir"
    npm run build
  )

  [[ -d "$web_dir/dist" ]] || die "frontend build did not produce dist directory: $web_dir/dist"
}

download_release_asset() {
  local asset_name="$1"
  local output_file="$2"
  local expected_sha256="$3"
  local max_attempts=4
  local attempt
  local actual_sha256
  local release_url
  release_url="https://github.com/${REPO}/releases/download/${RELEASE_TAG}/${asset_name}"

  [[ "$expected_sha256" =~ ^[0-9a-f]{64}$ ]] \
    || die "no pinned SHA-256 for asset: ${asset_name}"

  log "downloading asset: ${asset_name}"
  # A reused --work-dir may hold an older copy; resume only within this download.
  rm -f "$output_file"
  for ((attempt = 1; attempt <= max_attempts; attempt++)); do
    if wget -q --continue --tries=8 --retry-connrefused \
      --retry-on-http-error=429,500,502,503,504 --waitretry=3 \
      --timeout=120 --read-timeout=120 -O "$output_file" "$release_url"; then
      [[ -s "$output_file" ]] \
        || die "downloaded asset is empty: ${asset_name}"
      actual_sha256="$(sha256sum "$output_file" | cut -d ' ' -f 1)"
      if [[ "$actual_sha256" == "$expected_sha256" ]]; then
        return
      fi
      warn "checksum mismatch for ${asset_name}: expected ${expected_sha256}, got ${actual_sha256}"
      rm -f "$output_file"
    fi

    if ((attempt < max_attempts)); then
      warn "download attempt ${attempt}/${max_attempts} failed for ${asset_name}; retrying"
      sleep "$((attempt * 2))"
    fi
  done

  die "failed to download asset '${asset_name}' from ${release_url} after ${max_attempts} attempts"
}

pinned_sha256() {
  awk -v name="$1" '$2 == name { print $1 }' "$MISC_DIGESTS"
}

validate_source_tree() {
  local repo_root="$1"
  local required=(
    "Cargo.toml"
    "crates/app/Cargo.toml"
    "web/package.json"
    "web/src/lib/utils.ts"
    "web/src/lib/runtime-desktop.ts"
    "web/src/lib/presentation-error.ts"
    "web/src/lib/presentation-format.ts"
  )

  local missing=()
  local path
  for path in "${required[@]}"; do
    if [[ ! -f "$repo_root/$path" ]]; then
      missing+=("$path")
    fi
  done

  if [[ ${#missing[@]} -gt 0 ]]; then
    printf '[package_dist][error] source tree is missing required files:\n' >&2
    printf '  - %s\n' "${missing[@]}" >&2
    printf '[package_dist][error] this usually means the selected ref is missing recently added frontend files (or they were ignored and never committed).\n' >&2
    printf '[package_dist][error] fix by packaging from a local source checkout with --source-dir, or commit/push missing files first.\n' >&2
    exit 1
  fi
}

detect_platform() {
  local uname_s
  uname_s="$(uname -s)"
  case "$uname_s" in
    Linux*)
      printf 'linux64\n'
      ;;
    MINGW*|MSYS*|CYGWIN*)
      printf 'win64\n'
      ;;
    *)
      die "unsupported host platform '$uname_s'. Use --platform explicitly (linux64 or win64)."
      ;;
  esac
}

cleanup() {
  if [[ -z "${WORK_DIR:-}" ]]; then
    return
  fi

  if [[ "$WORK_DIR_EPHEMERAL" != "true" ]]; then
    if [[ "$KEEP_WORK_DIR" == "true" ]]; then
      log "keeping user-provided work directory: $WORK_DIR"
    fi
    return
  fi

  if [[ "$KEEP_WORK_DIR" == "true" ]]; then
    log "keeping work directory: $WORK_DIR"
    return
  fi

  if [[ -d "$WORK_DIR" ]]; then
    rm -rf "$WORK_DIR"
  fi
}

extract_zip_into_dir() {
  local zip_file="$1"
  local expected_root="$2"
  local dest_dir="$3"

  local temp_extract
  temp_extract="$(mktemp -d -t videnoa-unzip-XXXXXX)"

  unzip -q "$zip_file" -d "$temp_extract" || {
    rm -rf "$temp_extract"
    die "failed to extract archive: $zip_file"
  }
  mkdir -p "$dest_dir"

  if [[ -d "$temp_extract/$expected_root" ]]; then
    cp -a "$temp_extract/$expected_root"/. "$dest_dir"/
    rm -rf "$temp_extract"
    return
  fi

  shopt -s nullglob dotglob
  local entries=("$temp_extract"/*)
  shopt -u nullglob dotglob

  if [[ ${#entries[@]} -eq 1 && -d "${entries[0]}" ]]; then
    cp -a "${entries[0]}"/. "$dest_dir"/
  else
    cp -a "$temp_extract"/. "$dest_dir"/
  fi

  rm -rf "$temp_extract"
}

validate_bundle_layout() {
  local bundle_dir="$1"
  local binary_name="$2"
  local desktop_binary_name="$3"
  local expected=("$binary_name" "$desktop_binary_name" "lib" "bin" "models" "presets" "README.md" "LICENSE")

  local ok="true"

  for name in "${expected[@]}"; do
    if [[ ! -e "$bundle_dir/$name" ]]; then
      warn "missing required entry: $name"
      ok="false"
    fi
  done

  shopt -s nullglob
  local entries=("$bundle_dir"/*)
  shopt -u nullglob

  for path in "${entries[@]}"; do
    local base
    base="$(basename "$path")"
    local found="false"
    for name in "${expected[@]}"; do
      if [[ "$base" == "$name" ]]; then
        found="true"
        break
      fi
    done

    if [[ "$found" == "false" ]]; then
      warn "unexpected extra entry: $base"
      ok="false"
    fi
  done

  if [[ ! -d "$bundle_dir/lib" || ! -d "$bundle_dir/bin" || ! -d "$bundle_dir/models" || ! -d "$bundle_dir/presets" ]]; then
    warn "one or more required directories are invalid"
    ok="false"
  fi

  if [[ "$ok" != "true" ]]; then
    die "bundle layout validation failed"
  fi
}

validate_linux_runtime_libs() {
  local lib_dir="$1"
  local required=(
    "libcudnn.so.9"
    "libcudnn_adv.so.9"
    "libcudnn_cnn.so.9"
    "libcudnn_engines_precompiled.so.9"
    "libcudnn_engines_runtime_compiled.so.9"
    "libcudnn_graph.so.9"
    "libcudnn_heuristic.so.9"
    "libcudnn_ops.so.9"
  )

  local missing=()
  local name
  for name in "${required[@]}"; do
    if [[ ! -f "$lib_dir/$name" ]]; then
      missing+=("$name")
    fi
  done

  if [[ ${#missing[@]} -gt 0 ]]; then
    printf '[package_dist][error] Linux runtime bundle is missing required cuDNN libraries:\n' >&2
    printf '  - %s\n' "${missing[@]}" >&2
    die "Linux runtime library validation failed"
  fi
}

resolve_path_for_containment() {
  local input="$1"
  local abs_path
  if [[ "$input" == /* ]]; then
    abs_path="$input"
  else
    abs_path="$PWD/$input"
  fi

  while [[ "$abs_path" != "/" && "$abs_path" == */ ]]; do
    abs_path="${abs_path%/}"
  done

  local probe="$abs_path"
  local -a suffix_parts=()
  while [[ ! -d "$probe" && "$probe" != "/" ]]; do
    local base="${probe##*/}"
    local parent="${probe%/*}"
    [[ -n "$parent" ]] || parent="/"
    suffix_parts=("$base" "${suffix_parts[@]}")
    probe="$parent"
  done

  local resolved
  resolved="$(cd -P "$probe" && pwd -P)"

  # Components are resolved one by one: once mkdir -p creates a missing
  # component, a later "<symlink>/.." follows the symlink, so any existing
  # directory must be resolved physically rather than textually.
  local part
  for part in "${suffix_parts[@]+"${suffix_parts[@]}"}"; do
    if [[ -n "$part" && "$part" != "." && -d "$resolved/$part" ]]; then
      resolved="$(cd -P "$resolved/$part" && pwd -P)"
      continue
    fi
    case "$part" in
      ""|".")
        ;;
      "..")
        if [[ "$resolved" != "/" ]]; then
          resolved="${resolved%/*}"
          [[ -n "$resolved" ]] || resolved="/"
        fi
        ;;
      *)
        if [[ "$resolved" == "/" ]]; then
          resolved="/$part"
        else
          resolved="$resolved/$part"
        fi
        ;;
    esac
  done

  printf '%s\n' "$resolved"
}

assert_work_dir_outside_source_dir() {
  local work_dir="$1"
  local resolved_source="$2"
  local resolved_work
  resolved_work="$(resolve_path_for_containment "$work_dir")"

  if [[ "$resolved_source" == "/" || "$resolved_work" == "$resolved_source" || "$resolved_work" == "$resolved_source/"* ]]; then
    die "--work-dir must not resolve inside --source-dir: $work_dir (resolved: $resolved_work, source: $resolved_source)"
  fi
}

# rm -rf of a path that is, or contains, a checkout (--source-dir or the one
# holding this script) would delete it.
assert_deletion_spares_source_dir() {
  local target="$1"
  local resolved_source="$2"
  local resolved_target
  resolved_target="$(resolve_path_for_containment "$target")"

  if [[ "$resolved_target" == "/" || "$resolved_target" == "$resolved_source" || "$resolved_source" == "$resolved_target/"* ]]; then
    die "refusing to delete $target: it is or contains the checkout $resolved_source (resolved: $resolved_target)"
  fi
}

# Prints the executable Cargo built for a bin target, read from
# --message-format=json output; this honors CARGO_TARGET_DIR and build.target.
cargo_bin_path() {
  local build_messages="$1"
  local bin_name="$2"
  local bin_path
  bin_path="$(node -e '
    const [file, name] = process.argv.slice(1);
    const paths = require("fs").readFileSync(file, "utf8").split("\n")
      .filter((line) => line.startsWith("{"))
      .map((line) => JSON.parse(line))
      .filter((m) => m.reason === "compiler-artifact" && m.executable && m.target.name === name && m.target.kind.includes("bin"))
      .map((m) => m.executable);
    if (paths.length === 1) console.log(paths[0]);
  ' "$build_messages" "$bin_name")"
  [[ -n "$bin_path" ]] || die "cargo build reported no single executable for bin target: $bin_name"
  printf '%s\n' "$bin_path"
}

while [[ $# -gt 0 ]]; do
  case "$1" in
    --repo)
      [[ $# -ge 2 ]] || die "missing value for --repo"
      REPO="$2"
      shift 2
      ;;
    --release-tag)
      [[ $# -ge 2 ]] || die "missing value for --release-tag"
      RELEASE_TAG="$2"
      shift 2
      ;;
    --platform)
      [[ $# -ge 2 ]] || die "missing value for --platform"
      PLATFORM="$2"
      shift 2
      ;;
    --output-dir)
      [[ $# -ge 2 ]] || die "missing value for --output-dir"
      OUTPUT_DIR="$2"
      shift 2
      ;;
    --work-dir)
      [[ $# -ge 2 ]] || die "missing value for --work-dir"
      WORK_DIR="$2"
      WORK_DIR_EPHEMERAL="false"
      shift 2
      ;;
    --source-dir)
      [[ $# -ge 2 ]] || die "missing value for --source-dir"
      SOURCE_DIR="$2"
      shift 2
      ;;
    --keep-work-dir)
      KEEP_WORK_DIR="true"
      shift
      ;;
    --force)
      FORCE_OVERWRITE="true"
      shift
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    *)
      die "unknown argument: $1"
      ;;
  esac
done

trap cleanup EXIT

require_cmd git
require_cmd cargo
require_cmd npm
require_cmd wget
require_cmd unzip
require_cmd mktemp
require_cmd sha256sum
require_cmd tar

readonly SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd -P)"
readonly SCRIPT_REPO_DIR="$(cd -P "$SCRIPT_DIR/.." && pwd -P)"
readonly MISC_DIGESTS="$SCRIPT_DIR/misc_assets.sha256"
[[ -f "$MISC_DIGESTS" ]] || die "missing pinned asset digests: $MISC_DIGESTS"

if [[ "$PLATFORM" == "auto" ]]; then
  PLATFORM="$(detect_platform)"
fi

case "$PLATFORM" in
  linux64)
    BIN_ASSET="bin_linux64.zip"
    LIB_PART_1="lib_linux64.zip.001"
    LIB_PART_2="lib_linux64.zip.002"
    CUDNN_ASSET="cudnn_linux64_9.14.zip"
    DIST_BINARY_NAME="videnoa"
    DIST_DESKTOP_BINARY_NAME="videnoa-desktop"
    ;;
  win64)
    BIN_ASSET="bin_win64.zip"
    LIB_PART_1="lib_win64.zip.001"
    LIB_PART_2="lib_win64.zip.002"
    CUDNN_ASSET=""
    DIST_BINARY_NAME="videnoa.exe"
    DIST_DESKTOP_BINARY_NAME="videnoa-desktop.exe"
    ;;
  *)
    die "unsupported platform: $PLATFORM"
    ;;
esac

local_source=""
if [[ -n "$SOURCE_DIR" ]]; then
  [[ -d "$SOURCE_DIR" ]] || die "--source-dir is not a directory: $SOURCE_DIR"
  local_source="$(cd -P "$SOURCE_DIR" && pwd -P)"
  [[ -d "$local_source" ]] || die "--source-dir is not a directory: $SOURCE_DIR"
  [[ -f "$local_source/Cargo.toml" ]] || die "--source-dir does not look like videnoa repository root: $SOURCE_DIR"

  if [[ -n "$WORK_DIR" ]]; then
    assert_work_dir_outside_source_dir "$WORK_DIR" "$local_source"
  fi
fi

BUNDLE_DIR="$OUTPUT_DIR/videnoa"
for protected_checkout in "$SCRIPT_REPO_DIR" ${local_source:+"$local_source"}; do
  assert_deletion_spares_source_dir "$BUNDLE_DIR" "$protected_checkout"
  if [[ -n "$WORK_DIR" ]]; then
    assert_deletion_spares_source_dir "$WORK_DIR/repo" "$protected_checkout"
  fi
done

mkdir -p "$OUTPUT_DIR"

if [[ -z "$WORK_DIR" ]]; then
  WORK_DIR="$(mktemp -d -t videnoa-pack-XXXXXX)"
  WORK_DIR_EPHEMERAL="true"
else
  mkdir -p "$WORK_DIR"
fi

CLONE_DIR="$WORK_DIR/repo"
DOWNLOAD_DIR="$WORK_DIR/download"

if [[ -e "$BUNDLE_DIR" ]]; then
  if [[ "$FORCE_OVERWRITE" == "true" ]]; then
    warn "removing existing bundle directory: $BUNDLE_DIR"
    rm -rf "$BUNDLE_DIR"
  else
    die "output already exists: $BUNDLE_DIR (use --force to overwrite)"
  fi
fi

mkdir -p "$DOWNLOAD_DIR"
rm -rf "$CLONE_DIR"

if [[ -n "$local_source" ]]; then
  log "copying source tree from local checkout: $local_source"
  mkdir -p "$CLONE_DIR"
  tar -C "$local_source" \
    --exclude='./target' \
    --exclude='./data' \
    --exclude='./lib' \
    --exclude='./models' \
    --exclude='./trt_cache' \
    --exclude='./ort-dist' \
    --exclude='./bin' \
    --exclude='*/node_modules' \
    --exclude='./node_modules' \
    --exclude='*/dist' \
    --exclude='./dist' \
    -cf - . | tar -C "$CLONE_DIR" -xf -
else
  log "cloning repository: https://github.com/${REPO}.git"
  git clone --depth 1 "https://github.com/${REPO}.git" "$CLONE_DIR"
fi

validate_source_tree "$CLONE_DIR"

build_frontend_assets "$CLONE_DIR"

log "building release Worker and desktop binaries"
CARGO_BUILD_MESSAGES="$WORK_DIR/cargo-build.jsonl"
(
  cd "$CLONE_DIR"
  # web/dist was just built above; embed it instead of letting build.rs rebuild it.
  VIDENOA_WEB_PREBUILT=1 cargo build --release --locked -p videnoa-app -p videnoa-desktop --message-format=json-render-diagnostics >"$CARGO_BUILD_MESSAGES"
)
VIDENOA_BIN_SRC="$(cargo_bin_path "$CARGO_BUILD_MESSAGES" videnoa)"
VIDENOA_DESKTOP_BIN_SRC="$(cargo_bin_path "$CARGO_BUILD_MESSAGES" videnoa-desktop)"

log "downloading release assets from tag '$RELEASE_TAG'"
for asset in "$BIN_ASSET" "$LIB_PART_1" "$LIB_PART_2" "models.zip" $CUDNN_ASSET; do
  asset_sha256="$(pinned_sha256 "$asset")"
  download_release_asset "$asset" "$DOWNLOAD_DIR/$asset" "$asset_sha256"
done

log "merging split lib archive"
MERGED_LIB_ZIP="$DOWNLOAD_DIR/lib_${PLATFORM}.zip"
cat "$DOWNLOAD_DIR/$LIB_PART_1" "$DOWNLOAD_DIR/$LIB_PART_2" > "$MERGED_LIB_ZIP"

log "assembling bundle directory: $BUNDLE_DIR"
mkdir -p "$BUNDLE_DIR"

if [[ ! -f "$VIDENOA_BIN_SRC" ]]; then
  die "missing build output: $VIDENOA_BIN_SRC"
fi
if [[ ! -f "$VIDENOA_DESKTOP_BIN_SRC" ]]; then
  die "missing build output: $VIDENOA_DESKTOP_BIN_SRC"
fi

cp "$VIDENOA_BIN_SRC" "$BUNDLE_DIR/$DIST_BINARY_NAME"
cp "$VIDENOA_DESKTOP_BIN_SRC" "$BUNDLE_DIR/$DIST_DESKTOP_BINARY_NAME"

if [[ "$PLATFORM" == "linux64" ]]; then
  chmod +x "$BUNDLE_DIR/$DIST_BINARY_NAME" "$BUNDLE_DIR/$DIST_DESKTOP_BINARY_NAME"
fi

extract_zip_into_dir "$MERGED_LIB_ZIP" "lib" "$BUNDLE_DIR/lib"
if [[ -n "$CUDNN_ASSET" ]]; then
  extract_zip_into_dir "$DOWNLOAD_DIR/$CUDNN_ASSET" "lib" "$BUNDLE_DIR/lib"
fi
extract_zip_into_dir "$DOWNLOAD_DIR/$BIN_ASSET" "bin" "$BUNDLE_DIR/bin"
extract_zip_into_dir "$DOWNLOAD_DIR/models.zip" "models" "$BUNDLE_DIR/models"

cp -a "$CLONE_DIR/presets" "$BUNDLE_DIR/presets"
cp "$CLONE_DIR/README.md" "$BUNDLE_DIR/README.md"
cp "$CLONE_DIR/LICENSE" "$BUNDLE_DIR/LICENSE"

validate_bundle_layout "$BUNDLE_DIR" "$DIST_BINARY_NAME" "$DIST_DESKTOP_BINARY_NAME"
if [[ "$PLATFORM" == "linux64" ]]; then
  validate_linux_runtime_libs "$BUNDLE_DIR/lib"
fi

log "bundle created successfully: $BUNDLE_DIR"
