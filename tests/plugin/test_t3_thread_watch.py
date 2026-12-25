import asyncio
import importlib.util
import json
import os
import tempfile
import unittest
from pathlib import Path
from types import SimpleNamespace
from unittest import mock

PLUGIN_PATH = Path(__file__).resolve().parents[2] / "plugins" / "t3-thread-watch" / "__init__.py"


def load_plugin():
    spec = importlib.util.spec_from_file_location("t3_thread_watch_under_test", PLUGIN_PATH)
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


DEFAULT_TEST_CONFIG = {
    "discord_chat_id": "chat-placeholder-1",
    "discord_user_id": "user-placeholder-1",
}


class FakeCtx:
    def __init__(self, *, inject_results=None, config=None):
        self.hooks = {}
        self.commands = {}
        self.injected = []
        self.unloaded = []
        self.config = dict(DEFAULT_TEST_CONFIG) if config is None else dict(config)
        self.inject_results = list(inject_results) if inject_results is not None else [True]
        self.inject_calls = 0

    def register_hook(self, name, callback):
        self.hooks.setdefault(name, []).append(callback)

    def register_command(self, name, callback, **meta):
        self.commands[name] = {"callback": callback, "meta": meta}

    def inject_message(self, content, role="user", *, session_key=None, origin=None):
        self.inject_calls += 1
        result = self.inject_results.pop(0) if self.inject_results else True
        if isinstance(result, Exception):
            raise result
        self.injected.append(
            {"content": content, "origin": origin, "session_key": session_key, "accepted": result}
        )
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
    def __init__(self, events=None, *, todo_payload=None, task_show_payload=None):
        self.pending = [dict(e) for e in (events or [])]
        self.commands = []
        self.fail_mark_injected = False
        self.todo_payload = todo_payload
        self.task_show_payload = task_show_payload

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
        if args and args[0] == "todo":
            payload = self.todo_payload if self.todo_payload is not None else {"items": [], "t3": {}, "inbox": {}}
            return SimpleNamespace(returncode=0, stdout=json.dumps(payload), stderr="")
        if args[:2] == ["task", "show"]:
            if self.task_show_payload is None:
                return SimpleNamespace(returncode=1, stdout="", stderr="task not found")
            return SimpleNamespace(returncode=0, stdout=json.dumps(self.task_show_payload), stderr="")
        return SimpleNamespace(returncode=1, stdout="", stderr=f"unexpected args {args}")


def event(
    event_id="evt_1",
    thread_id="thread-1",
    title="案件A",
    link="https://example.test/t/1",
    status="completed",
    source="watcher",
    summary=None,
):
    payload = {
        "eventId": event_id,
        "threadId": thread_id,
        "title": title,
        "status": status,
        "link": link,
        "model": "gemini-web-local/gemini-carbon-task",
        "source": source,
        "state": "unprocessed",
        "injected": False,
    }
    if summary is not None:
        payload["summary"] = summary
    return payload


