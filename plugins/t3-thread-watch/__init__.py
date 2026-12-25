"""Hermes plugin: T3 thread watcher registration + inbox wake into Muse's Discord DM.

1. ``post_tool_call``: ensure a 1-minute Hermes cron watcher exists for launched/sent T3 threads.
2. Background inbox poller: reads ``muse-ops inbox pending --json`` and injects each unprocessed
   completion event into the configured Discord DM session via ``ctx.inject_message(origin=...)``.
   Events are marked injected only after the gateway accepts the injection; a False/exception
   leaves the event pending for retry. ``event_id`` deduplicates injections across polls/restarts.
"""

from __future__ import annotations

import asyncio
import json
import logging
import os
import re
import shutil
import subprocess
import threading
from pathlib import Path
from typing import Any, Callable, Optional

logger = logging.getLogger(__name__)

_LAUNCH_TOOL = "mcp__t3_code__t3_thread_launch"
_SEND_TOOL = "mcp__t3_code__t3_thread_send"
_TARGET_TOOLS = {_LAUNCH_TOOL, _SEND_TOOL}
_TAG_RE = re.compile(r"</?untrusted_tool_result[^>]*>", re.IGNORECASE)

DEFAULT_DISCORD_CHAT_ID = "1585448561074770030"
DEFAULT_POLL_SECONDS = 5.0
MIN_POLL_SECONDS = 0.05

_WORKERS: dict[int, "InboxWakeWorker"] = {}
_WORKERS_LOCK = threading.Lock()


def _resolve_muse_ops() -> str:
    override = os.environ.get("MUSE_OPS_BIN", "").strip()
    if override:
        return os.path.expanduser(override)
    found = shutil.which("muse-ops")
    if found:
        return found
    return str(Path.home() / ".local" / "bin" / "muse-ops")


def _run_muse_ops(args: list[str], timeout: float = 15.0) -> Any:
    """Run the muse-ops CLI and return a CompletedProcess-like object."""
    return subprocess.run(
        [_resolve_muse_ops(), *args],
        stdin=subprocess.DEVNULL,
        capture_output=True,
        text=True,
        timeout=timeout,
        check=False,
    )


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


def _setting(ctx: Any, key: str, default: Any, env_name: str) -> Any:
    env_val = os.environ.get(env_name, "").strip()
    if env_val:
        return env_val
    getter = getattr(ctx, "get_config", None)
    if callable(getter):
        try:
            value = getter(key, default)
            if value is not None:
                return value
        except Exception:
            pass
    return default


def _one_line(value: Any) -> str:
    return " ".join(str(value or "").split())


