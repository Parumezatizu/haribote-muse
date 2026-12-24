#!/usr/bin/env bash
set -euo pipefail

if [ -n "${MUSE_OPS_BIN:-}" ]; then
  BIN="$MUSE_OPS_BIN"
elif command -v muse-ops >/dev/null 2>&1; then
  BIN="$(command -v muse-ops)"
else
  BIN="$HOME/.local/bin/muse-ops"
fi
exec "$BIN" discord-profile --refresh usage "$@"
