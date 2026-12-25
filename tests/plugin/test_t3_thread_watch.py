import asyncio
import importlib.util
import json
import os
import unittest
from pathlib import Path
from types import SimpleNamespace

PLUGIN_PATH = Path(__file__).resolve().parents[2] / "plugins" / "t3-thread-watch" / "__init__.py"


def load_plugin():
    spec = importlib.util.spec_from_file_location("t3_thread_watch_under_test", PLUGIN_PATH)
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


class FakeCtx:
    def __init__(self, *, inject_results=None, config=None):
        self.hooks = {}
        self.injected = []
        self.unloaded = []
        self.config = config or {}
        self.inject_results = list(inject_results) if inject_results is not None else [True]
        self.inject_calls = 0

    def register_hook(self, name, callback):
        self.hooks.setdefault(name, []).append(callback)

    def inject_message(self, content, role="user", *, session_key=None, origin=None):
        self.inject_calls += 1
        result = self.inject_results.pop(0) if self.inject_results else True
        if isinstance(result, Exception):
            raise result
        self.injected.append({"content": content, "origin": origin, "session_key": session_key, "accepted": result})
        return result

    def get_config(self, key, default=None):
        return self.config.get(key, default)

    def on_unload(self, callback):
        self.unloaded.append(callback)

    def spawn_task(self, coro, *, name=None):
        task = asyncio.get_running_loop().create_task(coro, name=name)
        self.task = task
        return task


class FakeRunner:
    def __init__(self, events):
        self.pending = [dict(e) for e in events]
        self.commands = []
        self.fail_mark_injected = False

    def __call__(self, args):
        self.commands.append(list(args))
        if args[:3] == ["inbox", "pending", "--json"]:
            return SimpleNamespace(returncode=0, stdout=json.dumps({"events": self.pending}), stderr="")
        if args[:2] == ["inbox", "mark-injected"]:
            if self.fail_mark_injected:
                return SimpleNamespace(returncode=1, stdout="", stderr="db locked")
            event_id = args[2]
            self.pending = [e for e in self.pending if e.get("eventId") != event_id]
            return SimpleNamespace(returncode=0, stdout="{}", stderr="")
        if args[:2] == ["inbox", "mark-injection-failed"]:
            return SimpleNamespace(returncode=0, stdout="{}", stderr="")
        return SimpleNamespace(returncode=1, stdout="", stderr=f"unexpected args {args}")


def event(event_id="evt_1", thread_id="thread-1", title="案件A", link="https://example.test/t/1"):
    return {
        "eventId": event_id,
        "threadId": thread_id,
        "title": title,
        "status": "completed",
        "link": link,
        "model": "gemini-web-local/gemini-carbon-task",
        "source": "watcher",
        "state": "unprocessed",
        "injected": False,
    }


