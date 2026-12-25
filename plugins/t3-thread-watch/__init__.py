"""Hermes plugin: T3 thread watcher registration + inbox wake + Discord /todo command.

1. ``post_tool_call``: ensure a 1-minute Hermes cron watcher exists for launched/sent T3 threads.
2. Background inbox poller: reads ``muse-ops inbox pending --json`` and injects each unprocessed
   event (completion, needs_approval, provider_error, etc.) into the configured Discord DM session
   via ``ctx.inject_message(origin=...)``.
   Events are marked injected only after the gateway accepts the injection; a False/exception
   leaves the event pending for retry. ``event_id`` deduplicates injections across polls/restarts.
   Discord chat/user IDs must be configured via plugin settings or environment variables; when
   unset, the poller logs an explicit warning and skips injection safely.
3. Discord ``/todo`` command: supports ``/todo``, ``/todo all``, ``/todo <project>``,
   ``/todo project:<name>``, ``/todo <project> all``, and ``/todo show <task-id>`` within 1900 chars.

Feature toggles (``~/.config/muse-ops/features.json`` or ``MUSE_OPS_FEATURES_FILE`` / plugin
setting ``features_file``) disable each piece independently:

- ``thread_watch_auto`` (depends on ``thread_watch``): ``post_tool_call`` auto-watcher registration.
- ``inbox_wake`` (depends on ``event_inbox``): background inbox poller and Discord DM wake injection.
- ``todo`` (depends on ``task_store``): Discord ``/todo`` command.

When the file is missing or unreadable all features remain enabled for backward compatibility.
"""

from __future__ import annotations

import asyncio
import json
import logging
import os
import re
import shlex
import shutil
import subprocess
import threading
from datetime import datetime
from pathlib import Path
from typing import Any, Callable, Optional

logger = logging.getLogger(__name__)

_LAUNCH_TOOL = "mcp__t3_code__t3_thread_launch"
_SEND_TOOL = "mcp__t3_code__t3_thread_send"
_TARGET_TOOLS = {_LAUNCH_TOOL, _SEND_TOOL}
_TAG_RE = re.compile(r"</?untrusted_tool_result[^>]*>", re.IGNORECASE)

DEFAULT_DISCORD_CHAT_ID = ""
DEFAULT_DISCORD_USER_ID = ""
DEFAULT_POLL_SECONDS = 5.0
MIN_POLL_SECONDS = 0.05
DISCORD_MAX_CHARS = 1900

# Keep in sync with src/features.rs. All defaults are enabled for backward compatibility.
FEATURE_DEFAULTS: dict[str, bool] = {
    "task_store": True,
    "todo": True,
    "event_inbox": True,
    "thread_watch": True,
    "thread_watch_auto": True,
    "thread_watch_gc": True,
    "inbox_wake": True,
    "error_watch": True,
    "service_watch": True,
    "verify_thread": True,
    "capacity": True,
    "stats": True,
    "discord_profile": True,
    "tailnet_forward": True,
    "sanitize_check": True,
}
FEATURE_DEPENDENCIES: dict[str, tuple[str, ...]] = {
    "todo": ("task_store",),
    "thread_watch": ("event_inbox",),
    "thread_watch_auto": ("thread_watch",),
    "thread_watch_gc": ("thread_watch",),
    "inbox_wake": ("event_inbox",),
}
PROFILE_FEATURES: dict[str, set[str]] = {
    "minimal": {"sanitize_check", "task_store"},
    "core": {
        "sanitize_check",
        "task_store",
        "todo",
        "event_inbox",
        "thread_watch",
        "thread_watch_auto",
        "thread_watch_gc",
        "inbox_wake",
        "error_watch",
        "service_watch",
        "verify_thread",
        "capacity",
        "stats",
    },
    "full": set(FEATURE_DEFAULTS),
}
DEFAULT_FEATURES_FILE = "~/.config/muse-ops/features.json"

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


def _features_file_path(ctx: Any = None) -> Path:
    raw = os.environ.get("MUSE_OPS_FEATURES_FILE", "").strip()
    if not raw and ctx is not None:
        raw = str(_setting(ctx, "features_file", "", "MUSE_OPS_FEATURES_FILE") or "").strip()
    if raw:
        return Path(os.path.expanduser(raw))
    return Path(os.path.expanduser(DEFAULT_FEATURES_FILE))


