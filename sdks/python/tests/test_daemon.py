"""The daemon transport against the real binary: a `codape serve` process, found
through the state file it writes, driven over its WebSocket.

    cargo build -p codape-cli --bins
    pip install "websockets>=13"          # the `daemon` extra
    CODAPE_BIN=target/debug/codape \
    CODAPE_STATIC_BIN=target/debug/static-anthropic-server \
    CODAPE_SDK_REQUIRE_E2E=1 python3 sdks/python/tests/test_daemon.py

Each test starts its own daemon on port 0 in a throwaway config home and workspace,
so a project's own settings cannot answer a tool call before the control channel is
consulted. With `CODAPE_SDK_REQUIRE_E2E=1` a missing prerequisite fails rather than
skipping.
"""

import json
import os
import pathlib
import subprocess
import sys
import tempfile
import time
import unittest

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[1]))

from codape_sdk import CodapeSession, DaemonError  # noqa: E402

BIN = os.environ.get("CODAPE_BIN")
PROVIDER = os.environ.get("CODAPE_STATIC_BIN")
# `parents[3]` is the repository root; the script sits in its `tests/` beside the
# other E2E fixtures. This resolved to `sdks/tests/` for the life of the file and
# the runs stayed green, because the provider served built-ins and announced the
# path as loaded. See `StaticResponses::load`.
RESPONSES = str(pathlib.Path(__file__).resolve().parents[3] / "tests" / "responses.json")

MOD_JS = (
    "function register(on) {"
    ' $.ui.onActivate("show-details", function ($) {'
    '  return [$.ui.text("activated-by-press", "notice")];'
    " });"
    ' on("UserPromptSubmit", "*", function ($) {'
    "  $.ui.render($.ui.box({ title: 'Report' },"
    " $.ui.text('before the press', 'dim'),"
    " $.ui.button('Show details', 'show-details')));"
    " }); }"
)


def prerequisites() -> str | None:
    """`None` when the test can run, else the reason it cannot."""
    if not (BIN and PROVIDER):
        if os.environ.get("CODAPE_SDK_REQUIRE_E2E") == "1":
            msg = "CODAPE_SDK_REQUIRE_E2E=1 but CODAPE_BIN / CODAPE_STATIC_BIN are missing"
            raise AssertionError(msg)
        return "set CODAPE_BIN and CODAPE_STATIC_BIN"
    if not os.path.exists(RESPONSES):
        # Checked here rather than left to the provider: an E2E that silently drops
        # its script is worse than one that skips, because it still reports passing.
        msg = f"the scripted answers are missing: {RESPONSES}"
        if os.environ.get("CODAPE_SDK_REQUIRE_E2E") == "1":
            raise AssertionError(msg)
        return msg
    try:
        import websockets.sync.client  # noqa: F401
    except ImportError:
        if os.environ.get("CODAPE_SDK_REQUIRE_E2E") == "1":
            msg = "CODAPE_SDK_REQUIRE_E2E=1 but the `daemon` extra (websockets) is not installed"
            raise AssertionError(msg)
        return 'install the daemon extra: pip install "codape-sdk[daemon]"'
    return None


