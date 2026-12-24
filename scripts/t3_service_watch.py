#!/usr/bin/env python3
"""Watch the local T3 Code server; alert only on down/recovery transitions.

Environment:
  T3_HEALTH_URL    (default http://127.0.0.1:3773/)
  T3_SERVICE_NAME  (default t3code.service)
  STATE_PATH       (default ~/.hermes/cache/t3_service_watch_state.json)
"""
import json
import os
import subprocess
import sys
import urllib.request
from datetime import datetime, timezone

STATE_PATH = os.path.expanduser(
    os.environ.get("STATE_PATH", "~/.hermes/cache/t3_service_watch_state.json")
)
HEALTH_URL = os.environ.get("T3_HEALTH_URL", "http://127.0.0.1:3773/")
SERVICE_NAME = os.environ.get("T3_SERVICE_NAME", "t3code.service")


def now_iso():
    return datetime.now(timezone.utc).isoformat()


def is_active():
    try:
        r = subprocess.run(
            ["systemctl", "--user", "is-active", SERVICE_NAME],
            capture_output=True, text=True, timeout=10,
        )
        service = r.stdout.strip() or "unknown"
    except Exception as exc:
        service = f"check-error: {exc}"
    try:
        req = urllib.request.Request(HEALTH_URL, method="GET")
        with urllib.request.urlopen(req, timeout=4) as resp:
            code = getattr(resp, "status", 200)
        http_ok = 200 <= int(code) < 400
        http = f"HTTP {code}"
    except Exception as exc:
        http_ok = False
        http = f"HTTP error: {type(exc).__name__}"
    healthy = (service == "active") and http_ok
    return healthy, service, http


def read_state():
    try:
        with open(STATE_PATH, "r", encoding="utf-8") as fh:
            return json.load(fh)
    except Exception:
        return None


def write_state(healthy, service, http):
    os.makedirs(os.path.dirname(STATE_PATH), exist_ok=True)
    with open(STATE_PATH, "w", encoding="utf-8") as fh:
        json.dump({
            "healthy": healthy,
            "service": service,
            "http": http,
            "checkedAt": now_iso(),
        }, fh, ensure_ascii=False, indent=2)


def main():
    healthy, service, http = is_active()
    prev = read_state()
    prev_healthy = None if prev is None else bool(prev.get("healthy"))
    write_state(healthy, service, http)

    if healthy:
        if prev_healthy is False:
            print("✅ T3 Code が復旧しました")
            print(f"service={service} / {http}")
        return 0

    if prev_healthy is not False:
        print("⚠️ T3 Code がダウンしています")
        print(f"service={service} / {http}")
        print(f"確認: systemctl --user status {SERVICE_NAME} / ss -ltnp | grep 3773")
    return 0


if __name__ == "__main__":
    sys.exit(main())
