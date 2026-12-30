#!/bin/sh
# Builds the wasm32 kernel and runs wasm-bindgen into ./pkg (the full kernel: Node hosts and tools) and ./pkg-client
# (the client build: a browser host, without the server-role drivers).
# Run from orbital-wasm/js. `sh scripts/build.sh full` or `sh scripts/build.sh client` builds one; no argument builds both.
# A second argument `profiling` keeps the function names (orb profile reads kernel frames by name) and writes to
# pkg-profiling / pkg-client-profiling; it is never shipped.
set -eu
cd "$(dirname "$0")/.."
CARGO="${CARGO:-cargo}"

# The two variants have different features, so cargo compiles each; both write the same target path, so the cargo
# builds run one after the other and each result is copied out. wasm-bindgen and wasm-opt then run side by side.
compile() {
  variant="$1"
  if [ "$variant" = client ]; then
    OUT=pkg-client
    FEATURES="--no-default-features"
  else
    OUT=pkg
    FEATURES=""
  fi
  if [ "$PROFILING" = 1 ]; then
    OUT="$OUT-profiling"
  fi
  # Inside the orbital-rust workspace the kernel builds with its wasm-release profile; a standalone
  # clone of this repo is its own root, so the same settings are passed to the release profile.
  if [ -f ../../../Cargo.toml ] && grep -q '"crates/orbital-wasm"' ../../../Cargo.toml; then
    ROOT="$(cd ../../.. && pwd)"
    TARGET="${CARGO_TARGET_DIR:-$ROOT/target}"
    PROFILE=wasm-release
    $CARGO build --manifest-path "$ROOT/Cargo.toml" -p orbital-wasm $FEATURES --target wasm32-unknown-unknown --profile "$PROFILE"
  else
    ROOT="$(cd .. && pwd)"
    TARGET="${CARGO_TARGET_DIR:-$ROOT/target}"
    PROFILE=release
    CARGO_PROFILE_RELEASE_OPT_LEVEL=3 CARGO_PROFILE_RELEASE_LTO=fat CARGO_PROFILE_RELEASE_CODEGEN_UNITS=1 \
      CARGO_PROFILE_RELEASE_STRIP=debuginfo \
      $CARGO build --manifest-path "$ROOT/Cargo.toml" $FEATURES --target wasm32-unknown-unknown --release
  fi
  mkdir -p "$TARGET/wasm-link/$OUT"
  cp "$TARGET/wasm32-unknown-unknown/$PROFILE/orbital_wasm.wasm" "$TARGET/wasm-link/$OUT/orbital_wasm.wasm"
}

# Takes the variant's compiled module through wasm-bindgen and wasm-opt into its package folder.
bindgen() {
  if [ "$1" = client ]; then OUT=pkg-client; else OUT=pkg; fi
  if [ "$PROFILING" = 1 ]; then
    OUT="$OUT-profiling"
    NAMES=""
    OPT_NAMES="-g"
  else
    NAMES="--remove-name-section"
    OPT_NAMES=""
  fi
  wasm-bindgen "$TARGET/wasm-link/$OUT/orbital_wasm.wasm" \
    --target web --out-dir "$OUT" --out-name orbital_wasm $NAMES --remove-producers-section
  node scripts/instance-factory.mjs "$OUT"
  if command -v wasm-opt >/dev/null 2>&1; then
    wasm-opt -O3 $OPT_NAMES --enable-bulk-memory --enable-nontrapping-float-to-int --enable-sign-ext --enable-mutable-globals --enable-multivalue --enable-reference-types "$OUT/orbital_wasm_bg.wasm" -o "$OUT/orbital_wasm_bg.wasm"
  else
    echo "wasm-opt (binaryen) not found: skipping the -O3 pass; install it with 'brew install binaryen'" >&2
  fi
}

case "${2:-}" in
  "") PROFILING=0 ;;
  profiling) PROFILING=1 ;;
  *) echo "usage: build.sh [full|client|both] [profiling]" >&2; exit 2 ;;
esac

case "${1:-both}" in
  full) compile full; bindgen full ;;
  client) compile client; bindgen client ;;
  both)
    compile full
    compile client
    bindgen full &
    full_job=$!
    bindgen client &
    client_job=$!
    failed=0
    wait "$full_job" || failed=1
    wait "$client_job" || failed=1
    [ "$failed" = 0 ]
    ;;
  *) echo "usage: build.sh [full|client|both] [profiling]" >&2; exit 2 ;;
esac
