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
out_abs="$(cd "$out" && pwd)"

# Candidate local directories to reuse already-fetched plugins from.
sources=()
if [ -d "$cache" ] && [ "$(cd "$cache" && pwd)" != "$out_abs" ]; then
  sources+=("$cache")
fi
if common_git="$(git rev-parse --git-common-dir 2>/dev/null)"; then
  seed="$(cd "$common_git/.." 2>/dev/null && pwd)/target/connectors"
  if [ -d "$seed" ] && [ "$seed" != "$out_abs" ]; then
    sources+=("$seed")
  fi
fi

verify_pair() {
  local dir="$1" id="$2" wasm="$3" json="$4"
  echo "$wasm  $dir/$id.wasm" | sha256sum -c --status 2>/dev/null &&
    echo "$json  $dir/$id.json" | sha256sum -c --status 2>/dev/null
}

# Copy without hardlinking so later writes/updates in one worktree never
# mutate files in another worktree or in the shared cache.
copy_file() {
  local src="$1" dst="$2"
  cp -f --reflink=auto "$src" "$dst" 2>/dev/null || cp -f "$src" "$dst"
}

# Copy into a staging directory in the destination folder, verify checksums on
# the staged copies, then atomically rename into place.
stage_pair() {
  local dir="$1" id="$2" src_wasm="$3" src_json="$4" wasm="$5" json="$6"
  local tmp
  tmp="$(mktemp -d "$dir/.stage.XXXXXX")"
  if copy_file "$src_wasm" "$tmp/$id.wasm" &&
     copy_file "$src_json" "$tmp/$id.json" &&
     verify_pair "$tmp" "$id" "$wasm" "$json"; then
    mv -f "$tmp/$id.wasm" "$dir/$id.wasm"
    mv -f "$tmp/$id.json" "$dir/$id.json"
    rm -rf "$tmp"
    return 0
  fi
  rm -rf "$tmp"
  return 1
}

jq -r '.[] | [.id, .repo, .tag, .wasm_sha256, .json_sha256] | @tsv' plugins.json |
while IFS=$'\t' read -r id repo tag wasm json; do
  if verify_pair "$out" "$id" "$wasm" "$json"; then
    continue
  fi
  reused=0
  for src in "${sources[@]}"; do
    if verify_pair "$src" "$id" "$wasm" "$json"; then
      if stage_pair "$out" "$id" "$src/$id.wasm" "$src/$id.json" "$wasm" "$json"; then
        reused=1
        break
      fi
    fi
  done
  if [ "$reused" -eq 1 ]; then
    continue
  fi
  tmp="$(mktemp -d "$out/.stage.XXXXXX")"
  for file in "$id.wasm" "$id.json"; do
    if ! curl -fsSL --retry 3 -o "$tmp/$file" "https://github.com/$repo/releases/download/$tag/$file"; then
      rm -rf "$tmp"
      exit 1
    fi
  done
  if ! echo "$wasm  $tmp/$id.wasm" | sha256sum -c --quiet ||
     ! echo "$json  $tmp/$id.json" | sha256sum -c --quiet; then
    rm -rf "$tmp"
    exit 1
  fi
  mv -f "$tmp/$id.wasm" "$out/$id.wasm"
  mv -f "$tmp/$id.json" "$out/$id.json"
  rm -rf "$tmp"
  if mkdir -p "$cache" 2>/dev/null; then
    stage_pair "$cache" "$id" "$out/$id.wasm" "$out/$id.json" "$wasm" "$json" 2>/dev/null || true
  fi
  echo "fetched $id $tag"
done
