#!/usr/bin/env python3
"""Tailnet-only TCP forwarder template.

Listens ONLY on the addresses given in FORWARD_LISTEN_HOSTS (typically this
machine's Tailscale IPs) and forwards each port to FORWARD_TARGET_HOST
(default 127.0.0.1). LAN addresses remain closed.

Environment:
  FORWARD_LISTEN_HOSTS  Comma-separated listen addresses (required)
  FORWARD_PORTS         Comma-separated ports (default: 3773,18796)
  FORWARD_TARGET_HOST   Target host (default: 127.0.0.1)

Example:
  FORWARD_LISTEN_HOSTS=100.x.y.z,fd7a:... FORWARD_PORTS=3773 \
    python3 t3_tailnet_forward.py
"""
import asyncio
import os
import sys


def csv(name, default=""):
    return [x.strip() for x in os.environ.get(name, default).split(",") if x.strip()]


LISTEN_HOSTS = csv("FORWARD_LISTEN_HOSTS")
PORTS = [int(p) for p in csv("FORWARD_PORTS", "3773,18796")]
TARGET_HOST = os.environ.get("FORWARD_TARGET_HOST", "127.0.0.1")


async def pipe(reader: asyncio.StreamReader, writer: asyncio.StreamWriter) -> None:
    try:
        while True:
            data = await reader.read(65536)
            if not data:
                break
            writer.write(data)
            await writer.drain()
    except Exception:
        pass
    finally:
        try:
            writer.close()
        except Exception:
            pass


async def make_handler(target_port: int):
    async def handle(client_r: asyncio.StreamReader, client_w: asyncio.StreamWriter) -> None:
        try:
            target_r, target_w = await asyncio.open_connection(TARGET_HOST, target_port)
        except Exception as exc:
            print(f"upstream {TARGET_HOST}:{target_port} connect failed: {exc}", file=sys.stderr, flush=True)
            client_w.close()
            return
        await asyncio.gather(pipe(client_r, target_w), pipe(target_r, client_w), return_exceptions=True)

    return handle


async def main() -> None:
    if not LISTEN_HOSTS:
        print("FORWARD_LISTEN_HOSTS is required", file=sys.stderr)
        raise SystemExit(2)
    servers = []
    for port in PORTS:
        handler = await make_handler(port)
        for host in LISTEN_HOSTS:
            try:
                server = await asyncio.start_server(handler, host, port, reuse_address=True)
                servers.append(server)
                print(f"listening on {host}:{port}", flush=True)
            except Exception as exc:
                print(f"bind failed on {host}:{port}: {exc}", file=sys.stderr, flush=True)
    if not servers:
        raise SystemExit(1)
    await asyncio.gather(*(s.serve_forever() for s in servers))


if __name__ == "__main__":
    asyncio.run(main())
