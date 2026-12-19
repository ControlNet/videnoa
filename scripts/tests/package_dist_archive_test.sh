#!/usr/bin/env bash
set -euo pipefail

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd -P)"
archive_helper="$repo_root/scripts/package_dist_archive.sh"
test_root="$(mktemp -d -t videnoa-archive-test-XXXXXX)"
trap 'rm -rf "$test_root"' EXIT

fail() {
  printf '[package-dist-archive-test][error] %s\n' "$*" >&2
  exit 1
}

require_file() {
  [[ -f "$1" ]] || fail "missing expected file: $1"
}

command -v 7z >/dev/null 2>&1 || fail "7z is required"
[[ -x "$archive_helper" ]] || fail "archive helper is missing or not executable: $archive_helper"

mkdir -p "$test_root/dist/videnoa/nested" "$test_root/out"
printf 'archive fixture\n' > "$test_root/dist/videnoa/nested/payload.txt"

split_archive="$test_root/out/videnoa-linux64-smoke.7z"
"$archive_helper" create "$test_root/dist" "$split_archive" 1k
require_file "$split_archive.001"
"$archive_helper" verify "$split_archive"

# Synthetic payload exercises actual multi-volume storage and integrity checks.
dd if=/dev/urandom of="$test_root/dist/videnoa/nested/split-payload.bin" bs=1024 count=8 status=none
stored_archive="$test_root/out/videnoa-stored.7z"
"$archive_helper" create "$test_root/dist" "$stored_archive" 1k 0
require_file "$stored_archive.002"
stored_listing="$(7z l -slt "$stored_archive.001")"
[[ "$stored_listing" == *"Method = Copy"* ]] || fail "smoke archive unexpectedly enabled compression"
"$archive_helper" verify "$stored_archive"
7z x "-o$test_root/extracted" "$stored_archive.001" >/dev/null
cmp "$test_root/dist/videnoa/nested/split-payload.bin" "$test_root/extracted/videnoa/nested/split-payload.bin"
mv "$stored_archive.002" "$test_root/missing-volume"
if "$archive_helper" verify "$stored_archive" >"$test_root/incomplete.stdout" 2>&1; then
  fail "incomplete split archive verification unexpectedly succeeded"
fi
mv "$test_root/missing-volume" "$stored_archive.002"
if "$archive_helper" create "$test_root/dist" "$test_root/out/invalid.7z" 1k invalid >"$test_root/invalid.stdout" 2>&1; then
  fail "invalid compression level unexpectedly succeeded"
fi

# Only the archive and its numbered volumes are replaced; sidecars survive and
# a stale volume from an earlier, larger archive is removed.
sidecar_archive="$test_root/out/videnoa-sidecar.7z"
printf 'signature\n' > "$sidecar_archive.asc"
printf 'backup\n' > "$sidecar_archive.backup"
printf 'stale volume\n' > "$sidecar_archive.999"
printf 'old single archive\n' > "$sidecar_archive"
"$archive_helper" create "$test_root/dist" "$sidecar_archive" 1k 0
require_file "$sidecar_archive.001"
grep -Fxq 'signature' "$sidecar_archive.asc" || fail "archive creation deleted the .asc sidecar"
grep -Fxq 'backup' "$sidecar_archive.backup" || fail "archive creation deleted the .backup sidecar"
[[ ! -e "$sidecar_archive.999" ]] || fail "archive creation kept a stale numbered volume"
[[ ! -e "$sidecar_archive" ]] || fail "archive creation kept the previous unsplit archive"
"$archive_helper" verify "$sidecar_archive"

# The layout check rejects members outside a single videnoa/ root.
mkdir -p "$test_root/layout/backup/videnoa" "$test_root/layout/videnoa" "$test_root/layout/videnoa-old"
printf 'x\n' > "$test_root/layout/backup/videnoa/file.txt"
printf 'x\n' > "$test_root/layout/videnoa/file.txt"
printf 'x\n' > "$test_root/layout/extra.txt"
printf 'x\n' > "$test_root/layout/videnoa-old/file.txt"
for bad_layout in "backup" "videnoa extra.txt" "videnoa videnoa-old"; do
  bad_archive="$test_root/out/bad-layout-${bad_layout// /-}.7z"
  # shellcheck disable=SC2086 # each case lists several top-level members
  (cd "$test_root/layout" && 7z a -t7z "$bad_archive" $bad_layout >/dev/null)
  if "$archive_helper" verify "$bad_archive" >"$test_root/bad-layout.stdout" 2>"$test_root/bad-layout.stderr"; then
    fail "archive with top-level members '$bad_layout' passed layout verification"
  fi
  grep -Fq 'Archive root layout validation failed' "$test_root/bad-layout.stderr" ||
    fail "layout failure for '$bad_layout' was not explicit"