class Harness:
    """A provider plus a daemon whose address came from its own state file."""

    def __init__(self, mods: str | None = None) -> None:
        self.provider = subprocess.Popen(  # noqa: S603
            [PROVIDER, "--port", "0", "--responses", RESPONSES],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.PIPE,
            text=True,
        )
        address = ""
        for line in self.provider.stderr:
            if "listening on" in line:
                address = line.split("listening on", 1)[1].strip()
                break
        assert address, "the static provider never announced a port"
        home = tempfile.mkdtemp(prefix="codape-py-daemon-")
        with pathlib.Path(home, "settings.json").open("w", encoding="utf-8") as handle:
            json.dump({"config_version": 4, "telemetry_enabled": False}, handle)
        workspace = tempfile.mkdtemp(prefix="codape-py-ws-")
        env = {
            "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
            "HOME": os.environ.get("HOME", home),
            "ANTHROPIC_API_KEY": "mock",
            "ANTHROPIC_BASE_URL": f"http://{address}",
            "ANTHROPIC_MODEL": "claude-sonnet-4-6",
            "CLAUDE_CONFIG_DIR": home,
            "CODAPE_LOG": "off",
            "CODAPE_SERVER_NO_PERSIST": "1",
        }
        if mods:
            env["CODAPE_MODS"] = "1"
            env["CODAPE_MODS_DIR"] = mods
        self.stderr = ""
        self.daemon = subprocess.Popen(  # noqa: S603
            [BIN, "serve", "--port", "0"],
            cwd=workspace,
            env=env,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.PIPE,
            text=True,
        )
        self.state_path = f"{home}/daemon.pid"
        self.workspace = workspace
        deadline = time.time() + 30
        state: dict = {}
        while time.time() < deadline:
            if os.path.exists(self.state_path):
                raw = pathlib.Path(self.state_path).read_text(encoding="utf-8").strip()
                try:
                    state = json.loads(raw)
                except json.JSONDecodeError:
                    state = {}
                if state.get("address") and state.get("token"):
                    break
            time.sleep(0.1)
        else:
            self.close()
            msg = f"the daemon wrote no usable state file; stderr: {self.stderr[-1200:]}"
            raise AssertionError(msg)
        self.url = f"ws://{state['address']}"
        self.token = state["token"]
        self.state = state

    def connect(self, **overrides) -> CodapeSession:
        options = {"url": self.url, "token": self.token, "timeout": 30.0}
        options.update(overrides)
        return CodapeSession(**options)

    def close(self) -> None:
        for process in (self.daemon, self.provider):
            if process.poll() is None:
                process.kill()
            try:
                process.wait(timeout=10)
            except Exception:  # noqa: BLE001 - teardown must not fail a test
                pass
        if self.daemon.stderr is not None:
            try:
                self.stderr += self.daemon.stderr.read() or ""
            except Exception:  # noqa: BLE001
                pass


SURFACE_MOD_JS = (
    "function register(on) {"
    ' on("UserPromptSubmit", "*", function ($, e) {'
    "  $.ui.render($.ui.text("
    '   "surface=" + e.surface +'
    '   " interactive=" + e.surfaceCapabilities.interactive +'
    '   " mouse=" + e.surfaceCapabilities.mouse, "dim")); }); }'
)


