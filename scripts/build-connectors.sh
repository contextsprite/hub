#!/usr/bin/env bash
# Build the first-party connectors as WebAssembly components.
# Needs the target: rustup target add wasm32-wasip2
set -euo pipefail
cd "$(dirname "$0")/.."
for dir in connectors/*/; do
  (cd "$dir" && cargo build --release --locked --target wasm32-wasip2)
done
