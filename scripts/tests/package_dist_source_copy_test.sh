#!/usr/bin/env bash
set -euo pipefail

readonly REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd -P)"
readonly PACKAGE_SCRIPT="$REPO_ROOT/scripts/package_dist.sh"
TEST_TEMP=""

fail() {
  printf '[package_dist_source_copy_test][error] %s\n' "$*" >&2
  exit 1
}

cleanup() {
  if [[ -n "$TEST_TEMP" && -d "$TEST_TEMP" ]]; then
    rm -rf "$TEST_TEMP"
  fi
}

TEST_TEMP="$(mktemp -d -t videnoa-source-copy-test-XXXXXX)"
trap cleanup EXIT

STUBS_DIR="$TEST_TEMP/stubs"
mkdir -p "$STUBS_DIR"
cat >"$STUBS_DIR/npm" <<'EOF'
#!/usr/bin/env bash
echo "STUB_NPM_REACHED" >&2
exit 42
EOF
chmod +x "$STUBS_DIR/npm"

for stub in git cargo wget unzip; do
  if ! command -v "$stub" >/dev/null 2>&1; then
    printf '#!/usr/bin/env bash\nexit 0\n' >"$STUBS_DIR/$stub"
    chmod +x "$STUBS_DIR/$stub"
  fi
done

SRC_DIR="$TEST_TEMP/source-repo"
mkdir -p \
  "$SRC_DIR/crates/app" \
  "$SRC_DIR/crates/controller/src/persistence/models" \
  "$SRC_DIR/web/src/lib" \
  "$SRC_DIR/web/src/pages/models" \
  "$SRC_DIR/web/node_modules/pkg" \
  "$SRC_DIR/web/dist" \
  "$SRC_DIR/controller-web/node_modules/pkg" \
  "$SRC_DIR/controller-web/dist" \
  "$SRC_DIR/nested/sub/node_modules/pkg" \
  "$SRC_DIR/nested/sub/dist" \
  "$SRC_DIR/node_modules/pkg" \
  "$SRC_DIR/dist" \
  "$SRC_DIR/target/release" \
  "$SRC_DIR/data" \
  "$SRC_DIR/lib" \
  "$SRC_DIR/models" \
  "$SRC_DIR/trt_cache" \
  "$SRC_DIR/ort-dist" \
  "$SRC_DIR/bin"

touch \
  "$SRC_DIR/Cargo.toml" \
  "$SRC_DIR/crates/app/Cargo.toml" \
  "$SRC_DIR/web/package.json" \
  "$SRC_DIR/web/src/lib/utils.ts" \
  "$SRC_DIR/web/src/lib/runtime-desktop.ts" \
  "$SRC_DIR/web/src/lib/presentation-error.ts" \
  "$SRC_DIR/web/src/lib/presentation-format.ts" \
  "$SRC_DIR/crates/controller/src/persistence/models/mod.rs" \
  "$SRC_DIR/web/src/pages/models/ModelsPage.tsx" \
  "$SRC_DIR/uncommitted.txt"

for ignored_sentinel in \
  target/release/videnoa \
  data/config.toml \
  lib/libonnxruntime.so \
  models/model.onnx \
  trt_cache/engine.plan \
  ort-dist/readme.txt \
  bin/ffmpeg \
  node_modules/pkg/index.js \
  web/node_modules/pkg/index.js \
  controller-web/node_modules/pkg/index.js \
  nested/sub/node_modules/pkg/index.js \
  dist/stale.txt \
  web/dist/index.html \
  controller-web/dist/index.html \
  nested/sub/dist/stale.txt
do
  printf 'ignored\n' >"$SRC_DIR/$ignored_sentinel"
done

ln -s "$SRC_DIR" "$TEST_TEMP/source-symlink"
# outside/link/.. is $SRC_DIR physically but $TEST_TEMP/outside textually.
mkdir -p "$TEST_TEMP/outside"
ln -s "$SRC_DIR/nested" "$TEST_TEMP/outside/link"

