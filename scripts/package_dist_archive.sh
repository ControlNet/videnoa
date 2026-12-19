#!/usr/bin/env bash
set -euo pipefail

usage() {
  cat <<'EOF'
Create or verify the existing Videnoa distribution archive.

Usage:
  scripts/package_dist_archive.sh create <dist-root> <archive-path> [volume-size] [compression-level]
  scripts/package_dist_archive.sh verify <archive-path>

Compression defaults to 5 for releases; use 0 for an uncompressed smoke archive.
EOF
}

die() {
  printf '[package-dist-archive][error] %s\n' "$*" >&2
  exit 1
}

require_7z() {
  command -v 7z >/dev/null 2>&1 || die "7z is required"
}

create_archive() {
  [[ $# -ge 2 && $# -le 4 ]] || die "create requires <dist-root> <archive-path> [volume-size] [compression-level]"
  local dist_root="$1"
  local archive_path="$2"
  local volume_size="${3:-2000m}"
  local compression_level="${4:-5}"
  [[ "$compression_level" =~ ^[0-9]$ ]] || die "compression level must be an integer from 0 to 9"
  local compression_args=("-mx=${compression_level}")
  if [[ "$compression_level" != "0" ]]; then
    # p7zip 16.02 re-enables LZMA when dictionary options accompany -mx=0.
    compression_args+=(-md=16m -mmt=1)
  fi
  local bundle_dir="$dist_root/videnoa"
  local archive_dir
  local bundle_kb
  local available_kb
  local required_kb
  local disk_report

  [[ -d "$bundle_dir" ]] || die "Expected bundle directory not found: $bundle_dir"
  [[ "$archive_path" = /* ]] || archive_path="$(pwd -P)/$archive_path"
  archive_dir="$(dirname "$archive_path")"
  [[ -d "$archive_dir" ]] || die "Archive output directory not found: $archive_dir"

  bundle_kb="$(du -sk "$bundle_dir" | cut -f1)"
  disk_report="$(df -Pk "$archive_dir")"
  available_kb="$(awk 'END {print $4}' <<<"$disk_report")"
  required_kb=$((bundle_kb + 65536))
  if ((available_kb < required_kb)); then
    die "Insufficient archive disk space: need ${required_kb} KiB, available ${available_kb} KiB in $archive_dir"
  fi
  printf '[package-dist-archive] bundle=%s KiB required=%s KiB available=%s KiB\n' "$bundle_kb" "$required_kb" "$available_kb"

  # Build and test in a staging directory beside the archive, then replace only
  # the previous archive and its numbered volumes. A failed build keeps the old
  # archive, and sidecars such as <archive>.asc are never touched.
  ARCHIVE_STAGING_DIR="$(mktemp -d "$archive_dir/.package-dist-archive-XXXXXX")"
  trap 'rm -rf "$ARCHIVE_STAGING_DIR"' EXIT
  local archive_name
  archive_name="$(basename "$archive_path")"
  local staged_archive="$ARCHIVE_STAGING_DIR/$archive_name"
  (
    cd "$dist_root"
    7z a -t7z "${compression_args[@]}" "-v${volume_size}" "$staged_archive" videnoa
  )
  local staged_input="$staged_archive.001"
  [[ -f "$staged_input" ]] || staged_input="$staged_archive"
  [[ -f "$staged_input" ]] || die "Missing archive output: $archive_path(.001)"
  7z t "$staged_input" >/dev/null

  local old_file
  for old_file in "$archive_path" "$archive_path".*; do
    if [[ "$old_file" == "$archive_path" || "${old_file#"$archive_path".}" =~ ^[0-9]{3,}$ ]]; then
      rm -f -- "$old_file"
    fi
  done
  mv -- "$ARCHIVE_STAGING_DIR"/* "$archive_dir"/
}

# Every member must sit under the single videnoa/ root (Windows 7-Zip prints
# backslashes and CRLF line ends); members follow the 10-dash separator in
# `7z l -slt` output.
validate_archive_layout() {
  awk '
    { sub(/\r$/, "") }
    $0 == "----------" { members = 1; next }
    members && sub(/^Path = /, "") {
      if ($0 != "videnoa" && $0 !~ /^videnoa[\/\\]/) { printf "unexpected archive member outside videnoa/: %s\n", $0 > "/dev/stderr"; bad = 1 }
      if ($0 ~ /^videnoa[\/\\]./) inside = 1
    }
    END { exit (bad || !inside) }
  '
}

verify_archive() {
  [[ $# -eq 1 ]] || die "verify requires <archive-path>"
  local archive_base="$1"
  local archive_input="$archive_base.001"

  if [[ ! -f "$archive_input" ]]; then
    if [[ -f "$archive_base" ]]; then
      archive_input="$archive_base"
    else
      die "Missing archive output: $archive_base(.001)"
    fi
  fi

  7z t "$archive_input" >/dev/null
  local listing
  listing="$(7z l -slt "$archive_input")"
  validate_archive_layout <<<"$listing" \
    || die "Archive root layout validation failed: every member must be under a single videnoa/ root"
}

main() {
  [[ $# -ge 1 ]] || {
    usage >&2
    exit 1
  }
  require_7z

  local command="$1"
  shift
  case "$command" in
    create)
      create_archive "$@"
      ;;
    verify)
      verify_archive "$@"
      ;;
    -h|--help)
      usage
      ;;
    *)
      die "unknown command: $command"
      ;;
  esac
}

main "$@"
