#!/usr/bin/env bash
# Smoke-launch the built shy-notes binary, verify it stays alive briefly, then stop it.
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
cd "$ROOT"

# Always (re)build: an old binary lying around would make the smoke test meaningless.
# Incremental, so cheap when nothing changed. Needs `pnpm build` first (dist/ is embedded).
echo "Building release binary for smoke test..."
cargo build -p shy-notes --release
TARGET_DIR="${CARGO_TARGET_DIR:-$ROOT/target}"
BIN="$TARGET_DIR/release/shy-notes"
if [[ ! -x "$BIN" ]]; then
  echo "ERROR: release binary not found at $BIN" >&2
  exit 1
fi

echo "Smoke launching: $BIN"
"$BIN" &
PID=$!
cleanup() {
  kill "$PID" 2>/dev/null || true
  wait "$PID" 2>/dev/null || true
}
trap cleanup EXIT

sleep 2
if ! kill -0 "$PID" 2>/dev/null; then
  echo "ERROR: shy-notes exited during smoke window" >&2
  exit 1
fi

echo "Smoke OK (process $PID stayed alive ~2s)"
