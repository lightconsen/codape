"""The SDK against the real binary and the repository's static Anthropic-compatible
provider. No network, no credentials.

    cargo build -p codape-cli --bins
    CODAPE_BIN=target/debug/codape \
    CODAPE_STATIC_BIN=target/debug/static-anthropic-server \
    python3 sdks/python/tests/test_e2e.py

With `CODAPE_SDK_REQUIRE_E2E=1` (what CI sets) a missing binary is a failure rather
than a skip, so the suite cannot go green by quietly not running.
"""

import json
import os
import pathlib
import subprocess
import sys
import tempfile
import unittest

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[1]))

from codape_sdk import CodapeRun  # noqa: E402

BIN = os.environ.get("CODAPE_BIN")
PROVIDER = os.environ.get("CODAPE_STATIC_BIN")
# parents[2] is `sdks/`, not the repository: the script lives at the root
# `tests/responses.json` beside the other E2E fixtures. It read as fine only because
# the provider used to accept a missing file and serve built-ins while claiming
# the path had loaded.
REPO_ROOT = pathlib.Path(__file__).resolve().parents[3]
RESPONSES = str(REPO_ROOT / "tests" / "responses.json")


def binaries_present() -> bool:
    if os.environ.get("CODAPE_SDK_REQUIRE_E2E") == "1":
        for path, what in ((BIN, "CODAPE_BIN"), (PROVIDER, "CODAPE_STATIC_BIN")):
            if not path:
                msg = f"CODAPE_SDK_REQUIRE_E2E=1 but {what} is missing"
                raise AssertionError(msg)
        # The provider now refuses a script it cannot read, so a wrong path fails
        # the run; saying which file here beats a subprocess that died at startup.
        if not os.path.exists(RESPONSES):
            msg = f"the scripted answers are missing: {RESPONSES}"
            raise AssertionError(msg)
    return bool(BIN and PROVIDER)


class RealBinaryTest(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        if not binaries_present():
            raise unittest.SkipTest("set CODAPE_BIN and CODAPE_STATIC_BIN")
        cls.provider = subprocess.Popen(  # noqa: S603
            [PROVIDER, "--port", "0", "--responses", RESPONSES],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.PIPE,
            text=True,
        )
        address = ""
        for line in cls.provider.stderr:
            if "listening on" in line:
                address = line.split("listening on", 1)[1].strip()
                break
        if not address:
            cls.provider.kill()
            msg = "the static provider never announced a port"
            raise AssertionError(msg)
        cls.url = f"http://{address}"

    @classmethod
    def tearDownClass(cls):
        cls.provider.terminate()
        cls.provider.wait(timeout=10)

    def environment(self):
        # A fresh workspace as well as a fresh config home: run from a checkout,
        # the project's own permission settings answer the tool call before the
        # control channel is ever consulted, and the approval test proves nothing.
        home = tempfile.mkdtemp(prefix="codape-py-")
        with pathlib.Path(home, "settings.json").open("w", encoding="utf-8") as handle:
            json.dump({"config_version": 4, "telemetry_enabled": False}, handle)
        return {
            "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
            "HOME": os.environ.get("HOME", home),
            "ANTHROPIC_API_KEY": "mock",
            "ANTHROPIC_BASE_URL": self.url,
            "ANTHROPIC_MODEL": "claude-sonnet-4-6",
            "CLAUDE_CONFIG_DIR": home,
            "CODAPE_LOG": "off",
        }

    def test_a_plain_turn_reaches_a_result(self):
        env = self.environment()
        workspace = tempfile.mkdtemp(prefix="codape-py-ws-")
        run = CodapeRun("hello", bin=BIN, cwd=workspace, env=env, inherit_env=False)
        try:
            frames = list(run.frames())
            self.assertEqual(run.handshake["subtype"], "init")
            self.assertTrue(run.capabilities["can_use_tool"])
            self.assertIsNotNone(run.result)
            self.assertFalse(run.result["is_error"])
            self.assertEqual(run.result["subtype"], "success")
            self.assertTrue(any(frame["type"] in {"assistant", "stream_event"} for frame in frames))
            self.assertEqual(run.wait(timeout=30), 0, run.stderr_text)
        finally:
            run.close()

    def test_an_approval_round_trips(self):
        env = self.environment()
        workspace = tempfile.mkdtemp(prefix="codape-py-ws-")
        asked = []

        def on_approval(request):
            asked.append(request["request"]["tool_name"])
            return "deny"

        run = CodapeRun(
            "run a command with sudo",
            bin=BIN,
            cwd=workspace,
            env=env,
            inherit_env=False,
            on_approval=on_approval,
        )
        try:
            frames = list(run.frames())
            self.assertTrue(asked, f"no approval arrived: {self.kinds(frames)}\n{run.stderr_text[-800:]}")
            self.assertEqual(asked[0], "Bash")
            self.assertIsNotNone(run.result)
            self.assertEqual(run.wait(timeout=30), 0, run.stderr_text)
        finally:
            run.close()

    @staticmethod
    def kinds(frames):
        return " ".join(f"{frame['type']}:{frame.get('subtype', '')}" for frame in frames)


if __name__ == "__main__":
    unittest.main(verbosity=2)