done

# Windows 7-Zip lists members with backslashes.
mkdir -p "$test_root/listing-bin"
cat > "$test_root/listing-bin/7z" <<'EOF'
#!/usr/bin/env bash
[[ "$1" == "l" ]] || exit 0
{
  printf '%s\n' 'Path = videnoa-windows.7z.001' '--' 'Path = videnoa-windows.7z' '----------'
  printf 'Path = %s\n' $PACKAGE_ARCHIVE_MEMBERS
} | if [[ -n "${PACKAGE_ARCHIVE_CRLF:-}" ]]; then sed 's/$/\r/'; else cat; fi
EOF
chmod +x "$test_root/listing-bin/7z"
touch "$test_root/out/videnoa-windows.7z.001"
PACKAGE_ARCHIVE_MEMBERS='videnoa videnoa\videnoa.exe videnoa\lib\a.dll' PATH="$test_root/listing-bin:$PATH" \
  "$archive_helper" verify "$test_root/out/videnoa-windows.7z" ||
  fail "Windows backslash member paths under videnoa\\ were rejected"
if PACKAGE_ARCHIVE_MEMBERS='videnoa videnoa\videnoa.exe backup\videnoa\a.dll' PATH="$test_root/listing-bin:$PATH" \
  "$archive_helper" verify "$test_root/out/videnoa-windows.7z" 2>/dev/null; then
  fail "Windows backslash member outside videnoa\\ was accepted"
fi
# Native 7z.exe output may end lines with CRLF.
PACKAGE_ARCHIVE_CRLF=1 PACKAGE_ARCHIVE_MEMBERS='videnoa videnoa\videnoa.exe' PATH="$test_root/listing-bin:$PATH" \
  "$archive_helper" verify "$test_root/out/videnoa-windows.7z" ||
  fail "CRLF 7z listing under videnoa\\ was rejected"
if PACKAGE_ARCHIVE_CRLF=1 PACKAGE_ARCHIVE_MEMBERS='videnoa videnoa\videnoa.exe extra.txt' PATH="$test_root/listing-bin:$PATH" \
  "$archive_helper" verify "$test_root/out/videnoa-windows.7z" 2>/dev/null; then
  fail "CRLF 7z listing with a member outside videnoa\\ was accepted"
fi
if PACKAGE_ARCHIVE_MEMBERS='videnoa' PATH="$test_root/listing-bin:$PATH" \
  "$archive_helper" verify "$test_root/out/videnoa-windows.7z" 2>/dev/null; then
  fail "archive with an empty videnoa root was accepted"
fi

single_archive="$test_root/out/videnoa-linux64-single.7z"
(
  cd "$test_root/dist"
  7z a -t7z "$single_archive" videnoa >/dev/null
)
require_file "$single_archive"
"$archive_helper" verify "$single_archive"