class InboxWakeWorkerTests(unittest.TestCase):
    def setUp(self):
        self.mod = load_plugin()
        self.mod._reset_workers_for_tests()
        self._saved_env = {
            k: os.environ.pop(k, None)
            for k in (
                "T3_WAKE_DISCORD_CHAT_ID",
                "T3_WAKE_DISCORD_USER_ID",
                "T3_WAKE_POLL_SECONDS",
                "MUSE_OPS_FEATURES_FILE",
            )
        }
        self._tmp = tempfile.TemporaryDirectory()
        self._saved_env["MUSE_OPS_FEATURES_FILE"] = None
        os.environ["MUSE_OPS_FEATURES_FILE"] = str(
            Path(self._tmp.name) / "missing-features.json"
        )

    def tearDown(self):
        self.mod._reset_workers_for_tests()
        self._tmp.cleanup()
        for k, val in self._saved_env.items():
            if val is None:
                os.environ.pop(k, None)
            else:
                os.environ[k] = val

    def test_defaults_contain_no_hardcoded_discord_ids_and_skip_with_warning_when_unset(self):
        self.assertEqual(self.mod.DEFAULT_DISCORD_CHAT_ID, "")
        self.assertEqual(self.mod.DEFAULT_DISCORD_USER_ID, "")

        ctx = FakeCtx(config={})
        runner = FakeRunner([event("evt_unconf")])
        worker = self.mod.InboxWakeWorker(ctx, runner=runner)

        with self.assertLogs(self.mod.logger, level="WARNING") as logs:
            stats = worker.poll_once()
        self.assertEqual(stats, {"injected": [], "failed": []})
        self.assertEqual(ctx.injected, [])
        self.assertEqual(runner.commands, [])
        self.assertTrue(any("not configured" in line for line in logs.output))

    def test_injects_unprocessed_event_with_discord_dm_origin_and_marks_injected(self):
        ctx = FakeCtx()
        runner = FakeRunner([event()])
        worker = self.mod.InboxWakeWorker(ctx, runner=runner)

        stats = worker.poll_once()
        self.assertEqual(stats["injected"], ["evt_1"])
        self.assertEqual(len(ctx.injected), 1)
        call = ctx.injected[0]
        self.assertEqual(
            call["origin"],
            {
                "platform": "discord",
                "chat_id": "chat-placeholder-1",
                "chat_type": "dm",
                "user_id": "user-placeholder-1",
            },
        )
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

    def test_needs_approval_and_provider_error_events_use_dedicated_wake_prompts(self):
        ctx = FakeCtx(inject_results=[True, True])
        runner = FakeRunner(
            [
                event(
                    "evt_wait",
                    "thread-wait",
                    "Approval Needed",
                    status="needs_approval",
                    source="watcher",
                    summary="pendingRequestCount=1",
                ),
                event(
                    "evt_503",
                    "thread-503",
                    "Provider 503",
                    status="provider_error",
                    source="error-watch",
                    summary="HTTP 503 Service Unavailable",
                ),
            ]
        )
        worker = self.mod.InboxWakeWorker(ctx, runner=runner)
        stats = worker.poll_once()
        self.assertEqual(stats["injected"], ["evt_wait", "evt_503"])
        self.assertIn("[T3承認・入力待ちイベント（未検証）]", ctx.injected[0]["content"])
        self.assertIn("pendingRequestCount=1", ctx.injected[0]["content"])
        self.assertIn("[T3エラー検知イベント（未検証）]", ctx.injected[1]["content"])
        self.assertIn("HTTP 503 Service Unavailable", ctx.injected[1]["content"])

    def test_duplicate_event_id_is_injected_only_once_even_if_pending_repeats(self):
        ctx = FakeCtx(inject_results=[True, True])
        runner = FakeRunner([event("evt_dup"), event("evt_dup")])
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
        self.assertIn(
            ["inbox", "mark-injection-failed", "evt_retry", "--error", "inject_message returned False"],
            runner.commands,
        )
        self.assertNotIn(["inbox", "mark-injected", "evt_retry"], runner.commands)
        self.assertEqual(len(runner.pending), 1)

        stats2 = worker.poll_once()
        self.assertEqual(stats2["failed"], ["evt_retry"])
        self.assertEqual(len(runner.pending), 1)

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
            ctx,
            runner=lambda args: SimpleNamespace(returncode=1, stdout="", stderr="muse-ops missing"),
        )
        stats = worker.poll_once()
        self.assertEqual(stats, {"injected": [], "failed": []})
        self.assertEqual(ctx.injected, [])

    def test_config_override_and_nested_settings_for_chat_user_and_poll_seconds(self):
        ctx = FakeCtx(
            config={
                "settings": {
                    "discord_chat_id": "chat-nested",
                    "discord_user_id": "user-nested",
                    "poll_seconds": 1,
                }
            }
        )
        worker = self.mod.InboxWakeWorker(ctx, runner=FakeRunner([]))
        self.assertEqual(worker._origin()["chat_id"], "chat-nested")
        self.assertEqual(worker._origin()["user_id"], "user-nested")
        self.assertEqual(worker._poll_seconds(), 1.0)

    def test_register_adds_hooks_and_todo_command_and_cleanup_without_running_loop(self):
        ctx = FakeCtx()
        self.mod.register(ctx)
        self.assertIn("post_tool_call", ctx.hooks)
        self.assertIn("pre_gateway_dispatch", ctx.hooks)
        self.assertIn("todo", ctx.commands)
        self.assertEqual(len(ctx.unloaded), 1)
        ctx.unloaded[0]()

    def test_todo_command_no_args_project_all_show_and_1900_char_cap(self):
        dashboard = {
            "t3": {"source": "sqlite", "threadCount": 4},
            "inbox": {"unprocessed": 1, "verified": 2, "dismissed": 0},
            "items": [
                {
                    "source": "inbox",
                    "id": "t-inbox",
                    "project": "haribote-muse",
                    "title": "P0 integration",
                    "status": "completed",
                    "group": "review",
                    "inboxState": "unprocessed",
                    "link": "https://example.test/t/inbox",
                    "constraints": ["Windows禁止", "pushしない"],
                    "acceptanceProgress": {"total": 4, "passed": 2, "failed": 0, "blocked": 1, "pending": 1},
                },
                {
                    "source": "task",
                    "id": "task-1",
                    "project": "fuwarig",
                    "title": "Linux build verification",
                    "status": "blocked",
                    "group": "waiting",
                    "stale": True,
                    "constraints": ["Windows禁止"],
                    "acceptanceProgress": {"total": 3, "passed": 1, "failed": 1, "blocked": 0, "pending": 1},
                },
                {
                    "source": "task",
                    "id": "task-done",
                    "project": "haribote-muse",
                    "title": "Old done task",
                    "status": "done",
                    "group": "done",
                },
            ],
        }
        task_detail = {
            "id": "task-1",
            "title": "Linux build verification",
            "project": "fuwarig",
            "status": "blocked",
            "stale": True,
            "staleAfterDaysEffective": 14,
            "updatedAt": "2026-12-01T00:00:00Z",
            "model": "deepseek-v4.1-flash",
            "links": ["https://example.test/t/task-1"],
            "threadIds": ["mcp:launch:abc"],
            "constraints": ["Windows禁止", "Linux上のみ"],
            "acceptance": [
                {"id": "ac-1", "status": "pass", "text": "cargo test 全パス"},
                {"id": "ac-2", "status": "fail", "text": "実機検証"},
            ],
            "note": "ライセンス確認待ち",
            "artifacts": [{"verdict": "pass", "path": "/tmp/out.log"}],
        }
        runner = FakeRunner([], todo_payload=dashboard, task_show_payload=task_detail)

        # 1) No args (backward-compatible overview + task_store badges)
        out_default = self.mod._todo_command("", runner=runner)
        self.assertEqual(runner.commands[-1], ["todo", "--json"])
        self.assertIn("🧭 **Muse TODO**", out_default)
        self.assertIn("受入2/4(blocked:1)", out_default)
        self.assertIn("制約:Windows禁止/pushしない", out_default)
        self.assertIn("⛔BLOCKED", out_default)
        self.assertIn("⚠️STALE", out_default)
        self.assertIn("✅ 完了 1件", out_default)
        self.assertLessEqual(len(out_default), 1900)

        # 2) Project filter + all flag
        out_proj = self.mod._todo_command("project:haribote-muse all", runner=runner)
        self.assertEqual(runner.commands[-1], ["todo", "--json", "--all", "--project", "haribote-muse"])
        self.assertIn("project=haribote-muse, all", out_proj)
        self.assertIn("✅ **完了 / アーカイブ**", out_proj)

        # 3) Positional project argument
        self.mod._todo_command("fuwarig", runner=runner)
        self.assertEqual(runner.commands[-1], ["todo", "--json", "--project", "fuwarig"])

        # 4) show <id>
        out_show = self.mod._todo_command("show task-1", runner=runner)
        self.assertEqual(runner.commands[-1], ["task", "show", "task-1", "--json"])
        self.assertIn("📋 **Task詳細**: **Linux build verification** (`task-1`)", out_show)
        self.assertIn("⛔BLOCKED", out_show)
        self.assertIn("⚠️STALE(>=14日)", out_show)
        self.assertIn("Windows禁止", out_show)
        self.assertIn("1/2 pass", out_show)
        self.assertIn("`[pass]` `ac-1` cargo test 全パス", out_show)
        self.assertLessEqual(len(out_show), 1900)

        # 5) 1900-character hard boundary with huge item list
        huge_items = [
            {
                "source": "inbox",
                "id": f"tid-{i}",
                "project": "very-long-project-name",
                "title": f"非常に長いタスクタイトル_{i}_" + ("あ" * 80),
                "status": "blocked",
                "group": "review",
                "inboxState": "unprocessed",
                "stale": True,
                "link": f"https://app.t3.codes/threads/env/very-long-thread-id-{i}",
                "constraints": ["Windows禁止", "pushしない", "live変更禁止"],
                "acceptanceProgress": {"total": 10, "passed": 3, "failed": 2, "blocked": 1, "pending": 4},
            }
            for i in range(60)
        ]
        huge_runner = FakeRunner([], todo_payload={"t3": {}, "inbox": {}, "items": huge_items})
        out_huge = self.mod._todo_command("", runner=huge_runner)
        self.assertLessEqual(len(out_huge), 1900)
        self.assertTrue(out_huge.endswith("…（以下省略）"))

    def test_background_monitor_starts_from_pre_gateway_dispatch_and_injects_once(self):
        async def scenario():
            ctx = FakeCtx()
            runner = FakeRunner([event("evt_bg")])
            orig_cli = self.mod._run_muse_ops
            self.mod._run_muse_ops = lambda args, timeout=15.0: runner(args)
            os.environ["T3_WAKE_POLL_SECONDS"] = "0.05"
            try:
                self.mod.register(ctx)
                worker = self.mod._WORKERS[id(ctx)]
                self.assertIsNotNone(worker._task)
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
                self.mod._reset_workers_for_tests()

        asyncio.run(scenario())


