import asyncio
import importlib.util
import json
import os
import tempfile
import unittest
from pathlib import Path
from unittest import mock

HOOK_PATH = (
    Path(__file__).resolve().parents[2]
    / "hooks"
    / "discord-profile-sync"
    / "handler.py"
)


def load_hook():
    spec = importlib.util.spec_from_file_location("discord_profile_hook_under_test", HOOK_PATH)
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


class DiscordProfileHookFeatureTests(unittest.TestCase):
    def setUp(self):
        self.mod = load_hook()
        self.mod._WATCHER_STARTED = False
        self._saved_env = os.environ.get("MUSE_OPS_FEATURES_FILE")
        self._tmp = tempfile.TemporaryDirectory()
        self.features_file = Path(self._tmp.name) / "features.json"
        os.environ["MUSE_OPS_FEATURES_FILE"] = str(self.features_file)

    def tearDown(self):
        self._tmp.cleanup()
        if self._saved_env is None:
            os.environ.pop("MUSE_OPS_FEATURES_FILE", None)
        else:
            os.environ["MUSE_OPS_FEATURES_FILE"] = self._saved_env

    def test_missing_features_file_keeps_hook_enabled(self):
        calls = []
        with mock.patch.object(self.mod.subprocess, "Popen", side_effect=lambda *a, **k: calls.append(a[0])):
            self.mod._spawn_refresh("ctx")
        self.assertEqual(len(calls), 1)
        self.assertIn("discord-profile", calls[0])
        self.assertIn("--refresh", calls[0])
        self.assertIn("ctx", calls[0])

    def test_disabled_discord_profile_skips_spawn_and_handle(self):
        self.features_file.write_text(
            json.dumps({"version": 1, "features": {"discord_profile": False}}),
            encoding="utf-8",
        )
        calls = []
        with mock.patch.object(self.mod.subprocess, "Popen", side_effect=lambda *a, **k: calls.append(a[0])):
            self.mod._spawn_refresh("ctx")
            asyncio.run(self.mod.handle("agent:end", {"platform": "discord"}))
        self.assertEqual(calls, [])
        self.assertFalse(self.mod._feature_enabled("discord_profile"))

    def test_minimal_profile_disables_discord_profile(self):
        self.features_file.write_text(json.dumps({"profile": "minimal"}), encoding="utf-8")
        self.assertFalse(self.mod._feature_enabled("discord_profile"))

    def test_explicitly_enabled_feature_spawns(self):
        self.features_file.write_text(
            json.dumps({"version": 1, "features": {"discord_profile": True}}),
            encoding="utf-8",
        )
        calls = []
        with mock.patch.object(self.mod.subprocess, "Popen", side_effect=lambda *a, **k: calls.append(a[0])):
            self.mod._spawn_refresh("model")
        self.assertEqual(len(calls), 1)
        self.assertIn("model", calls[0])

    def test_malformed_features_file_defaults_to_enabled(self):
        self.features_file.write_text("{broken", encoding="utf-8")
        self.assertTrue(self.mod._feature_enabled("discord_profile"))


if __name__ == "__main__":
    unittest.main()