mkdir -p "$test_root/command-bin"
cat > "$test_root/command-bin/7z" <<'EOF'
#!/usr/bin/env bash
[[ "$1" == "a" ]] || exit 0
printf '%s\n' "$@" > "$PACKAGE_ARCHIVE_7Z_ARGS"
args=("$@")
archive_index=$((${#args[@]} - 2))
touch "${args[$archive_index]}.001"
EOF
chmod +x "$test_root/command-bin/7z"

resource_archive="$test_root/out/resource-safe.7z"
resource_args="$test_root/resource-safe.args"
PACKAGE_ARCHIVE_7Z_ARGS="$resource_args" PATH="$test_root/command-bin:$PATH" \
  "$archive_helper" create "$test_root/dist" "$resource_archive"
expected_resource_args=(
  a
  -t7z
  -mx=5
  -md=16m
  -mmt=1
  -v2000m
  STAGED_ARCHIVE
  videnoa
)
mapfile -t actual_resource_args < "$resource_args"
staged_resource_archive="${actual_resource_args[6]}"
actual_resource_args[6]=STAGED_ARCHIVE
[[ "${actual_resource_args[*]}" == "${expected_resource_args[*]}" ]] ||
  fail "archive creation did not use the exact bounded p7zip settings"
[[ "$(dirname "$(dirname "$staged_resource_archive")")" == "$test_root/out" &&
  "$(basename "$staged_resource_archive")" == "resource-safe.7z" ]] ||
  fail "archive was not built in a staging directory beside the output: $staged_resource_archive"
require_file "$resource_archive.001"

if "$archive_helper" verify "$test_root/out/missing.7z" >"$test_root/missing.stdout" 2>"$test_root/missing.stderr"; then
  fail "missing archive verification unexpectedly succeeded"
fi
grep -Fq 'Missing archive output:' "$test_root/missing.stderr" || fail "missing archive failure was not explicit"

mkdir -p "$test_root/fake-bin"
cat > "$test_root/fake-bin/7z" <<'EOF'
#!/usr/bin/env bash
exit 0
EOF
chmod +x "$test_root/fake-bin/7z"

if PATH="$test_root/fake-bin:$PATH" "$archive_helper" create "$test_root/dist" "$test_root/out/missing-create.7z" 1k >"$test_root/missing-create.stdout" 2>"$test_root/missing-create.stderr"; then
  fail "archive creation without output unexpectedly succeeded"
fi
grep -Fq 'Missing archive output:' "$test_root/missing-create.stderr" || fail "missing creation output failure was not explicit"

cat > "$test_root/fake-bin/df" <<'EOF'
#!/usr/bin/env bash
printf 'Filesystem 1024-blocks Used Available Capacity Mounted on\n'
printf '/dev/fake 1024 1023 1 100%% /tmp\n'
EOF
chmod +x "$test_root/fake-bin/df"

cat > "$test_root/fake-bin/7z" <<'EOF'
#!/usr/bin/env bash
printf '7z must not run after an insufficient-space preflight\n' >&2
exit 99
EOF
chmod +x "$test_root/fake-bin/7z"

if PATH="$test_root/fake-bin:$PATH" "$archive_helper" create "$test_root/dist" "$test_root/out/no-space.7z" 1k >"$test_root/no-space.stdout" 2>"$test_root/no-space.stderr"; then
  fail "insufficient archive disk space unexpectedly succeeded"
fi
grep -Fq 'Insufficient archive disk space:' "$test_root/no-space.stderr" || fail "insufficient-space failure was not explicit"
rm "$test_root/fake-bin/df"

cat > "$test_root/fake-bin/7z" <<'EOF'
#!/usr/bin/env bash
printf 'System ERROR:\nE_FAIL\n' >&2
exit 2
EOF
chmod +x "$test_root/fake-bin/7z"

fatal_status=0
PATH="$test_root/fake-bin:$PATH" "$archive_helper" create "$test_root/dist" "$test_root/out/fatal.7z" 1k >"$test_root/fatal.stdout" 2>"$test_root/fatal.stderr" || fatal_status=$?
[[ "$fatal_status" -eq 2 ]] || fail "7z fatal exit 2 changed to status $fatal_status"
grep -Fq 'E_FAIL' "$test_root/fatal.stderr" || fail "7z fatal diagnostics were not preserved"

# A failed compression or integrity test leaves the previous archive in place.
previous_volumes="$(cd "$test_root/out" && sha256sum "$(basename "$stored_archive")".*)"
if PATH="$test_root/fake-bin:$PATH" "$archive_helper" create "$test_root/dist" "$stored_archive" 1k 0 >/dev/null 2>&1; then
  fail "failed compression unexpectedly succeeded"
fi
cat > "$test_root/fake-bin/7z" <<'EOF'
#!/usr/bin/env bash
if [[ "$1" == "a" ]]; then
  args=("$@")
  touch "${args[$((${#args[@]} - 2))]}.001"
  exit 0
fi
printf 'ERROR: Data Error\n' >&2
exit 2
EOF
chmod +x "$test_root/fake-bin/7z"
if PATH="$test_root/fake-bin:$PATH" "$archive_helper" create "$test_root/dist" "$stored_archive" 1k 0 >/dev/null 2>&1; then
  fail "archive that failed 7z t unexpectedly replaced the previous archive"
fi
[[ "$(cd "$test_root/out" && sha256sum "$(basename "$stored_archive")".*)" == "$previous_volumes" ]] ||
  fail "failed archive creation changed the previous archive volumes"
"$archive_helper" verify "$stored_archive"
staging_leftovers=("$test_root"/out/.package-dist-archive-*)
[[ ! -e "${staging_leftovers[0]}" ]] || fail "archive staging directory was left behind: ${staging_leftovers[*]}"

printf '[package-dist-archive-test] split, single, staged replace, sidecar, anchored layout (LF and CRLF), resource-safe command, missing-output, missing-create-output, insufficient-space, fatal-create and failed-create preservation contracts passed\n'
