"""Hermes Gateway Event Hook: event-driven Discord bot profile sync.

- agent:end        -> refresh ctx (and any model/effort delta) immediately
- command:model    -> schedule short-delay model refresh after slash command completes
- command:reasoning -> schedule short-delay model/effort refresh after slash command completes
- gateway:startup  -> start a lightweight mtime watcher on config.yaml and sessions.json
                      to catch interactive picker model/reasoning changes immediately
"""

from __future__ import annotations

import asyncio
import json
import os
import shutil
import subprocess
from pathlib import Path
from typing import Any

_WATCHER_STARTED = False
_POLL_INTERVAL_SECS = float(os.environ.get("DISCORD_PROFILE_WATCH_INTERVAL", "3.0"))
_DEFAULT_FEATURES_FILE = "~/.config/muse-ops/features.json"


def _feature_enabled(feature_id: str) -> bool:
    """Read the muse-ops features file; missing/unreadable means enabled (backward compatible)."""
    raw_path = os.environ.get("MUSE_OPS_FEATURES_FILE", "").strip() or _DEFAULT_FEATURES_FILE
    path = Path(os.path.expanduser(raw_path))
    flags = {feature_id: True}
    if not path.exists():
        return True
    try:
        data = json.loads(path.read_text(encoding="utf-8"))
    except Exception:
        return True
    if not isinstance(data, dict):
        return True
    profile = str(data.get("profile") or "").strip()
    features_obj = data.get("features")
    if not isinstance(features_obj, dict) or not features_obj:
        profiles = {
            "minimal": {"sanitize_check", "task_store"},
            "core": {
                "sanitize_check", "task_store", "todo", "event_inbox", "thread_watch",
                "thread_watch_auto", "thread_watch_gc", "inbox_wake", "error_watch",
                "service_watch", "verify_thread", "capacity", "stats",
            },
        }
        if profile == "full":
            flags[feature_id] = True
        elif profile in profiles:
            flags[feature_id] = feature_id in profiles[profile]
    if isinstance(features_obj, dict) and feature_id in features_obj:
        flags[feature_id] = bool(features_obj[feature_id])
    return flags[feature_id]


def _resolve_muse_ops() -> str:
    override = os.environ.get("MUSE_OPS_BIN", "").strip()
    if override:
        return os.path.expanduser(override)
    found = shutil.which("muse-ops")
    if found:
        return found
    return str(Path.home() / ".local" / "bin" / "muse-ops")


def _hermes_home() -> Path:
    raw = os.environ.get("HERMES_HOME", "").strip()
    return Path(os.path.expanduser(raw)) if raw else Path.home() / ".hermes"


def _spawn_refresh(mode: str) -> None:
    if not _feature_enabled("discord_profile"):
        return
    bin_path = _resolve_muse_ops()
    try:
        subprocess.Popen(
            [bin_path, "discord-profile", "--refresh", mode],
            stdin=subprocess.DEVNULL,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
            start_new_session=True,
        )
    except Exception:
        pass


async def _delayed_refresh(mode: str, delays: tuple[float, ...]) -> None:
    for delay in delays:
        await asyncio.sleep(delay)
        _spawn_refresh(mode)


def _stat_sig(path: Path) -> tuple[int, int] | None:
    try:
        st = path.stat()
        return (st.st_mtime_ns, st.st_size)
    except OSError:
        return None


async def _watch_model_files() -> None:
    home = _hermes_home()
    config_path = Path(
        os.path.expanduser(os.environ.get("HERMES_CONFIG_PATH", str(home / "config.yaml")))
    )
    sessions_path = Path(
        os.path.expanduser(
            os.environ.get("HERMES_SESSIONS_JSON", str(home / "sessions" / "sessions.json"))
        )
    )
    last_sig = (_stat_sig(config_path), _stat_sig(sessions_path))
    while True:
        await asyncio.sleep(_POLL_INTERVAL_SECS)
        cur_sig = (_stat_sig(config_path), _stat_sig(sessions_path))
        if cur_sig != last_sig:
            last_sig = cur_sig
            _spawn_refresh("model")


def _ensure_watcher() -> None:
    global _WATCHER_STARTED
    if _WATCHER_STARTED:
        return
    try:
        loop = asyncio.get_running_loop()
        loop.create_task(_watch_model_files())
        _WATCHER_STARTED = True
    except RuntimeError:
        pass


async def handle(event_type: str, context: dict[str, Any]) -> None:
    if not _feature_enabled("discord_profile"):
        return
    _ensure_watcher()

    if event_type == "gateway:startup":
        return

    platform = str(context.get("platform", "") or "").lower()
    if platform and platform != "discord":
        return

    if event_type == "agent:end":
        _spawn_refresh("ctx")
    elif event_type in ("command:model", "command:reasoning"):
        # command:* fires before command execution; re-check shortly after completion.
        asyncio.create_task(_delayed_refresh("model", (1.5, 4.0)))
