"""The wrapper's own behaviour, against `fake_agent.py`.

These are unit tests in the sense that matters: no `codape` binary, no network,
just the framing rules — what is skipped, what is answered, what is written when a
host cannot answer, and that a turn ends exactly once.
"""

import json
import pathlib
import sys
import unittest

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[1]))

from codape_sdk import CodapeRun  # noqa: E402

FAKE = str(pathlib.Path(__file__).with_name("fake_agent.py"))


def drive(**overrides):
    """Run the fake agent and return (frames, host lines the agent echoed back)."""
    handlers = {
        "on_approval": lambda request: "deny",
        "on_elicitation": lambda request: {
            "behavior": "respond",
            "answers": [{"header": "q", "selected": ["A"]}],
        },
        **overrides,
    }
    run = CodapeRun("hello", bin=sys.executable, argv=[sys.executable, FAKE], **handlers)
    frames = []
    try:
        for frame in run.frames():
            frames.append(frame)
            if frame["type"] == "system" and frame.get("subtype") == "mod_ui":
                # The fake waits for three writes; the press is part of its
                # contract, not an extra.
                run.press("go")
        written = [
            json.loads(frame["line"])
            for frame in frames
            if frame.get("subtype") == "host_line"
        ]
    finally:
        run.close()
    return frames, written, run


class FramingTest(unittest.TestCase):
    def test_handshake_names_the_capabilities(self):
        frames, _, run = drive()
        self.assertEqual(run.handshake["subtype"], "init")
        self.assertEqual(run.capabilities, {"can_use_tool": True, "elicitation": True, "mod_ui": True})
        self.assertEqual(frames[0]["type"], "system")

    def test_junk_and_unknown_kinds_are_skipped(self):
        frames, _, _ = drive()
        kinds = [frame["type"] for frame in frames]
        self.assertNotIn("from_a_future_version", kinds)
        # init, assistant, two requests, the mod block, three echoes, one result.
        self.assertEqual(
            kinds,
            ["system", "assistant", "control_request", "control_request", "system",
             "system", "system", "system", "result"],
        )

    def test_one_result_closes_the_stream(self):
        frames, _, run = drive()
        results = [frame for frame in frames if frame["type"] == "result"]
        self.assertEqual(len(results), 1, "a duplicate result would end a turn twice")
        self.assertEqual(results[0]["result"], "done")
        self.assertEqual(run.result["subtype"], "success")

    def test_text_of_reads_the_assistant_frame(self):
        frames, _, _ = drive()
        assistant = next(frame for frame in frames if frame["type"] == "assistant")
        self.assertEqual(CodapeRun.text_of(assistant), "working")

    def test_requests_are_answered_on_the_channel_that_asked(self):
        _, written, _ = drive()
        self.assertEqual([frame["type"] for frame in written],
                         ["control_response", "control_response", "mod_action"])
        approval, question, press = written
        self.assertEqual(approval["response"]["request_id"], "r1")
        self.assertEqual(approval["response"]["response"]["behavior"], "deny")
        self.assertEqual(question["response"]["request_id"], "e1")
        self.assertEqual(
            question["response"]["response"]["elicitation"]["answers"],
            [{"header": "q", "selected": ["A"]}],
        )
        self.assertEqual(press, {"type": "mod_action", "id": "go"})


class FailureModeTest(unittest.TestCase):
    def test_a_host_that_cannot_answer_says_so(self):
        def throwing(_request):
            msg = "this host will not decide"
            raise RuntimeError(msg)

        _, written, _ = drive(on_approval=throwing)
        refusal = written[0]["response"]
        self.assertEqual(refusal["subtype"], "error")
        self.assertIn("will not decide", refusal["error"])
        # One bad handler must not strand the other request.
        self.assertEqual(written[1]["response"]["response"]["behavior"], "respond")

    def test_stderr_is_drained_and_available(self):
        # The handlers are not the subject of this test but the fixture needs
        # them: the fake agent waits for three writes before it closes the turn,
        # so a run that answers nothing would hang here instead of finishing.
        frames, _, run = drive()
        self.assertIsInstance(run.stderr_text, str)
        self.assertTrue(frames)

    def test_stdin_is_closed_once_the_turn_closes(self):
        frames, _, run = drive()
        self.assertTrue(run.child.stdin.closed, "an open stdin keeps the child waiting")
        self.assertEqual(run.wait(timeout=10), 0)


if __name__ == "__main__":
    unittest.main()
