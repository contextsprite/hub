#!/usr/bin/env bash
# Fetch the plugins plugins.json lists, for the tests: the same releases a
# box installs while it runs, checked against the same checksums, laid out
# the way the box reads them: <id>.wasm and <id>.json in one folder.
#   scripts/fetch-plugins.sh [out-dir]     default: target/connectors
# Already-fetched plugins are reused (verified by checksum) from a local
# cache (SPRITE_PLUGIN_CACHE or XDG_CACHE_HOME/sprite/connectors) or the
# shared git repo's target/connectors, so a new worktree avoids downloading
# from GitHub again.
# To try a plugin you built yourself, copy its out/ files over these.
set -euo pipefail
cd "$(dirname "$0")/.."
out="${1:-target/connectors}"
cache="${SPRITE_PLUGIN_CACHE:-${XDG_CACHE_HOME:-$HOME/.cache}/sprite/connectors}"
mkdir -p "$out"

# Candidate local directories to reuse already-fetched plugins from.
sources=()
if [ -d "$cache" ] && [ "$cache" != "$out" ]; then
  sources+=("$cache")
fi
if common_git="$(git rev-parse --git-common-dir 2>/dev/null)"; then
  seed="$(cd "$common_git/.." 2>/dev/null && pwd)/target/connectors"
  if [ -d "$seed" ] && [ "$seed" != "$(cd "$out" && pwd)" ]; then
    sources+=("$seed")
  fi
fi

verify_pair() {
  local dir="$1" id="$2" wasm="$3" json="$4"
  echo "$wasm  $dir/$id.wasm" | sha256sum -c --status 2>/dev/null &&
    echo "$json  $dir/$id.json" | sha256sum -c --status 2>/dev/null
}

link_or_copy() {
  local src="$1" dst="$2"
  ln -f "$src" "$dst" 2>/dev/null || cp -f --reflink=auto "$src" "$dst" 2>/dev/null || cp -f "$src" "$dst"
}

jq -r '.[] | [.id, .repo, .tag, .wasm_sha256, .json_sha256] | @tsv' plugins.json |
while IFS=$'\t' read -r id repo tag wasm json; do
  if verify_pair "$out" "$id" "$wasm" "$json"; then
    continue
  fi
  reused=0
  for src in "${sources[@]}"; do
    if verify_pair "$src" "$id" "$wasm" "$json"; then
      link_or_copy "$src/$id.wasm" "$out/$id.wasm"
      link_or_copy "$src/$id.json" "$out/$id.json"
      if verify_pair "$out" "$id" "$wasm" "$json"; then
        reused=1
        break
      fi
    fi
  done
  if [ "$reused" -eq 1 ]; then
    continue
  fi
  for file in "$id.wasm" "$id.json"; do
    curl -fsSL --retry 3 -o "$out/$file" "https://github.com/$repo/releases/download/$tag/$file"
  done
  echo "$wasm  $out/$id.wasm" | sha256sum -c --quiet
  echo "$json  $out/$id.json" | sha256sum -c --quiet
  if mkdir -p "$cache" 2>/dev/null; then
    link_or_copy "$out/$id.wasm" "$cache/$id.wasm" 2>/dev/null || true
    link_or_copy "$out/$id.json" "$cache/$id.json" 2>/dev/null || true
  fi
  echo "fetched $id $tag"
done
