#!/usr/bin/env bash
# Safe install/rollback helper for the t3-thread-watch Hermes plugin.
# Does NOT edit ~/.hermes/config.yaml or restart the gateway; it prints the exact steps.
set -euo pipefail

REPO_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
HERMES_HOME_DIR="${HERMES_HOME:-$HOME/.hermes}"
PLUGIN_SRC="$REPO_DIR/plugins/t3-thread-watch"
PLUGIN_DST="$HERMES_HOME_DIR/plugins/t3-thread-watch"

usage() {
  cat <<'EOF'
Usage:
  scripts/install-t3-thread-watch-plugin.sh install
      Back up an existing plugin directory (if any) and copy the repo plugin into
      $HERMES_HOME/plugins/t3-thread-watch. Prints the config snippet and restart command.
      The live config and gateway are not modified.
  scripts/install-t3-thread-watch-plugin.sh rollback <backup-dir>
      Restore $HERMES_HOME/plugins/t3-thread-watch from the given backup directory.
EOF
}

cmd="${1:-}"
case "$cmd" in
  install)
    mkdir -p "$(dirname "$PLUGIN_DST")"
    if [ -e "$PLUGIN_DST" ]; then
      backup="${PLUGIN_DST}.bak-$(date +%Y%m%d-%H%M%S)"
      cp -a "$PLUGIN_DST" "$backup"
      echo "backup: $backup"
    fi
    tmp="${PLUGIN_DST}.tmp-$$"
    rm -rf "$tmp"
    cp -a "$PLUGIN_SRC" "$tmp"
    rm -rf "$PLUGIN_DST"
    mv "$tmp" "$PLUGIN_DST"
    echo "installed: $PLUGIN_DST"
    cat <<EOF

Next steps (not applied automatically):
1) Ensure $HERMES_HOME_DIR/config.yaml has:
plugins:
  enabled:
    - t3-thread-watch
  entries:
    t3-thread-watch:
      allow_gateway_injection: true
      settings:
        discord_chat_id: "<DISCORD_CHAT_ID>"
        discord_user_id: "<DISCORD_USER_ID>"
        poll_seconds: 5
2) Install the built binary: install -Dm755 target/release/muse-ops ~/.local/bin/muse-ops
3) Optional feature selection (the plugin respects thread_watch_auto, inbox_wake and todo):
   muse-ops features list
   muse-ops features apply-profile core   # or minimal | full
   # or set settings.features_file to use a non-default features.json
4) Restart the gateway: hermes gateway restart
5) Rollback: scripts/install-t3-thread-watch-plugin.sh rollback <backup-dir>
EOF
    ;;
  rollback)
    backup="${2:-}"
    if [ -z "$backup" ] || [ ! -d "$backup" ]; then
      echo "rollback requires an existing backup directory" >&2
      exit 2
    fi
    rm -rf "$PLUGIN_DST"
    cp -a "$backup" "$PLUGIN_DST"
    echo "restored: $PLUGIN_DST from $backup"
    echo "Revert the plugins.entries.t3-thread-watch block in $HERMES_HOME_DIR/config.yaml and run: hermes gateway restart"
    ;;
  *)
    usage
    exit 2
    ;;
esac