def _load_feature_flags(ctx: Any = None) -> dict[str, bool]:
    flags = dict(FEATURE_DEFAULTS)
    path = _features_file_path(ctx)
    data: Any = None
    if path.exists():
        try:
            data = json.loads(path.read_text(encoding="utf-8"))
        except Exception as err:
            logger.warning(
                "t3-thread-watch: failed to read features file %s: %s; assuming all features enabled",
                path,
                err,
            )
            return flags
    if isinstance(data, dict):
        profile = str(data.get("profile") or "").strip()
        features_obj = data.get("features")
        if profile in PROFILE_FEATURES and (
            not isinstance(features_obj, dict) or not features_obj
        ):
            allowed = PROFILE_FEATURES[profile]
            for fid in FEATURE_DEFAULTS:
                flags[fid] = fid in allowed
        if isinstance(features_obj, dict):
            for fid in FEATURE_DEFAULTS:
                if fid in features_obj:
                    flags[fid] = bool(features_obj[fid])
    return flags


def _effective_feature_enabled(flags: dict[str, bool], feature_id: str) -> bool:
    if not flags.get(feature_id, False):
        return False
    for dep in FEATURE_DEPENDENCIES.get(feature_id, ()):
        if not _effective_feature_enabled(flags, dep):
            return False
    return True


def _feature_enabled(ctx: Any, feature_id: str) -> bool:
    flags = _load_feature_flags(ctx)
    return _effective_feature_enabled(flags, feature_id)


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


def _short_text(value: Any, limit: int) -> str:
    text = " ".join(str(value or "").split())
    if len(text) <= limit:
        return text
    return text[: limit - 1] + "…"


def _cap_discord_message(text: str, limit: int = DISCORD_MAX_CHARS) -> str:
    message = text.strip()
    if len(message) <= limit:
        return message
    suffix = "\n…（以下省略）"
    keep = max(0, limit - len(suffix))
    return message[:keep].rstrip() + suffix


def _parse_todo_args(raw_args: str) -> dict[str, Any]:
    raw = (raw_args or "").strip()
    if not raw:
        return {"mode": "list", "all": False, "project": None, "task_id": None}
    try:
        tokens = shlex.split(raw)
    except ValueError:
        tokens = raw.split()
    if not tokens:
        return {"mode": "list", "all": False, "project": None, "task_id": None}

    if tokens[0].lower() == "show":
        task_id = tokens[1].strip() if len(tokens) > 1 else ""
        return {"mode": "show", "all": False, "project": None, "task_id": task_id}

    show_all = False
    project_parts: list[str] = []
    idx = 0
    while idx < len(tokens):
        tok = tokens[idx]
        lower = tok.lower()
        if lower in ("all", "--all", "-a"):
            show_all = True
        elif lower in ("--project", "-p") and idx + 1 < len(tokens):
            project_parts.append(tokens[idx + 1])
            idx += 1
        elif lower.startswith("project:"):
            val = tok.split(":", 1)[1].strip()
            if val:
                project_parts.append(val)
        elif lower.startswith("--project="):
            val = tok.split("=", 1)[1].strip()
            if val:
                project_parts.append(val)
        else:
            project_parts.append(tok)
        idx += 1

    project = " ".join(p.strip() for p in project_parts if p.strip()) or None
    return {"mode": "list", "all": show_all, "project": project, "task_id": None}


def _acceptance_badge(item: dict[str, Any]) -> str:
    prog = item.get("acceptanceProgress")
    if isinstance(prog, dict):
        total = int(prog.get("total") or 0)
        passed = int(prog.get("passed") or 0)
        failed = int(prog.get("failed") or 0)
        blocked = int(prog.get("blocked") or 0)
        if total > 0:
            extra = []
            if failed > 0:
                extra.append(f"fail:{failed}")
            if blocked > 0:
                extra.append(f"blocked:{blocked}")
            detail = f"({','.join(extra)})" if extra else ""
            return f" `受入{passed}/{total}{detail}`"
    acc = item.get("acceptance")
    if isinstance(acc, list) and acc:
        total = len(acc)
        passed = sum(1 for a in acc if isinstance(a, dict) and a.get("status") == "pass")
        failed = sum(1 for a in acc if isinstance(a, dict) and a.get("status") == "fail")
        blocked = sum(1 for a in acc if isinstance(a, dict) and a.get("status") == "blocked")
        extra = []
        if failed > 0:
            extra.append(f"fail:{failed}")
        if blocked > 0:
            extra.append(f"blocked:{blocked}")
        detail = f"({','.join(extra)})" if extra else ""
        return f" `受入{passed}/{total}{detail}`"
    return ""


