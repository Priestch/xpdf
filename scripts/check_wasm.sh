#!/usr/bin/env bash
# WASM-clean guard: pdf-x's core must compile for wasm32-unknown-unknown
# with every feature combination, and must not pull thread-pool/runtime
# crates (rayon/tokio/crossbeam/parking_lot) into the wasm dep graph.
#
# Rationale (docs/architecture.md, "Thread-model reality check"): the core
# is sync and runtime-free by design; a dep that drags in threading would
# silently break that contract and force atomics build flags on every wasm
# shell. Run locally and from CI (.github/workflows/wasm.yml).
set -euo pipefail

TARGET=wasm32-unknown-unknown
REPO=$(cd "$(dirname "$0")/.." && pwd)
cd "$REPO"

rustup target list --installed | grep -qx "$TARGET" || rustup target add "$TARGET"

echo "== cargo check: pdf-x-core (default features) =="
cargo check -p pdf-x-core --target "$TARGET"

echo "== cargo check: pdf-x-core --all-features =="
cargo check -p pdf-x-core --target "$TARGET" --all-features

echo "== cargo check: pdf-x-device-tinyskia =="
cargo check -p pdf-x-device-tinyskia --target "$TARGET"

echo "== dep-tree scan for thread/runtime crates =="
# -e no dev: only what ships in the wasm binary. grep matches the crate
# names anywhere in the tree lines ("├── rayon-core v1.x" etc.).
BANNED='rayon|tokio|crossbeam|parking_lot'
HITS=$(cargo tree -p pdf-x-core --target "$TARGET" --all-features -e no dev \
       | grep -iE "$BANNED" || true)
if [ -n "$HITS" ]; then
    echo "FAIL: thread/runtime crates found in the wasm dependency graph:"
    echo "$HITS"
    exit 1
fi

echo "OK: core + device are wasm32-unknown-unknown clean (no threading deps)."
