#!/usr/bin/env python3
"""Watch the local T3 Code server; print only on down/recovery transitions.

Install as a Hermes no-agent cron:
  hermes cron create "every 5m" --name "t3-service-watch" --no-agent \
    --script watch_t3_service.py --deliver discord:<chat_id> \
    --no-wrap-response --catch-up off

Env overrides: T3_SERVICE (default t3code.service), T3_HEALTH_URL
(default http://127.0.0.1:3773/), T3_WATCH_STATE (state json path).
Empty stdout means healthy/no transition and is silent in cron.
"""
import json
import os
import subprocess
import sys
import urllib.request
from datetime import datetime, timezone

SERVICE = os.environ.get("T3_SERVICE", "t3code.service")
HEALTH_URL = os.environ.get("T3_HEALTH_URL", "http://127.0.0.1:3773/")
STATE_PATH = os.path.expanduser(
    os.environ.get("T3_WATCH_STATE", "~/.hermes/cache/t3_service_watch_state.json")
)


def check():
    try:
        r = subprocess.run(
            ["systemctl", "--user", "is-active", SERVICE],
            capture_output=True, text=True, timeout=10,
        )
        service = r.stdout.strip() or "unknown"
    except Exception as exc:
        service = f"check-error: {type(exc).__name__}"
    try:
        with urllib.request.urlopen(HEALTH_URL, timeout=4) as resp:
            code = getattr(resp, "status", 200)
        http_ok = 200 <= int(code) < 400
        http = f"HTTP {code}"
    except Exception as exc:
        http_ok = False
        http = f"HTTP error: {type(exc).__name__}"
    return (service == "active" and http_ok), service, http


def read_state():
    try:
        with open(STATE_PATH, encoding="utf-8") as fh:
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
            "checkedAt": datetime.now(timezone.utc).isoformat(),
        }, fh, ensure_ascii=False, indent=2)


def main():
    healthy, service, http = check()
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
        print(f"確認: systemctl --user status {SERVICE}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