class DaemonTest(unittest.TestCase):
    harnesses: list[Harness] = []

    def setUp(self):
        reason = prerequisites()
        if reason:
            self.skipTest(reason)

    def tearDown(self) -> None:
        for harness in self.harnesses:
            harness.close()
        self.harnesses.clear()

    def start(self, mods: str | None = None) -> Harness:
        harness = Harness(mods=mods)
        self.harnesses.append(harness)
        return harness

    def test_state_file_and_ack_agree_on_the_version(self):
        harness = self.start()
        session = CodapeSession.from_state_file(harness.state_path)
        self.addCleanup(session.close)
        self.assertEqual(session.protocol_version, 1)
        self.assertRegex(session.session_id, r"^sess_")
        self.assertEqual(harness.state.get("version"), session.protocol_version)
        self.assertTrue(session.ping())

    def test_a_served_query_streams_and_closes(self):
        harness = self.start()
        session = harness.connect()
        self.addCleanup(session.close)
        turn = session.query("hello")
        self.assertEqual(turn["reason"], "completed")
        self.assertRegex(turn["answer"], r"Hello")
        self.assertIn("stream_chunk", [session.kind_of(f) for f in turn["frames"]])

    def test_a_permission_prompt_is_answered_and_recorded(self):
        harness = self.start()
        asked: list[str] = []
        session = harness.connect(
            on_permission=lambda prompt: (asked.append(prompt["tool"]), "denied")[1]
        )
        self.addCleanup(session.close)
        turn = session.query("run a command with sudo")
        prompts = [f for f in turn["frames"] if session.kind_of(f) == "permission_request"]
        self.assertTrue(prompts, f"no prompt arrived: {[session.kind_of(f) for f in turn['frames']]}")
        self.assertEqual(prompts[0]["tool"], "Bash")
        self.assertTrue(prompts[0]["request_id"])
        self.assertEqual(asked, ["Bash"])
        self.assertIn("permission_recorded", [session.kind_of(f) for f in turn["frames"]])

    def test_an_elicitation_carries_its_questions(self):
        harness = self.start()
        headers: list[str] = []

        def answer(prompt):
            questions = prompt["questions"]
            headers.extend(question["header"] for question in questions)
            return {"selected": [questions[0]["options"][0]["label"]]}

        session = harness.connect(on_permission=lambda prompt: "denied", on_elicitation=answer)
        self.addCleanup(session.close)
        turn = session.query("elicit a choice")
        self.assertTrue(
            [f for f in turn["frames"] if session.kind_of(f) == "elicitation_request"],
            f"no question arrived: {[session.kind_of(f) for f in turn['frames']]}",
        )
        self.assertTrue(headers and headers[0])
        self.assertEqual(turn["reason"], "completed")

    def test_a_session_survives_its_socket_and_refuses_a_second_client(self):
        harness = self.start()
        first = harness.connect()
        session_id = first.session_id

        # One connection per session: the holder has not let go.
        with self.assertRaises(DaemonError) as refused:
            harness.connect(session=session_id)
        self.assertIn("busy", str(refused.exception))
        # The code, not the prose: a busy session is worth retrying, an
        # unauthorized one is not, and a host should not have to read English.
        self.assertEqual(refused.exception.code, "session_busy")

        first.close()
        time.sleep(0.3)
        again = harness.connect(session=session_id)
        self.addCleanup(again.close)
        self.assertEqual(again.session_id, session_id, "the reconnect returned to the same session")
        listed = again.sessions()["sessions"]
        mine = next((entry for entry in listed if entry["id"] == session_id), None)
        self.assertIsNotNone(mine, "the caller's own session is listed")
        self.assertTrue(mine["attached"])

    def test_an_unknown_id_starts_fresh_rather_than_failing(self):
        # A cached id from a swept session must not wedge a reconnect.
        harness = self.start()
        session = harness.connect(session="sess_does_not_exist")
        self.addCleanup(session.close)
        self.assertRegex(session.session_id, r"^sess_")
        self.assertNotEqual(session.session_id, "sess_does_not_exist")

    def test_a_transcript_is_listed_resumable_and_becomes_a_session(self):
        harness = self.start()
        directory = pathlib.Path(harness.workspace) / ".codape" / "transcripts"
        directory.mkdir(parents=True, exist_ok=True)
        entries = [
            {"role": "User", "content": {"Text": "earlier question"}},
            {"role": "Assistant", "content": {"Text": "earlier answer"}},
        ]
        (directory / "transcript_1.jsonl").write_text(
            "\n".join(json.dumps(entry) for entry in entries) + "\n", encoding="utf-8"
        )

        session = harness.connect()
        self.addCleanup(session.close)
        resumable = session.sessions()["resumable"]
        self.assertIn(
            "transcript_1",
            [entry["id"] for entry in resumable],
            f"the transcript is not listed resumable: {resumable}",
        )
        resumed = session.resume("transcript_1")
        self.assertRegex(resumed, r"^sess_")
        self.assertNotEqual(resumed, session.session_id, "a resume starts a session, it does not hijack one")

        session.close()
        time.sleep(0.3)
        client = harness.connect(session=resumed)
        self.addCleanup(client.close)
        self.assertEqual(client.query("hello")["reason"], "completed")

    def test_a_press_without_mods_is_refused_by_name(self):
        harness = self.start()
        session = harness.connect()
        self.addCleanup(session.close)
        session.press("anything")
        with self.assertRaises(DaemonError) as refused:
            session.wait_for(lambda frame: session.kind_of(frame) == "error", timeout=15)
        self.assertEqual(refused.exception.code, "no_mods")

    def test_a_declared_surface_reaches_the_mod(self):
        """`e.surface` is the mod's only way to ask where it is drawn.

        The id comes from the client, the capabilities from the transport: a host
        may say it is an editor, but it cannot talk a mod into drawing a pointer
        affordance no socket will ever deliver. Asserting both halves here, because
        a unit test of the parse would prove neither.
        """
        mods = tempfile.mkdtemp(prefix="codape-py-surface-")
        pathlib.Path(mods, "surface.js").write_text(SURFACE_MOD_JS, encoding="utf-8")
        harness = self.start(mods=mods)
        session = harness.connect(surface="ide")
        self.addCleanup(session.close)

        seen: list[dict] = []
        session.query("hello", on_frame=seen.append)
        tree = next(
            (
                frame
                for frame in seen
                if session.kind_of(frame) == "mod_ui" and "surface=" in json.dumps(frame)
            ),
            None,
        )
        self.assertIsNotNone(tree, f"no surface tree arrived: {[session.kind_of(f) for f in seen]}")
        text = json.dumps(tree)
        self.assertIn("surface=ide", text)
        self.assertIn("interactive=true", text)
        self.assertIn("mouse=false", text)

    def test_a_mod_tree_arrives_and_a_press_is_answered(self):
        mods = tempfile.mkdtemp(prefix="codape-py-mods-")
        pathlib.Path(mods, "buttons.js").write_text(MOD_JS, encoding="utf-8")
        harness = self.start(mods=mods)
        session = harness.connect()
        self.addCleanup(session.close)

        seen: list[dict] = []
        turn = session.query("hello", on_frame=seen.append)
        drawn = [
            frame
            for frame in seen
            if session.kind_of(frame) == "mod_ui" and "show-details" in json.dumps(frame)
        ]
        self.assertTrue(drawn, f"no mod tree arrived: {[session.kind_of(f) for f in seen]}")

        session.press("show-details")
        recorded = session.wait_for(lambda frame: session.kind_of(frame) == "mod_recorded", timeout=30)
        self.assertEqual(recorded["pressed"], "show-details")
        answered = session.wait_for(
            lambda frame: session.kind_of(frame) == "mod_ui"
            and "activated-by-press" in json.dumps(frame),
            timeout=30,
        )
        self.assertTrue(answered, "the handler's tree reached the client")
        self.assertEqual(turn["reason"], "completed")


    def test_the_raw_observer_sees_the_frames_the_client_swallows(self) -> None:
        """The ack and the refusal exist before a caller can reach `frames`."""
        harness = self.start()
        seen: list[tuple[str, dict]] = []
        session = harness.connect(on_raw=lambda direction, frame: seen.append((direction, frame)))
        self.addCleanup(session.close)

        # The auth frame is written before anything comes back, and the hook is
        # attached to the connection that writes it.
        self.assertEqual(seen[0][0], "out", "the client speaks first")
        self.assertEqual(seen[0][1].get("token"), harness.token, "the auth frame is reported whole")

        ack = next((frame for _direction, frame in seen if "protocol_version" in frame), None)
        self.assertIsNotNone(ack, f"the ack reached the observer: {[f for _, f in seen]}")
        self.assertEqual(ack["session_id"], session.session_id)
        self.assertTrue(
            any(frame.get("event") == "session_ready" for _direction, frame in seen),
            "session_ready is on the record too",
        )
        # The point of the hook: the ack never enters `frames`, so without it the
        # frame that announces the protocol version is invisible to a validator.
        self.assertFalse(
            any("protocol_version" in frame for frame in session.frames),
            "the ack is still not in frames, which is why the observer exists",
        )

        session.query("hello")
        directions = [(direction, frame.get("type")) for direction, frame in seen]
        self.assertIn(("out", "query"), directions, f"the query was not recorded: {directions}")
        self.assertIn(("in", "stream_chunk"), directions, "the streamed frames were not recorded")
        self.assertGreaterEqual(
            sum(1 for direction, frame in seen if direction == "in" and frame.get("type") == "query_done"),
            1,
            "the turn closed on the record",
        )

        # A refusal is the case that used to vanish entirely: the connect fails, and
        # the frame that explained why went with it.
        refused: list[tuple[str, dict]] = []
        with self.assertRaises(DaemonError):
            CodapeSession(
                url=harness.url,
                token=harness.token,
                session=session.session_id,
                timeout=30.0,
                on_raw=lambda direction, frame: refused.append((direction, frame)),
            )
        self.assertTrue(
            any(direction == "in" and "error" in frame for direction, frame in refused),
            f"the refusal frame was reported before the rejection: {refused}",
        )


if __name__ == "__main__":
    unittest.main(verbosity=2)
