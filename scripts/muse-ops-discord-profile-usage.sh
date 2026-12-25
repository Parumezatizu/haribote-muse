#!/usr/bin/env bash
set -euo pipefail

if [ -n "${MUSE_OPS_BIN:-}" ]; then
  BIN="$MUSE_OPS_BIN"
elif command -v muse-ops >/dev/null 2>&1; then
  BIN="$(command -v muse-ops)"
else
  BIN="$HOME/.local/bin/muse-ops"
fi

# Automated cron wrapper: exit 0 silently when the feature is disabled.
"$BIN" features is-enabled "${MUSE_OPS_FEATURE_ID:-discord_profile}" >/dev/null 2>&1 && rc=0 || rc=$?
if [ "$rc" -eq 1 ]; then
  exit 0
fi
exec "$BIN" discord-profile --refresh usage "$@"
