#!/usr/bin/env bash
# Build the image, start a fresh box, claim it from its log, write a note,
# restart the container, unlock it and read the note back.
#   deploy/smoke.sh podman        deploy/smoke.sh docker
set -euo pipefail
engine="${1:-docker}"
cd "$(dirname "$0")/.."
name="sprite-smoke-$$"
port="${SPRITE_SMOKE_PORT:-18443}"
flag="$(mktemp -u)"
cleanup() { "$engine" rm -f "$name" >/dev/null 2>&1 || true; "$engine" volume rm -f "$name" >/dev/null 2>&1 || true; rm -f "$flag"; }
trap cleanup EXIT

"$engine" build -t sprite:smoke .
"$engine" run -d --name "$name" --read-only --cap-drop=ALL --security-opt no-new-privileges \
  -p "127.0.0.1:$port:8443" -e "SPRITE_ADDR=127.0.0.1:$port" -v "$name:/data" sprite:smoke >/dev/null

link=""
for _ in $(seq 50); do
  link="$("$engine" logs "$name" 2>&1 | grep -o 'sprite://claim[^ ]*' | tail -1 || true)"
  [ -n "$link" ] && break
  sleep 0.2
done
[ -n "$link" ] || { echo "no claim link in the log"; "$engine" logs "$name"; exit 1; }
[ "$("$engine" inspect "$name" --format '{{.Config.User}}')" = "65532:65532" ] || { echo "the box does not run as nonroot"; exit 1; }

SPRITE_SMOKE_LINK="$link" SPRITE_SMOKE_RESTART="$flag" \
  cargo test -p sprited --test all container:: -- --ignored --nocapture &
test_pid=$!
while kill -0 "$test_pid" 2>/dev/null; do
  if [ -f "$flag" ]; then
    "$engine" restart -t 10 "$name" >/dev/null
    rm -f "$flag"
  fi
  sleep 0.1
done
wait "$test_pid"
echo "smoke: a fresh box on $engine was claimed, restarted, unlocked and kept its note"