class FeatureToggleTests(unittest.TestCase):
    def setUp(self):
        self.mod = load_plugin()
        self.mod._reset_workers_for_tests()
        self._saved = {
            k: os.environ.get(k)
            for k in (
                "MUSE_OPS_FEATURES_FILE",
                "T3_WAKE_DISCORD_CHAT_ID",
                "T3_WAKE_DISCORD_USER_ID",
            )
        }
        self._tmp = tempfile.TemporaryDirectory()
        self.features_file = Path(self._tmp.name) / "features.json"
        os.environ["MUSE_OPS_FEATURES_FILE"] = str(self.features_file)
        os.environ["T3_WAKE_DISCORD_CHAT_ID"] = "chat-placeholder-1"
        os.environ["T3_WAKE_DISCORD_USER_ID"] = "user-placeholder-1"

    def tearDown(self):
        self.mod._reset_workers_for_tests()
        self._tmp.cleanup()
        for k, val in self._saved.items():
            if val is None:
                os.environ.pop(k, None)
            else:
                os.environ[k] = val

    def write_features(self, features=None, profile=None):
        payload = {"version": 1}
        if profile is not None:
            payload["profile"] = profile
        if features is not None:
            payload["features"] = features
        self.features_file.write_text(json.dumps(payload), encoding="utf-8")

    def test_disabled_features_do_not_register_hooks_commands_or_worker(self):
        self.write_features(
            {"thread_watch_auto": False, "inbox_wake": False, "todo": False}
        )
        ctx = FakeCtx()
        self.mod.register(ctx)
        self.assertNotIn("post_tool_call", ctx.hooks)
        self.assertNotIn("pre_gateway_dispatch", ctx.hooks)
        self.assertNotIn("todo", ctx.commands)
        self.assertNotIn(id(ctx), self.mod._WORKERS)
        self.assertEqual(len(ctx.unloaded), 1)

        runner = FakeRunner([])
        out = self.mod._todo_command("", runner=runner)
        self.assertIn("無効化", out)
        self.assertEqual(runner.commands, [])

        with mock.patch.object(self.mod.subprocess, "Popen") as popen:
            self.mod._on_post_tool_call(
                tool_name=self.mod._LAUNCH_TOOL,
                args={"threadId": "thread-1"},
                result={"threadId": "thread-1"},
                status="ok",
            )
            popen.assert_not_called()

    def test_todo_disabled_keeps_auto_watch_and_inbox_wake_registered(self):
        self.write_features({"todo": False})
        ctx = FakeCtx()
        self.mod.register(ctx)
        self.assertIn("post_tool_call", ctx.hooks)
        self.assertIn("pre_gateway_dispatch", ctx.hooks)
        self.assertNotIn("todo", ctx.commands)
        self.assertIn(id(ctx), self.mod._WORKERS)

    def test_inbox_wake_disabled_skips_registration_and_polling(self):
        self.write_features({"inbox_wake": False})
        ctx = FakeCtx()
        self.mod.register(ctx)
        self.assertIn("post_tool_call", ctx.hooks)
        self.assertIn("todo", ctx.commands)
        self.assertNotIn("pre_gateway_dispatch", ctx.hooks)
        self.assertNotIn(id(ctx), self.mod._WORKERS)

        worker = self.mod.InboxWakeWorker(ctx, runner=FakeRunner([event("evt_x")]))
        stats = worker.poll_once()
        self.assertEqual(stats, {"injected": [], "failed": []})
        self.assertEqual(ctx.injected, [])
        self.assertEqual(worker._runner.commands, [])

    def test_runtime_feature_change_skips_poll_and_todo_without_cli_calls(self):
        ctx = FakeCtx()
        runner = FakeRunner([event("evt_runtime")])
        worker = self.mod.InboxWakeWorker(ctx, runner=runner)
        self.write_features({"inbox_wake": False, "todo": False})
        self.assertEqual(worker.poll_once(), {"injected": [], "failed": []})
        self.assertEqual(runner.commands, [])
        out = self.mod._todo_command("", runner=runner)
        self.assertIn("無効化", out)
        self.assertEqual(runner.commands, [])

    def test_thread_watch_auto_runtime_toggle_controls_spawn(self):
        self.write_features({"thread_watch_auto": False})
        with mock.patch.object(self.mod.subprocess, "Popen") as popen:
            self.mod._on_post_tool_call(
                tool_name=self.mod._LAUNCH_TOOL,
                args={"threadId": "thread-1"},
                result={"threadId": "thread-1"},
                status="ok",
            )
            popen.assert_not_called()

        self.write_features({"thread_watch_auto": True})
        with mock.patch.object(self.mod.subprocess, "Popen") as popen:
            self.mod._on_post_tool_call(
                tool_name=self.mod._LAUNCH_TOOL,
                args={"threadId": "thread-1", "title": "demo"},
                result={"threadId": "thread-1"},
                status="ok",
            )
            popen.assert_called_once()
            cmd = popen.call_args[0][0]
            self.assertIn("thread-watch-ensure", cmd)
            self.assertIn("thread-1", cmd)
            self.assertIn("--rearm", cmd)

    def test_disabling_thread_watch_also_blocks_dependent_auto_watch(self):
        self.write_features({"thread_watch": False, "thread_watch_auto": True})
        ctx = FakeCtx()
        self.mod.register(ctx)
        self.assertNotIn("post_tool_call", ctx.hooks)
        self.assertFalse(self.mod._feature_enabled(ctx, "thread_watch_auto"))
        self.assertFalse(self.mod._feature_enabled(ctx, "thread_watch"))

    def test_minimal_profile_disables_all_plugin_features(self):
        self.write_features(profile="minimal")
        ctx = FakeCtx()
        self.mod.register(ctx)
        self.assertEqual(ctx.hooks, {})
        self.assertEqual(ctx.commands, {})
        self.assertNotIn(id(ctx), self.mod._WORKERS)

    def test_malformed_features_file_falls_back_to_all_enabled_with_warning(self):
        self.features_file.write_text("{broken", encoding="utf-8")
        ctx = FakeCtx()
        with self.assertLogs(self.mod.logger, level="WARNING") as logs:
            flags = self.mod._load_feature_flags(ctx)
        self.assertTrue(all(flags.values()))
        self.assertTrue(any("failed to read features file" in line for line in logs.output))
        self.mod.register(ctx)
        self.assertIn("post_tool_call", ctx.hooks)
        self.assertIn("pre_gateway_dispatch", ctx.hooks)
        self.assertIn("todo", ctx.commands)

    def test_plugin_setting_features_file_used_when_env_unset_and_env_takes_precedence(self):
        setting_file = Path(self._tmp.name) / "setting-features.json"
        setting_file.write_text(
            json.dumps({"profile": "full", "features": {"todo": False}}), encoding="utf-8"
        )
        os.environ.pop("MUSE_OPS_FEATURES_FILE", None)
        ctx = FakeCtx(config={"features_file": str(setting_file)})
        self.assertFalse(self.mod._feature_enabled(ctx, "todo"))

        self.write_features({"todo": True})
        os.environ["MUSE_OPS_FEATURES_FILE"] = str(self.features_file)
        self.assertTrue(self.mod._feature_enabled(ctx, "todo"))

    def test_registered_callbacks_use_plugin_setting_features_file_when_env_differs(self):
        setting_file = Path(self._tmp.name) / "setting-features.json"
        setting_file.write_text(
            json.dumps(
                {"profile": "full", "features": {"todo": True, "thread_watch_auto": True}}
            ),
            encoding="utf-8",
        )
        self.write_features({"todo": False, "thread_watch_auto": False})
        os.environ.pop("MUSE_OPS_FEATURES_FILE", None)
        ctx = FakeCtx(config={"features_file": str(setting_file)})
        self.mod.register(ctx)
        self.assertIn("todo", ctx.commands)
        self.assertIn("post_tool_call", ctx.hooks)

        fake = SimpleNamespace(
            returncode=0,
            stdout=json.dumps({"items": [], "t3": {}, "inbox": {}}),
            stderr="",
        )
        with mock.patch.object(self.mod, "_run_muse_ops", return_value=fake):
            out = ctx.commands["todo"]["callback"]("")
        self.assertNotIn("無効化", out)
        self.assertIn("Muse TODO", out)

        with mock.patch.object(self.mod.subprocess, "Popen") as popen:
            ctx.hooks["post_tool_call"][0](
                tool_name=self.mod._LAUNCH_TOOL,
                args={"threadId": "thread-1"},
                result={"threadId": "thread-1"},
                status="ok",
            )
            popen.assert_called_once()


if __name__ == "__main__":
    unittest.main()