class InboxWakeWorkerTests(unittest.TestCase):
    def setUp(self):
        self.mod = load_plugin()
        self.mod._reset_workers_for_tests()

    def test_injects_unprocessed_event_with_discord_dm_origin_and_marks_injected(self):
        ctx = FakeCtx()
        runner = FakeRunner([event()])
        worker = self.mod.InboxWakeWorker(ctx, runner=runner)

        stats = worker.poll_once()
        self.assertEqual(stats["injected"], ["evt_1"])
        self.assertEqual(len(ctx.injected), 1)
        call = ctx.injected[0]
        self.assertEqual(call["origin"], {
            "platform": "discord",
            "chat_id": "1585448561074770030",
            "chat_type": "dm",
            "user_id": "1585448561074770030",
        })
        prompt = call["content"]
        self.assertIn("[T3完了イベント（未検証）]", prompt)
        self.assertIn("thread=thread-1", prompt)
        self.assertIn("title=案件A", prompt)
        self.assertIn("link=https://example.test/t/1", prompt)
        self.assertIn("watcher要約だけで完了扱い・記憶化しない", prompt)
        self.assertIn("muse-ops inbox verify thread-1", prompt)
        self.assertIn(["inbox", "mark-injected", "evt_1"], runner.commands)

        # Next poll sees no pending events and does not inject again.
        stats2 = worker.poll_once()
        self.assertEqual(stats2["injected"], [])
        self.assertEqual(len(ctx.injected), 1)

    def test_duplicate_event_id_is_injected_only_once_even_if_pending_repeats(self):
        ctx = FakeCtx(inject_results=[True, True])
        runner = FakeRunner([event("evt_dup"), event("evt_dup")])
        # Simulate mark-injected failing so the same event remains pending; local event_id guard prevents double inject.
        runner.fail_mark_injected = True
        worker = self.mod.InboxWakeWorker(ctx, runner=runner)
        stats = worker.poll_once()
        self.assertEqual(stats["injected"], ["evt_dup"])
        self.assertEqual(len(ctx.injected), 1)

        worker.poll_once()
        self.assertEqual(len(ctx.injected), 1)

    def test_false_or_exception_keeps_event_pending_and_retries(self):
        ctx = FakeCtx(inject_results=[False, RuntimeError("busy"), True])
        runner = FakeRunner([event("evt_retry")])
        worker = self.mod.InboxWakeWorker(ctx, runner=runner)

        stats1 = worker.poll_once()
        self.assertEqual(stats1["failed"], ["evt_retry"])
        self.assertEqual(stats1["injected"], [])
        self.assertIn(["inbox", "mark-injection-failed", "evt_retry", "--error", "inject_message returned False"], runner.commands)
        # event is not marked injected
        self.assertNotIn(["inbox", "mark-injected", "evt_retry"], runner.commands)
        self.assertEqual(len(runner.pending), 1)

        stats2 = worker.poll_once()
        self.assertEqual(stats2["failed"], ["evt_retry"])
        self.assertEqual(len(runner.pending), 1)
        self.assertTrue(any(c[:2] == ["inbox", "mark-injection-failed"] for c in runner.commands))

        stats3 = worker.poll_once()
        self.assertEqual(stats3["injected"], ["evt_retry"])
        self.assertEqual(stats3["failed"], [])
        self.assertIn(["inbox", "mark-injected", "evt_retry"], runner.commands)
        self.assertEqual(len(runner.pending), 0)
        self.assertEqual(ctx.inject_calls, 3)
        self.assertEqual(len(ctx.injected), 2)

    def test_pending_cli_failure_is_safe_and_does_not_inject(self):
        ctx = FakeCtx()
        worker = self.mod.InboxWakeWorker(
            ctx, runner=lambda args: SimpleNamespace(returncode=1, stdout="", stderr="muse-ops missing")
        )
        stats = worker.poll_once()
        self.assertEqual(stats, {"injected": [], "failed": []})
        self.assertEqual(ctx.injected, [])

    def test_config_override_for_chat_id_and_poll_seconds(self):
        ctx = FakeCtx(config={"discord_chat_id": "999", "poll_seconds": 1})
        worker = self.mod.InboxWakeWorker(ctx, runner=FakeRunner([]))
        self.assertEqual(worker._origin()["chat_id"], "999")
        self.assertEqual(worker._poll_seconds(), 1.0)

    def test_register_adds_hooks_and_cleanup_without_running_loop(self):
        ctx = FakeCtx()
        self.mod.register(ctx)
        self.assertIn("post_tool_call", ctx.hooks)
        self.assertIn("pre_gateway_dispatch", ctx.hooks)
        self.assertEqual(len(ctx.unloaded), 1)
        ctx.unloaded[0]()

    def test_background_monitor_starts_from_pre_gateway_dispatch_and_injects_once(self):
        async def scenario():
            ctx = FakeCtx()
            runner = FakeRunner([event("evt_bg")])
            orig_cli = self.mod._run_muse_ops
            self.mod._run_muse_ops = lambda args, timeout=15.0: runner(args)
            old_poll = os.environ.get("T3_WAKE_POLL_SECONDS")
            os.environ["T3_WAKE_POLL_SECONDS"] = "0.05"
            try:
                # gateway startup loads plugins inside the running loop: register starts the monitor
                self.mod.register(ctx)
                worker = self.mod._WORKERS[id(ctx)]
                self.assertIsNotNone(worker._task)
                # pre_gateway_dispatch is idempotent and does not spawn a second task
                hook = ctx.hooks["pre_gateway_dispatch"][0]
                self.assertIsNone(await hook())
                self.assertIs(worker._task, self.mod._WORKERS[id(ctx)]._task)
                for _ in range(40):
                    if ctx.injected:
                        break
                    await asyncio.sleep(0.05)
                self.assertEqual(len(ctx.injected), 1)
                self.assertEqual(ctx.injected[0]["origin"]["platform"], "discord")
                await asyncio.sleep(0.12)
                self.assertEqual(len(ctx.injected), 1)
                worker._task.cancel()
                try:
                    await worker._task
                except asyncio.CancelledError:
                    pass
            finally:
                self.mod._run_muse_ops = orig_cli
                if old_poll is None:
                    os.environ.pop("T3_WAKE_POLL_SECONDS", None)
                else:
                    os.environ["T3_WAKE_POLL_SECONDS"] = old_poll
                self.mod._reset_workers_for_tests()

        asyncio.run(scenario())


if __name__ == "__main__":
    unittest.main()
