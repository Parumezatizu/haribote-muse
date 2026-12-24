#!/usr/bin/env python3
"""Watch one T3 Code top-level thread and report once when its run ends.

Environment variables:
  THREAD_ID   T3 Code thread id (required)
  JOB_ID      Hermes cron job id to pause after notifying (optional)
  T3_BIN      Path to the t3 CLI (default: t3 on PATH, then common locations)
  HERMES_BIN  Path to hermes CLI (default: hermes on PATH)
  STATE_DIR   Where to keep the completion marker (default: ~/.hermes/cache)

Cron example:
  hermes cron create "every 5m" --name "t3-watch-<name>" --no-agent \
    --script t3_thread_watch.py --deliver discord:<chat_id> \
    --no-wrap-response --catch-up off --repeat 288

Silent while running or waiting for approval; prints the final assistant message +
thread link once on a terminal status, then pauses its own job.
"""
import json
import os
import shutil
import subprocess
import sys

T3_CANDIDATES = [
    os.path.expanduser("~/.local/bin/t3"),
    os.path.expanduser("~/.t3/runtime/versions/0.1.17/t3"),
]
THREAD_ID = os.environ.get("THREAD_ID", "")
JOB_ID = os.environ.get("JOB_ID", "")
T3_BIN = os.environ.get("T3_BIN") or next(
    (p for p in T3_CANDIDATES if os.path.exists(p)),
    shutil.which("t3") or "t3",
)
HERMES = os.environ.get("HERMES_BIN") or shutil.which("hermes") or "hermes"
STATE_DIR = os.path.expanduser(os.environ.get("STATE_DIR", "~/.hermes/cache"))
FINISHED = {"completed", "failed", "cancelled", "interrupted", "rolled_back"}
MAX_BODY = 4000


def main():
    if not THREAD_ID:
        return 0
    marker = os.path.join(STATE_DIR, f"t3_watch_done_{THREAD_ID}.marker")
    if os.path.exists(marker):
        return 0
    try:
        proc = subprocess.run(
            [T3_BIN, "thread", "show", THREAD_ID, "--json", "--messages", "10"],
            capture_output=True, text=True, timeout=30,
        )
        data = json.loads(proc.stdout)
    except Exception:
        return 0  # transient CLI/daemon hiccup: stay silent, retry next tick

    thread = data.get("thread") or {}
    status = str(thread.get("status") or "")
    if status not in FINISHED:
        return 0
    if thread.get("pendingRequestCount", 0) or thread.get("waitingForInput"):
        return 0

    os.makedirs(STATE_DIR, exist_ok=True)
    with open(marker, "w") as fh:  # mark before printing so a retry cannot duplicate
        fh.write(status + "\n")

    msgs = data.get("messages") or []
    assistant = [m for m in msgs if m.get("role") == "assistant" and (m.get("text") or "").strip()]
    last_text = assistant[-1]["text"].strip() if assistant else "(最終メッセージなし)"
    title = thread.get("title") or THREAD_ID
    link = thread.get("link") or ""
    icon = "✅" if status == "completed" else "⚠️"
    body = last_text if len(last_text) <= MAX_BODY else last_text[:MAX_BODY] + "\n…（続きはスレッド参照）"

    print(f"{icon} T3 Code「{title}」が終了しました（status: {status}）")
    if link:
        print(link)
    print()
    print(body)

    if JOB_ID:
        try:
            subprocess.run([HERMES, "cron", "pause", JOB_ID], capture_output=True, text=True, timeout=20)
        except Exception:
            pass
    return 0


if __name__ == "__main__":
    sys.exit(main())
