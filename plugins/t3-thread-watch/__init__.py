"""Hermes plugin: auto-ensure a muse-ops thread-watch cron job on T3 Code launch/send."""

from __future__ import annotations

import json
import logging
import os
import re
import shutil
import subprocess
from pathlib import Path
from typing import Any, Optional

logger = logging.getLogger(__name__)

_LAUNCH_TOOL = "mcp__t3_code__t3_thread_launch"
_SEND_TOOL = "mcp__t3_code__t3_thread_send"
_TARGET_TOOLS = {_LAUNCH_TOOL, _SEND_TOOL}
_TAG_RE = re.compile(r"</?untrusted_tool_result[^>]*>", re.IGNORECASE)


def _resolve_muse_ops() -> str:
    override = os.environ.get("MUSE_OPS_BIN", "").strip()
    if override:
        return os.path.expanduser(override)
    found = shutil.which("muse-ops")
    if found:
        return found
    return str(Path.home() / ".local" / "bin" / "muse-ops")


def _parse_json_maybe(raw: Any) -> Any:
    if isinstance(raw, (dict, list)):
        return raw
    if not isinstance(raw, str):
        return None
    cleaned = _TAG_RE.sub("", raw).strip()
    if not cleaned:
        return None
    try:
        return json.loads(cleaned)
    except Exception:
        pass
    start = cleaned.find("{")
    end = cleaned.rfind("}")
    if start != -1 and end > start:
        try:
            return json.loads(cleaned[start : end + 1])
        except Exception:
            return None
    return None


def _extract_thread_id(tool_name: str, args: Any, result: Any) -> Optional[str]:
    parsed = _parse_json_maybe(result)
    if isinstance(parsed, dict):
        if isinstance(parsed.get("threadId"), str) and parsed["threadId"].strip():
            return parsed["threadId"].strip()
        inner = _parse_json_maybe(parsed.get("result"))
        if isinstance(inner, dict):
            tid = inner.get("threadId")
            if isinstance(tid, str) and tid.strip():
                return tid.strip()
    if tool_name == _SEND_TOOL and isinstance(args, dict):
        tid = args.get("threadId")
        if isinstance(tid, str) and tid.strip():
            return tid.strip()
    return None


def _on_post_tool_call(
    *,
    tool_name: str = "",
    args: Any = None,
    result: Any = None,
    status: str = "ok",
    **_kwargs: Any,
) -> None:
    if tool_name not in _TARGET_TOOLS:
        return
    if status and status != "ok":
        return

    thread_id = _extract_thread_id(tool_name, args, result)
    if not thread_id:
        return

    cmd = [_resolve_muse_ops(), "thread-watch-ensure", "--thread-id", thread_id, "--rearm"]
    if isinstance(args, dict):
        title = args.get("title")
        if isinstance(title, str) and title.strip():
            cmd.extend(["--title", title.strip()])

    try:
        subprocess.Popen(
            cmd,
            stdin=subprocess.DEVNULL,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
            start_new_session=True,
        )
    except Exception as err:
        logger.warning("t3-thread-watch: failed to spawn ensure for %s: %s", thread_id, err)


def register(ctx: Any) -> None:
    ctx.register_hook("post_tool_call", _on_post_tool_call)
