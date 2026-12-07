#!/usr/bin/env bash
# Fetch the plugins plugins.json lists, for the tests: the same releases a
# box installs while it runs, checked against the same checksums, laid out
# the way the box reads them: <id>.wasm and <id>.json in one folder.
#   scripts/fetch-plugins.sh [out-dir]     default: target/connectors
# To try a plugin you built yourself, copy its out/ files over these.
set -euo pipefail
cd "$(dirname "$0")/.."
out="${1:-target/connectors}"
mkdir -p "$out"
jq -r '.[] | [.id, .repo, .tag, .wasm_sha256, .json_sha256] | @tsv' plugins.json |
while IFS=$'\t' read -r id repo tag wasm json; do
  if echo "$wasm  $out/$id.wasm" | sha256sum -c --status 2>/dev/null && echo "$json  $out/$id.json" | sha256sum -c --status 2>/dev/null; then
    continue
  fi
  for file in "$id.wasm" "$id.json"; do
    curl -fsSL --retry 3 -o "$out/$file" "https://github.com/$repo/releases/download/$tag/$file"
  done
  echo "$wasm  $out/$id.wasm" | sha256sum -c --quiet
  echo "$json  $out/$id.json" | sha256sum -c --quiet
  echo "fetched $id $tag"
done
