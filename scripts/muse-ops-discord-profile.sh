#!/usr/bin/env bash
set -euo pipefail

MUSE_OPS_BIN="${MUSE_OPS_BIN:-$HOME/.local/bin/muse-ops}"
exec "$MUSE_OPS_BIN" discord-profile "$@"