def _constraints_badge(item: dict[str, Any], limit: int = 32) -> str:
    raw = item.get("constraints")
    if not isinstance(raw, list):
        return ""
    cleaned = [_short_text(c, 20) for c in raw if str(c or "").strip()]
    if not cleaned:
        return ""
    joined = _short_text("/".join(cleaned), limit)
    return f" `制約:{joined}`"


def _warning_badges(item: dict[str, Any]) -> str:
    badges: list[str] = []
    status = str(item.get("status") or "").lower()
    if item.get("inboxState") == "unprocessed":
        if status == "needs_approval":
            badges.append("`承認待ち・未検証`")
        elif status == "provider_error":
            badges.append("`エラー検知・未検証`")
        else:
            badges.append("`未検証`")
    if status == "blocked":
        badges.append("`⛔BLOCKED`")
    if item.get("stale"):
        badges.append("`⚠️STALE`")
    if item.get("archiveCandidate"):
        badges.append("`ARCHIVE候補`")
    if item.get("archived"):
        badges.append("`ARCHIVED`")
    if item.get("waitingForInput") and status != "needs_approval":
        badges.append("`入力/承認待ち`")
    bg = item.get("pendingBackgroundTasks")
    if isinstance(bg, int) and bg > 0:
        badges.append(f"`subagents:{bg}`")
    if not badges:
        return ""
    return " " + " ".join(badges)


def _render_todo_show(
    task_id: str,
    run_cli: Callable[[list[str], float], Any],
) -> str:
    if not task_id:
        return "⚠️ 使い方: `/todo show <task-id>`"
    try:
        proc = run_cli(["task", "show", task_id, "--json"], 20.0)
    except Exception as err:
        return f"⚠️ タスク取得失敗: {_short_text(err, 200)}"
    if getattr(proc, "returncode", 1) != 0:
        err = _short_text(getattr(proc, "stderr", ""), 300) or f"exit {getattr(proc, 'returncode', '?')}"
        return f"⚠️ タスク取得失敗: {err}"
    task = _parse_json_maybe(getattr(proc, "stdout", ""))
    if not isinstance(task, dict):
        return "⚠️ タスク取得失敗: JSONを解釈できませんでした"

    tid = _short_text(task.get("id") or task_id, 60)
    title = _short_text(task.get("title") or "(no title)", 100)
    project = _short_text(task.get("project") or "general", 30)
    status = _short_text(task.get("status") or "unknown", 24)
    model = _short_text(task.get("model") or "", 40)
    updated_at = _short_text(task.get("updatedAt") or "-", 32)

    flags: list[str] = []
    if status.lower() == "blocked":
        flags.append("⛔BLOCKED")
    if task.get("stale"):
        days = task.get("staleAfterDaysEffective") or task.get("staleAfterDays") or 14
        flags.append(f"⚠️STALE(>={days}日)")
    if task.get("archived"):
        flags.append("ARCHIVED")
    if task.get("archiveCandidate"):
        flags.append("ARCHIVE候補(>30日)")
    flag_str = f" ({' / '.join(flags)})" if flags else ""

    lines: list[str] = [
        f"📋 **Task詳細**: **{title}** (`{tid}`)",
        f"Project: `{project}` / Status: `{status}`{flag_str}",
        f"Updated: `{updated_at}`" + (f" / Model: `{model}`" if model else ""),
    ]

    links = [str(x).strip() for x in (task.get("links") or []) if str(x or "").strip()]
    if links:
        lines.append(f"Link: <{links[0]}>")
    threads = [str(x).strip() for x in (task.get("threadIds") or []) if str(x or "").strip()]
    if threads:
        lines.append(f"Threads: `{_short_text(', '.join(threads), 120)}`")

    constraints = [str(c).strip() for c in (task.get("constraints") or []) if str(c or "").strip()]
    lines.append("")
    lines.append(f"🚫 **制約・禁止事項** ({len(constraints)})")
    if constraints:
        for c in constraints[:8]:
            lines.append(f"• {_short_text(c, 100)}")
        if len(constraints) > 8:
            lines.append(f"…他 {len(constraints) - 8} 件")
    else:
        lines.append("（なし）")

    acceptance = [a for a in (task.get("acceptance") or []) if isinstance(a, dict)]
    passed = sum(1 for a in acceptance if a.get("status") == "pass")
    lines.append("")
    lines.append(
        f"✅ **受入条件** ({passed}/{len(acceptance)} pass)"
        if acceptance
        else "✅ **受入条件** (0)"
    )
    if acceptance:
        for a in acceptance[:10]:
            aid = _short_text(a.get("id") or "ac", 16)
            ast = _short_text(a.get("status") or "pending", 12)
            atext = _short_text(a.get("text") or "", 90)
            lines.append(f"• `[{ast}]` `{aid}` {atext}")
        if len(acceptance) > 10:
            lines.append(f"…他 {len(acceptance) - 10} 件")
    else:
        lines.append("（なし）")

    note = _short_text(task.get("note") or "", 180)
    if note:
        lines.append("")
        lines.append(f"📝 Note: {note}")

    artifacts = [a for a in (task.get("artifacts") or []) if isinstance(a, dict)]
    if artifacts:
        latest = artifacts[-1]
        apath = _short_text(latest.get("path") or "", 80)
        averdict = _short_text(latest.get("verdict") or "", 16)
        lines.append(f"🔎 最新証跡 ({len(artifacts)}件): `[{averdict}]` `{apath}`")

    return _cap_discord_message("\n".join(lines))


