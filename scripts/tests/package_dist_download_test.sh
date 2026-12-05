#!/usr/bin/env bash
set -euo pipefail

readonly REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd -P)"
readonly PACKAGE_SCRIPT="$REPO_ROOT/scripts/package_dist.sh"
TEST_TEMP=""
DOWNLOAD_ATTEMPTS=0
LAST_WGET_ARGS=""
STALE_RESUMED="false"

fail() {
  printf '[package_dist_download_test][error] %s\n' "$*" >&2
  exit 1
}

cleanup() {
  if [[ -n "$TEST_TEMP" && -d "$TEST_TEMP" ]]; then
    rm -rf "$TEST_TEMP"
  fi
}

# Load only the production helpers; do not execute the packaging entry point.
source <(awk '/^validate_source_tree\(\)/ { exit } { print }' "$PACKAGE_SCRIPT")

# Deterministic test-only command double: fail twice, then complete the asset.
wget() {
  DOWNLOAD_ATTEMPTS=$((DOWNLOAD_ATTEMPTS + 1))
  LAST_WGET_ARGS="$*"
  local output_file=""

  while (($# > 0)); do
    if [[ "$1" == "-O" ]]; then
      output_file="$2"
      break
    fi
    shift
  done

  [[ -n "$output_file" ]] || fail "wget was not given an output file"
  if ((DOWNLOAD_ATTEMPTS == 1)) && [[ -e "$output_file" ]]; then
    STALE_RESUMED="true"
  fi
  if ((DOWNLOAD_ATTEMPTS < 3)); then
    printf 'partial-%s\n' "$DOWNLOAD_ATTEMPTS" >>"$output_file"
    return 1
  fi

  printf 'complete\n' >"$output_file"
}

sleep() {
  :
}

TEST_TEMP="$(mktemp -d -t videnoa-package-download-test-XXXXXX)"
trap cleanup EXIT
output_file="$TEST_TEMP/asset.zip.001"

complete_sha256="$(printf 'complete\n' | sha256sum | cut -d ' ' -f 1)"

# A reused --work-dir may hold a stale file; it must not be resumed onto.
printf 'stale-asset-from-an-older-release\n' >"$output_file"
download_release_asset "asset.zip.001" "$output_file" "$complete_sha256"

[[ "$STALE_RESUMED" == "false" ]] \
  || fail "the first download resumed onto a stale file"
[[ "$DOWNLOAD_ATTEMPTS" == "3" ]] \
  || fail "expected three download attempts, got $DOWNLOAD_ATTEMPTS"
[[ "$(<"$output_file")" == "complete" ]] \
  || fail "successful retry did not replace the partial fixture"
for option in \
  '--continue' \
  '--tries=8' \
  '--retry-connrefused' \
  '--retry-on-http-error=429,500,502,503,504' \
  '--timeout=120' \
  '--read-timeout=120'; do
  [[ " $LAST_WGET_ARGS " == *" $option "* ]] \
    || fail "wget retry contract is missing $option"
done


# A download that does not match the pinned digest is retried, then rejected.
DOWNLOAD_ATTEMPTS=0
tampered_file="$TEST_TEMP/tampered.zip"
if (download_release_asset "tampered.zip" "$tampered_file" "$(printf '%064d' 0)") 2>"$TEST_TEMP/tampered.log"; then
  fail "an asset with the wrong SHA-256 was accepted"
fi
grep -q 'checksum mismatch for tampered.zip' "$TEST_TEMP/tampered.log" \
  || fail "a digest mismatch was not reported"
[[ ! -e "$tampered_file" ]] || fail "a rejected asset was left on disk"

# A missing pinned digest fails before downloading anything.
DOWNLOAD_ATTEMPTS=0
if (download_release_asset "unpinned.zip" "$TEST_TEMP/unpinned.zip" "") 2>/dev/null; then
  fail "an asset without a pinned digest was accepted"
fi

printf '[package_dist_download_test] retry, resume and digest contract: PASS\n'