run_package_stubbed() {
  PATH="$STUBS_DIR:$PATH" bash "$PACKAGE_SCRIPT" "$@"
}

# 1. --work-dir equal to or inside --source-dir must fail BEFORE creating $WORK_DIR.
OUT_DIR="$TEST_TEMP/out"
for bad_work_dir in \
  "$SRC_DIR" \
  "$SRC_DIR/nested-work" \
  "$SRC_DIR/deep/nonexistent/work" \
  "$TEST_TEMP/source-symlink/symlink-work" \
  "$TEST_TEMP/outside/link/../symlink-dotdot-work" \
  "$TEST_TEMP/outside/missing/../link/../tail-dotdot-work"
do
  log_file="$TEST_TEMP/bad-workdir.log"
  set +e
  run_package_stubbed \
    --platform linux64 \
    --source-dir "$SRC_DIR" \
    --work-dir "$bad_work_dir" \
    --output-dir "$OUT_DIR" >"$log_file" 2>&1
  rc=$?
  set -e
  if [[ $rc -eq 0 || $rc -eq 42 ]]; then
    fail "--work-dir inside --source-dir was not rejected ($bad_work_dir, rc=$rc)"
  fi
done

[[ ! -e "$SRC_DIR/nested-work" ]] || fail "containment check created $SRC_DIR/nested-work before rejecting"
[[ ! -e "$SRC_DIR/deep" ]] || fail "containment check created $SRC_DIR/deep before rejecting"
[[ ! -e "$SRC_DIR/symlink-work" ]] || fail "containment check created symlink target dir before rejecting"
[[ ! -e "$SRC_DIR/symlink-dotdot-work" ]] || fail "containment check created symlink/.. target dir before rejecting"
[[ ! -e "$SRC_DIR/tail-dotdot-work" ]] || fail "containment check created missing/../symlink/.. target dir before rejecting"

# 2. A sibling directory whose name starts with --source-dir as a string prefix is allowed.
PREFIX_SIBLING_WORK="${SRC_DIR}-work"
log_file="$TEST_TEMP/good-workdir.log"
set +e
run_package_stubbed \
  --platform linux64 \
  --source-dir "$SRC_DIR" \
  --work-dir "$PREFIX_SIBLING_WORK" \
  --output-dir "$OUT_DIR" \
  --keep-work-dir >"$log_file" 2>&1
rc=$?
set -e
[[ $rc -eq 42 ]] || fail "expected stubbed run to stop at npm (rc=42), got rc=$rc; log: $(cat "$log_file")"

CLONE_DIR="$PREFIX_SIBLING_WORK/repo"
[[ -d "$CLONE_DIR" ]] || fail "missing copied repo directory: $CLONE_DIR"

# 3. Ignored directories must be excluded.
for excluded in \
  target \
  data \
  lib \
  models \
  trt_cache \
  ort-dist \
  bin \
  node_modules \
  web/node_modules \
  controller-web/node_modules \
  nested/sub/node_modules \
  dist \
  web/dist \
  controller-web/dist \
  nested/sub/dist
do
  if [[ -e "$CLONE_DIR/$excluded" ]]; then
    fail "ignored directory was copied into build work dir: $excluded"
  fi
done

# 4. Tracked nested lib/models directories and uncommitted files must be preserved.
for preserved in \
  Cargo.toml \
  crates/app/Cargo.toml \
  web/package.json \
  web/src/lib/utils.ts \
  web/src/lib/runtime-desktop.ts \
  web/src/lib/presentation-error.ts \
  web/src/lib/presentation-format.ts \
  crates/controller/src/persistence/models/mod.rs \
  web/src/pages/models/ModelsPage.tsx \
  uncommitted.txt
do
  if [[ ! -f "$CLONE_DIR/$preserved" ]]; then
    fail "required or nested file was unexpectedly excluded: $preserved"
  fi
done

printf '[package_dist_source_copy_test] work-dir containment and source copy exclusions: PASS\n'