def _todo_command(
    raw_args: str = "",
    *,
    runner: Optional[Callable[[list[str]], Any]] = None,
    feature_ctx: Any = None,
) -> str:
    """Discord ``/todo``: compact live dashboard or task detail from ``muse-ops``."""
    if not _feature_enabled(feature_ctx, "todo"):
        return "⚠️ `/todo` は機能設定で無効化されています（有効化: `muse-ops features enable todo`）。"

    def run_cli(cli_args: list[str], timeout: float = 20.0) -> Any:
        if runner is not None:
            return runner(cli_args)
        return _run_muse_ops(cli_args, timeout=timeout)

    parsed = _parse_todo_args(raw_args)
    if parsed["mode"] == "show":
        return _render_todo_show(parsed["task_id"] or "", run_cli)

    cli_args = ["todo", "--json"]
    if parsed["all"]:
        cli_args.append("--all")
    if parsed["project"]:
        cli_args.extend(["--project", parsed["project"]])

    try:
        proc = run_cli(cli_args, 20.0)
    except Exception as err:
        return f"⚠️ TODO取得失敗: {_short_text(err, 200)}"
    if getattr(proc, "returncode", 1) != 0:
        err = _short_text(getattr(proc, "stderr", ""), 300) or f"exit {getattr(proc, 'returncode', '?')}"
        return f"⚠️ TODO取得失敗: {err}"
    data = _parse_json_maybe(getattr(proc, "stdout", ""))
    if not isinstance(data, dict):
        return "⚠️ TODO取得失敗: JSONを解釈できませんでした"

    items = [item for item in (data.get("items") or []) if isinstance(item, dict)]
    running = [item for item in items if item.get("group") == "running"]
    inbox = [
        item for item in items
        if item.get("source") == "inbox" and item.get("inboxState") == "unprocessed"
    ]
    review = sorted(
        [
            item for item in items
            if item.get("group") == "review" and item.get("source") != "inbox"
        ],
        key=lambda item: str(item.get("updatedAt") or ""),
        reverse=True,
    )
    waiting = [
        item for item in items
        if item.get("group") in ("waiting", "blocked", "backlog")
    ]
    done = [item for item in items if item.get("group") == "done"]

    def fmt(item: dict[str, Any]) -> str:
        title = _short_text(item.get("title") or "(no title)", 54)
        project = _short_text(item.get("project") or "", 18)
        prefix = f"[{project}] " if project and project != "No project" else ""
        link = str(item.get("link") or "").strip()
        suffix = f" <{link}>" if link else ""
        warns = _warning_badges(item)
        acc = _acceptance_badge(item)
        cons = _constraints_badge(item)
        return f"• {prefix}**{title}**{warns}{acc}{cons}{suffix}"

    def block(title: str, entries: list[dict[str, Any]], limit: Optional[int] = None) -> list[str]:
        lines = [title]
        if not entries:
            lines.append("（なし）")
            return lines
        shown = entries if limit is None else entries[:limit]
        lines.extend(fmt(item) for item in shown)
        if limit is not None and len(entries) > limit:
            lines.append(f"…他 {len(entries) - limit} 件")
        return lines

    t3 = data.get("t3") if isinstance(data.get("t3"), dict) else {}
    inbox_counts = data.get("inbox") if isinstance(data.get("inbox"), dict) else {}
    filter_tags: list[str] = []
    if parsed["project"]:
        filter_tags.append(f"project={_short_text(parsed['project'], 24)}")
    if parsed["all"]:
        filter_tags.append("all")
    filter_suffix = f" ({', '.join(filter_tags)})" if filter_tags else ""

    stale_count = sum(1 for item in items if item.get("stale"))
    blocked_count = sum(1 for item in items if str(item.get("status") or "").lower() == "blocked")

    lines: list[str] = [
        f"🧭 **Muse TODO**{filter_suffix} `{datetime.now().astimezone().strftime('%m/%d %H:%M')} JST`",
        f"T3: `{t3.get('source', '?')}` / {t3.get('threadCount', '?')} threads / "
        f"実行中 {len(running)} / 要確認 {len(review)}",
        f"Inbox: 未処理 {inbox_counts.get('unprocessed', 0)} / "
        f"検証済み {inbox_counts.get('verified', 0)} / 却下 {inbox_counts.get('dismissed', 0)}",
    ]
    if stale_count or blocked_count:
        warn_parts = []
        if blocked_count:
            warn_parts.append(f"⛔BLOCKED {blocked_count}件")
        if stale_count:
            warn_parts.append(f"⚠️STALE {stale_count}件")
        lines.append(f"注意: {' / '.join(warn_parts)}")
    lines.append("")

    section_limit = 8 if parsed["all"] else None
    lines += block(f"⚠️ **未検証イベント** ({len(inbox)})", inbox, limit=section_limit)
    lines.append("")
    lines += block(f"🏃 **実行中** ({len(running)})", running, limit=section_limit)
    lines.append("")
    lines += block(f"👀 **要確認（新しい順・上位5件）** ({len(review)})", review, limit=5)
    if waiting or done:
        lines.append("")
        if waiting:
            lines += block(f"⏳ **待ち・ブロック / 未着手** ({len(waiting)})", waiting, limit=5)
        if done:
            if parsed["all"]:
                lines += block(f"✅ **完了 / アーカイブ** ({len(done)})", done, limit=5)
            else:
                lines.append(f"✅ 完了 {len(done)}件")

    return _cap_discord_message("\n".join(lines))