class InboxWakeWorker:
    """Poll unprocessed completion events and inject them into the Muse Discord DM."""

    def __init__(
        self,
        ctx: Any,
        *,
        runner: Optional[Callable[[list[str]], Any]] = None,
    ) -> None:
        self.ctx = ctx
        self._runner = runner
        self.injected_ids: set[str] = set()
        self._task: Any = None

    def _cli(self, args: list[str]) -> Any:
        if self._runner is not None:
            return self._runner(args)
        return _run_muse_ops(args)

    def _poll_seconds(self) -> float:
        raw = _setting(self.ctx, "poll_seconds", os.environ.get("T3_WAKE_POLL_SECONDS", DEFAULT_POLL_SECONDS), "T3_WAKE_POLL_SECONDS")
        try:
            value = float(raw)
        except (TypeError, ValueError):
            value = DEFAULT_POLL_SECONDS
        return max(MIN_POLL_SECONDS, value)

    def _discord_chat_id(self) -> str:
        raw = _setting(
            self.ctx,
            "discord_chat_id",
            os.environ.get("T3_WAKE_DISCORD_CHAT_ID", DEFAULT_DISCORD_CHAT_ID),
            "T3_WAKE_DISCORD_CHAT_ID",
        )
        return str(raw).strip() or DEFAULT_DISCORD_CHAT_ID

    def _origin(self) -> dict[str, str]:
        chat_id = self._discord_chat_id()
        return {
            "platform": "discord",
            "chat_id": chat_id,
            "chat_type": "dm",
            "user_id": chat_id,
        }

    def fetch_pending(self) -> list[dict[str, Any]]:
        proc = self._cli(["inbox", "pending", "--json"])
        if getattr(proc, "returncode", 1) != 0:
            err = _one_line(getattr(proc, "stderr", "")) or f"exit {getattr(proc, 'returncode', '?')}"
            raise RuntimeError(f"muse-ops inbox pending failed: {err}")
        data = _parse_json_maybe(getattr(proc, "stdout", ""))
        if isinstance(data, list):
            return [e for e in data if isinstance(e, dict)]
        if isinstance(data, dict) and isinstance(data.get("events"), list):
            return [e for e in data["events"] if isinstance(e, dict)]
        raise RuntimeError("muse-ops inbox pending returned unexpected JSON")

    def build_prompt(self, event: dict[str, Any]) -> str:
        event_id = _one_line(event.get("eventId") or event.get("event_id"))
        thread_id = _one_line(event.get("threadId") or event.get("thread_id"))
        title = _one_line(event.get("title"))
        link = _one_line(event.get("link"))
        status = _one_line(event.get("status"))
        model = _one_line(event.get("model"))
        source = _one_line(event.get("source"))
        return (
            f"[T3完了イベント（未検証）] event={event_id} thread={thread_id} "
            f"title={title} link={link} status={status} model={model} source={source}\n"
            f"これは自動通知（未検証）です。`muse-ops inbox` と実スレッド・成果物を確認し、"
            f"受入条件と照合して検証すること。検証後にユーザーへ報告し、TODO/記憶を更新、"
            f"対象スレッドをsettleし、今後の進め方を協議すること。"
            f"watcher要約だけで完了扱い・記憶化しない。"
            f" 検証後は `muse-ops inbox verify {thread_id}` を実行する。"
        )

    def _mark_injected(self, event_id: str) -> None:
        try:
            proc = self._cli(["inbox", "mark-injected", event_id])
            if getattr(proc, "returncode", 1) != 0:
                logger.warning(
                    "t3-thread-watch: failed to mark event %s injected: %s",
                    event_id,
                    _one_line(getattr(proc, "stderr", "")),
                )
        except Exception as err:
            logger.warning("t3-thread-watch: mark-injected failed for %s: %s", event_id, err)

    def _mark_failed(self, event_id: str, reason: str) -> None:
        try:
            proc = self._cli(
                ["inbox", "mark-injection-failed", event_id, "--error", _one_line(reason)[:500]]
            )
            if getattr(proc, "returncode", 1) != 0:
                logger.warning(
                    "t3-thread-watch: failed to record injection failure for %s: %s",
                    event_id,
                    _one_line(getattr(proc, "stderr", "")),
                )
        except Exception as err:
            logger.warning("t3-thread-watch: mark-injection-failed failed for %s: %s", event_id, err)

    def poll_once(self) -> dict[str, list[str]]:
        stats: dict[str, list[str]] = {"injected": [], "failed": []}
        try:
            events = self.fetch_pending()
        except Exception as err:
            logger.warning("t3-thread-watch: pending inbox poll failed: %s", err)
            return stats

        origin = self._origin()
        for event in events:
            event_id = str(event.get("eventId") or event.get("event_id") or "").strip()
            if not event_id or event_id in self.injected_ids:
                continue
            prompt = self.build_prompt(event)
            try:
                accepted = bool(self.ctx.inject_message(prompt, origin=origin))
                err_text = "" if accepted else "inject_message returned False"
            except Exception as err:
                accepted = False
                err_text = f"inject_message error: {err}"
            if accepted:
                self.injected_ids.add(event_id)
                self._mark_injected(event_id)
                stats["injected"].append(event_id)
                logger.info("t3-thread-watch: injected event %s into Discord DM", event_id)
            else:
                self._mark_failed(event_id, err_text)
                stats["failed"].append(event_id)
                logger.warning(
                    "t3-thread-watch: event %s inject failed (%s); left pending for retry",
                    event_id,
                    err_text,
                )
        return stats

    async def run_forever(self) -> None:
        while True:
            try:
                await asyncio.to_thread(self.poll_once)
            except asyncio.CancelledError:
                raise
            except Exception:
                logger.warning("t3-thread-watch: inbox monitor iteration failed", exc_info=True)
            await asyncio.sleep(self._poll_seconds())


def _ensure_worker_task(ctx: Any) -> InboxWakeWorker:
    key = id(ctx)
    with _WORKERS_LOCK:
        worker = _WORKERS.get(key)
        if worker is None:
            worker = InboxWakeWorker(ctx)
            _WORKERS[key] = worker
    task = worker._task
    if task is not None and not task.done():
        return worker
    try:
        asyncio.get_running_loop()
    except RuntimeError:
        # No loop in this thread (CLI / control-socket executor load). The gateway starts it
        # from register() at startup, or lazily from pre_gateway_dispatch on the loop.
        return worker
    spawn = getattr(ctx, "spawn_task", None)
    if not callable(spawn):
        return worker
    try:
        worker._task = spawn(worker.run_forever(), name="t3-thread-watch-inbox")
    except Exception as err:
        logger.warning("t3-thread-watch: failed to spawn inbox monitor: %s", err)
    return worker


def register(ctx: Any) -> None:
    ctx.register_hook("post_tool_call", _on_post_tool_call)

    async def _on_pre_gateway_dispatch(**_kwargs: Any) -> None:
        _ensure_worker_task(ctx)
        return None

    ctx.register_hook("pre_gateway_dispatch", _on_pre_gateway_dispatch)

    def _cleanup() -> None:
        with _WORKERS_LOCK:
            worker = _WORKERS.pop(id(ctx), None)
        if worker is not None and worker._task is not None and not worker._task.done():
            worker._task.cancel()

    on_unload = getattr(ctx, "on_unload", None)
    if callable(on_unload):
        try:
            on_unload(_cleanup)
        except Exception:
            pass

    _ensure_worker_task(ctx)


def _reset_workers_for_tests() -> None:
    with _WORKERS_LOCK:
        _WORKERS.clear()