def _on_post_tool_call(
    *,
    tool_name: str = "",
    args: Any = None,
    result: Any = None,
    status: str = "ok",
    feature_ctx: Any = None,
    **_kwargs: Any,
) -> None:
    if not _feature_enabled(feature_ctx, "thread_watch_auto"):
        return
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
            value = getter(key, None)
            if value is not None and str(value).strip() != "":
                return value
        except Exception:
            pass
        try:
            nested = getter("settings", None)
            if isinstance(nested, dict) and nested.get(key) is not None:
                val = nested.get(key)
                if str(val).strip() != "":
                    return val
        except Exception:
            pass
    return default


def _one_line(value: Any) -> str:
    return " ".join(str(value or "").split())


class InboxWakeWorker:
    """Poll unprocessed inbox events and inject them into the Muse Discord DM."""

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
        self._warned_missing_config = False

    def _cli(self, args: list[str]) -> Any:
        if self._runner is not None:
            return self._runner(args)
        return _run_muse_ops(args)

    def _poll_seconds(self) -> float:
        raw = _setting(
            self.ctx,
            "poll_seconds",
            DEFAULT_POLL_SECONDS,
            "T3_WAKE_POLL_SECONDS",
        )
        try:
            value = float(raw)
        except (TypeError, ValueError):
            value = DEFAULT_POLL_SECONDS
        return max(MIN_POLL_SECONDS, value)

    def _discord_chat_id(self) -> str:
        raw = _setting(
            self.ctx,
            "discord_chat_id",
            DEFAULT_DISCORD_CHAT_ID,
            "T3_WAKE_DISCORD_CHAT_ID",
        )
        return str(raw or "").strip()

    def _discord_user_id(self) -> str:
        raw = _setting(
            self.ctx,
            "discord_user_id",
            DEFAULT_DISCORD_USER_ID,
            "T3_WAKE_DISCORD_USER_ID",
        )
        return str(raw or "").strip()

    def _origin(self) -> Optional[dict[str, str]]:
        chat_id = self._discord_chat_id()
        user_id = self._discord_user_id()
        if not chat_id or not user_id:
            return None
        return {
            "platform": "discord",
            "chat_id": chat_id,
            "chat_type": "dm",
            "user_id": user_id,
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
        summary = _short_text(event.get("summary") or "", 400)

        if status == "needs_approval":
            detail = f"\n詳細: {summary}" if summary else ""
            return (
                f"[T3承認・入力待ちイベント（未検証）] event={event_id} thread={thread_id} "
                f"title={title} link={link} status={status} model={model} source={source}{detail}\n"
                f"T3スレッドが承認待ちまたは質問回答待ち（waitingForInput / pendingRequestCount > 0）で停止しています。"
                f"`t3_pending_request` および T3 UI URL（{link or thread_id}）を確認し、ユーザーへ即座に通知・判断を仰ぐこと。"
                f"対応完了後は `muse-ops inbox verify {thread_id}` または `dismiss` で整理する。"
            )

        if source == "error-watch" or status == "provider_error":
            detail = f"\nエラー概要: {summary}" if summary else ""
            return (
                f"[T3エラー検知イベント（未検証）] event={event_id} thread={thread_id} "
                f"title={title} link={link} status={status} model={model} source={source}{detail}\n"
                f"providerエラー（503/502/429等）が検知されました。実スレッドとworktree状態を確認し、"
                f"必要に応じてユーザーへの報告、リトライ待機、またはモデル切替（`t3_thread_configure`）を検討すること。"
                f"確認後は `muse-ops inbox verify {thread_id}` または `dismiss` を実行する。"
            )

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
        if not _feature_enabled(self.ctx, "inbox_wake"):
            return stats
        origin = self._origin()
        if origin is None:
            missing: list[str] = []
            if not self._discord_chat_id():
                missing.append("discord_chat_id / T3_WAKE_DISCORD_CHAT_ID")
            if not self._discord_user_id():
                missing.append("discord_user_id / T3_WAKE_DISCORD_USER_ID")
            if not self._warned_missing_config:
                logger.warning(
                    "t3-thread-watch: Discord wake target not configured (%s); skipping inbox wake poll",
                    ", ".join(missing),
                )
                self._warned_missing_config = True
            return stats
        self._warned_missing_config = False

        try:
            events = self.fetch_pending()
        except Exception as err:
            logger.warning("t3-thread-watch: pending inbox poll failed: %s", err)
            return stats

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
    auto_watch_enabled = _feature_enabled(ctx, "thread_watch_auto")
    todo_enabled = _feature_enabled(ctx, "todo")
    inbox_wake_enabled = _feature_enabled(ctx, "inbox_wake")

    if auto_watch_enabled:
        def _post_tool_call_hook(**kwargs: Any) -> None:
            if not _feature_enabled(ctx, "thread_watch_auto"):
                return
            _on_post_tool_call(feature_ctx=ctx, **kwargs)

        ctx.register_hook("post_tool_call", _post_tool_call_hook)

    register_command = getattr(ctx, "register_command", None)
    if todo_enabled and callable(register_command):
        def _todo_callback(raw_args: str = "") -> str:
            return _todo_command(raw_args, feature_ctx=ctx)

        try:
            register_command(
                "todo",
                _todo_callback,
                description="Museの抱えているタスク一覧を表示（引数: all / <project> / show <id>）",
                busy_policy="dispatch",
            )
        except Exception as err:
            logger.warning("t3-thread-watch: failed to register /todo command: %s", err)

    if inbox_wake_enabled:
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

    if inbox_wake_enabled:
        _ensure_worker_task(ctx)
    logger.info(
        "t3-thread-watch: registered (thread_watch_auto=%s, todo=%s, inbox_wake=%s)",
        auto_watch_enabled,
        todo_enabled,
        inbox_wake_enabled,
    )


def _reset_workers_for_tests() -> None:
    with _WORKERS_LOCK:
        _WORKERS.clear()
