#!/usr/bin/env python3
"""Check the Harbor adapter's ATIF conversion without Docker or a model.

The Harbor adapter (`codape_harbor_agent.py`) declares
``capabilities = AgentCapabilities(atif=True)``, which is a promise that
``trajectory.json`` holds a valid ATIF document. Harbor renders that file in its
viewer and uses it to compare runs, so a malformed one is worse than absent.

The conversion is a pure function of the transcript precisely so this check can
exist: the only way to exercise the rest of the adapter is a paid benchmark, and
a defect found there costs tokens to discover. This drives `build_trajectory` on
synthetic transcripts and validates the result against Harbor's *own* models
when harbor is installed, falling back to plain structural assertions when it is
not (CI has no harbor, and must not install one for a 2-second check).

Usage:
    python3 -I scripts/external-benchmarks/check_harbor_agent.py
"""

from __future__ import annotations

import asyncio
import importlib.util
import json
import os
import sys
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parent
FAILURES: list[str] = []


def check(condition: bool, message: str) -> None:
    if not condition:
        FAILURES.append(message)


def run_check(name: str, function) -> None:
    """Run one check group, turning an exception into a reported failure.

    The groups call into the adapter, so a renamed or deleted method reaches
    them as an `AttributeError` — and an uncaught one aborts the whole run at
    that line, so every check after it never runs and never says why. A
    traceback would still fail CI, but it reports the *symptom* at the call
    site instead of the *contract* the adapter broke, and it hides the rest of
    the document behind it. Naming the group is what makes the message usable.
    """
    try:
        function()
    except Exception as error:  # noqa: BLE001 — the point is to report, not to classify
        FAILURES.append(f"{name} raised {type(error).__name__}: {error}")


def _resolve_template(template: str) -> str:
    """Replace `${VAR}` with the environment's value, as Harbor's resolver does."""
    import re

    def substitute(match):
        return os.environ.get(match.group(1), "")

    return re.sub(r"\$\{(\w+)\}", substitute, template)


def stub_harbor() -> None:
    """Stand in for harbor's models with the fields the adapter sets.

    Deliberately not a permissive double: every attribute the adapter relies on
    is named here, so a rename in the adapter shows up as an AttributeError
    instead of silently passing. `model_fields`-style validation is skipped —
    that is what the real-harbor branch below is for.
    """

    class _Model:
        # No `model_dump_json`: the shape-only stub cannot reproduce nested
        # serialization faithfully, and a stub that quietly stringifies a
        # `Step` would make the structural checks below assert on garbage.
        # Checks against the stub therefore walk attributes; the real
        # JSON round trip is the harbor branch in `check_against_real_harbor`.
        def __init__(self, **fields):
            self.__dict__.update(fields)

    def make(name: str):
        return type(name, (_Model,), {})

    modules = {}
    for package in (
        "harbor",
        "harbor.agents",
        "harbor.agents.installed",
        "harbor.environments",
        "harbor.models",
        "harbor.models.agent",
        "harbor.trial",
    ):
        module = type(sys)(package)
        module.__path__ = []
        modules[package] = module
        sys.modules[package] = module

    capabilities = type(sys)("harbor.agents.capabilities")

    # Harbor's real `AgentCapabilities` is `extra="forbid"` with these exact
    # fields (`harbor/agents/capabilities.py`). The stub used to be a bare
    # `pass`, which meant a field name the adapter invented — `skills_dir=True`,
    # say — would sail through CI and fail on the first paid run with a
    # pydantic error instead of a check. The names are copied literally; when
    # Harbor adds one, `check_capability_coverage` reports the stub as stale
    # rather than letting it silently accept anything.
    class AgentCapabilities(_Model):
        known_fields = (
            "base_url",
            "atif",
            "resume",
            "load_native_trajectory",
            "load_atif_trajectory",
            "handoff",
            "native_config",
            "native_web_tools",
            "reasoning_effort",
            "windows",
            "skills",
            "mcp_servers",
            "mcp_http_headers",
        )

        def __init__(self, **kwargs):
            unknown = sorted(set(kwargs) - set(self.known_fields))
            if unknown:
                raise TypeError(
                    f"unexpected capability field(s): {', '.join(unknown)}"
                )
            for name in self.known_fields:
                setattr(self, name, bool(kwargs.get(name, False)))

    capabilities.AgentCapabilities = AgentCapabilities
    sys.modules[capabilities.__name__] = capabilities

    class _Connection:
        """What `BaseAgent.model_connection` yields, reduced to the fields read.

        The stub never resolves a connection, so `model_id` is None and the
        adapter has to fall back to its own prefix stripping — which is the
        branch worth exercising without harbor installed. The real resolution
        is covered by `check_against_real_harbor` when harbor is present.
        """

        def __init__(self):
            self.provider = None
            self.model_id = None
            self.env = {}

    installed = type(sys)("harbor.agents.installed.base")

    class _MCPHeaderEnv:
        """The shape `BaseAgent.mcp_header_env` yields, resolved from os.environ.

        Harbor's own resolver lives in `harbor/agents/mcp_headers.py` and is
        covered by the real-harbor branch when harbor is installed. Here the
        contract that matters is only the two maps the adapter reads: `refs`
        (server → header → generated variable) and `env` (variable → resolved
        value). Reproducing the four-field dataclass faithfully would test the
        stub; reproducing its *interface* is what lets the adapter's mapping be
        checked at all.
        """

        def __init__(self, refs, env):
            self.refs = refs
            self.env = env
            self.secrets = frozenset()

    class BaseInstalledAgent:
        MODEL_CONNECTION = None

        def __init__(self, logs_dir=None, model_name=None, mcp_servers=None,
                     skills_dir=None, **kwargs):
            del kwargs
            self.logs_dir = logs_dir
            self.model_name = model_name
            self.mcp_servers = mcp_servers or []
            # Harbor's `BaseAgent.__init__` stores the task's skills directory
            # here (`agents/base.py`); the stub mirrors the contract.
            self.skills_dir = skills_dir

        @property
        def model_connection(self):
            return _Connection()

        @property
        def mcp_header_env(self):
            refs: dict[str, dict[str, str]] = {}
            env: dict[str, str] = {}
            for server_index, server in enumerate(self.mcp_servers):
                for header_index, (name, template) in enumerate(
                    (server.headers or {}).items()
                ):
                    variable = f"STUB_{server_index}_{header_index}"
                    refs.setdefault(server.name, {})[name] = variable
                    env[variable] = _resolve_template(template)
            return _MCPHeaderEnv(refs, env)

    def with_prompt_template(fn):
        return fn

    installed.BaseInstalledAgent = BaseInstalledAgent
    installed.with_prompt_template = with_prompt_template
    sys.modules[installed.__name__] = installed

    auth = type(sys)("harbor.agents.agent_auth_resolution")

    class ProviderAccess(_Model):
        pass

    class ModelConnectionSpec(_Model):
        def default_base_url(self, provider, api_format=None, **kwargs):
            del provider, api_format, kwargs
            return None

    auth.ProviderAccess = ProviderAccess
    auth.ModelConnectionSpec = ModelConnectionSpec
    sys.modules[auth.__name__] = auth

    api_format = type(sys)("harbor.models.model_api_format")

    class ModelApiFormat:
        ANTHROPIC_MESSAGES = "anthropic_messages"

    api_format.ModelApiFormat = ModelApiFormat
    sys.modules[api_format.__name__] = api_format

    environments = type(sys)("harbor.environments.base")

    class BaseEnvironment:
        pass

    environments.BaseEnvironment = BaseEnvironment
    sys.modules[environments.__name__] = environments

    context = type(sys)("harbor.models.agent.context")

    class AgentContext(_Model):
        pass

    context.AgentContext = AgentContext
    sys.modules[context.__name__] = context

    trajectories = type(sys)("harbor.models.trajectories")
    for name in (
        "Agent",
        "FinalMetrics",
        "Metrics",
        "Observation",
        "ObservationResult",
        "Step",
        "ToolCall",
        "Trajectory",
    ):
        setattr(trajectories, name, make(name))
    sys.modules[trajectories.__name__] = trajectories

    errors = type(sys)("harbor.trial.errors")

    class AgentTimeoutError(asyncio.TimeoutError):
        pass

    errors.AgentTimeoutError = AgentTimeoutError
    sys.modules[errors.__name__] = errors

    for name, module in modules.items():
        sys.modules[name] = module


def load_adapter():
    # Only stub when the real package is genuinely absent. If harbor *is*
    # installed, the stub would shadow it and the real-model round trip below
    # would silently never run — the check would pass while testing nothing.
    try:
        import harbor.models.trajectories  # noqa: F401
    except ImportError:
        stub_harbor()
    spec = importlib.util.spec_from_file_location(
        "codape_harbor_agent_under_test", ROOT / "terminal-bench" / "codape_harbor_agent.py"
    )
    if spec is None or spec.loader is None:
        raise SystemExit("cannot load codape_harbor_agent.py")
    module = importlib.util.module_from_spec(spec)
    sys.modules[spec.name] = module
    spec.loader.exec_module(module)
    return module


def transcript(*frames: dict) -> str:
    return "\n".join(json.dumps(frame) for frame in frames) + "\nnot json\n"


TEXT = {"type": "stream_event", "event": {"type": "content_block_delta",
                                          "delta": {"type": "text_delta", "text": "I will look."}}}
THINKING = {"type": "stream_event", "event": {"type": "content_block_delta",
                                              "delta": {"type": "thinking_delta", "thinking": "Need ls."}}}
TOOL_USE = {"type": "assistant", "message": {"content": [
    {"type": "tool_use", "id": "c1", "name": "Bash", "input": {"command": "ls"}}]}}
# The same call frame with what the API billed for it. Codape preserves
# `usage`/`stop_reason` verbatim on assistant frames; the campaign could only
# answer per-turn budget questions from the pair arm's raw session files.
ASSIST_USAGE = {"type": "assistant", "message": {
    "content": [{"type": "tool_use", "id": "c1", "name": "Bash",
                 "input": {"command": "ls"}}],
    "usage": {"input_tokens": 10, "output_tokens": 5,
              "cache_read_input_tokens": 3, "cache_creation_input_tokens": 1},
    "stop_reason": "tool_use"}}
TOOL_RESULT = {"type": "user", "message": {"content": [
    {"type": "tool_result", "tool_use_id": "c1", "content": "a.txt"}]}}
RESULT = {"type": "result", "subtype": "success", "is_error": False,
          "duration_ms": 100, "num_turns": 2,
          "usage": {"input_tokens": 10, "output_tokens": 5,
                    "cache_read_input_tokens": 3, "cache_creation_input_tokens": 1}}
# What Codape writes when its own `timeout` sends SIGTERM: a closing result
# frame that still carries what the provider billed.
INTERRUPTED = {"type": "result", "subtype": "interrupted", "is_error": False,
               "duration_ms": 100, "num_turns": 1,
               "usage": {"input_tokens": 10, "output_tokens": 5}}
# A run that ended mid-thought. The three paths that produce this subtype are
# indistinguishable without `error`, which is the one field the frame carries.
FAILED = {"type": "result", "subtype": "error_during_execution", "is_error": True,
          "duration_ms": 311695, "num_turns": 19,
          "error": "provider unavailable after 3 retries",
          "usage": {"input_tokens": 10, "output_tokens": 5}}


def check_model_env(module) -> None:
    """The model Harbor selects must reach Codape, in a spelling it forwards.

    Two separate defects lived here. `--model` was never applied at all (the
    adapter passed only host environment through), and Harbor's spelling is
    `anthropic/claude-sonnet-4-5`, which Codape forwards verbatim to the API.
    Either one alone produces a run that scores zero for reasons that look like
    a weak model.
    """
    agent = module.CodapeHarborAgent(
        logs_dir=Path("/tmp"), model_name="anthropic/claude-sonnet-4-5"
    )
    env = agent._env()
    check(env.get("CODAPE_MODEL") == "claude-sonnet-4-5",
          f"CODAPE_MODEL must carry the bare model id, got {env.get('CODAPE_MODEL')!r}")

    # A provider prefix that is not ours stays: a gateway may serve it.
    check(module.strip_provider_prefix("deepseek/deepseek-v4", "deepseek")
          == "deepseek/deepseek-v4",
          "a foreign provider prefix must survive")
    check(module.strip_provider_prefix("claude-sonnet-4-5", None) == "claude-sonnet-4-5",
          "an unprefixed model must be unchanged")

    # The capability/spec pairing is what makes `--base-url` and inference-host
    # allowlisting work; `base_url=True` with `MODEL_CONNECTION = None` raises
    # at construction time in Harbor's BaseAgent.
    check(module.CodapeHarborAgent.capabilities.base_url,
          "base_url capability is declared but the URL path is untested")
    spec = module.CodapeHarborAgent.MODEL_CONNECTION
    check(spec is not None, "capabilities.base_url=True requires a MODEL_CONNECTION")
    if spec is not None:
        check(spec.api_key_destination_names.get("default") == "CODAPE_API_KEY",
              "the key must land in a variable Codape reads first")
        check(spec.base_url_destination_names.get("default") == "CODAPE_BASE_URL",
              "the URL must land in a variable Codape reads first")


def check_build(module) -> None:
    traj = module.build_trajectory(
        transcript(THINKING, TEXT, TOOL_USE, TOOL_RESULT, RESULT),
        model_name="m",
        agent_version="v0.2.2",
        instruction="do the task",
    )
    check(traj is not None, "a transcript with turns must produce a trajectory")
    if traj is None:
        return
    check(traj.schema_version == "ATIF-v1.8",
          f"schema_version must be ATIF-v1.8, got {traj.schema_version}")
    steps = traj.steps
    check(len(steps) >= 2, f"expected a user step and an agent step, got {len(steps)}")
    check([s.step_id for s in steps] == list(range(1, len(steps) + 1)),
          f"step ids must be 1..n in order, got {[s.step_id for s in steps]}")
    check(steps[0].source == "user", "the first step must be the instruction")
    agent = next((s for s in steps if s.source == "agent"), None)
    check(agent is not None, "a transcript with tool calls must have an agent step")
    if agent is not None:
        check("I will look." in (agent.message or ""),
              f"the text delta must land in the agent step's message: {agent.message!r}")
        check("Need ls." in (agent.reasoning_content or ""),
              "the thinking delta must land in reasoning_content")
        calls = agent.tool_calls or []
        check(len(calls) == 1, f"expected one tool call, got {len(calls)}")
        if calls:
            check(calls[0].function_name == "Bash",
                  f"ATIF names the tool field function_name, got {calls[0].function_name!r}")
        results = (agent.observation.results if agent.observation else None) or []
        check(len(results) == 1, f"expected one observation result, got {len(results)}")
        if results:
            check(results[0].content == "a.txt",
                  f"the tool result must be attached to its call: {results[0].content!r}")

    # A transcript with nothing in it must not produce a document: Harbor would
    # render an empty tab, which reads as a run that did nothing.
    check(module.build_trajectory(transcript(RESULT)) is None,
          "a transcript with no turns must produce no trajectory")


def check_multi_turn(module) -> None:
    """One ``Step`` per model turn, not one for the whole session.

    Codape emits ``result`` once, when the session ends — never per turn. An
    adapter that flushed only on ``result`` therefore folded every turn into a
    single step: the first harbor trial recorded 306 tool calls under one step,
    300 turns' worth of trajectory in a document that could not be read. This
    is the case a single-turn fixture cannot catch, because with one turn
    "flush at the end" and "flush at each turn boundary" agree.

    The boundary has to be inferred. Three turns here, each a tool call and its
    result, with no frame separating them but the results themselves.
    """
    def use(cid, command):
        return {"type": "assistant", "message": {"content": [
            {"type": "tool_use", "id": cid, "name": "Bash",
             "input": {"command": command}}]}}

    def result(cid, text):
        return {"type": "user", "message": {"content": [
            {"type": "tool_result", "tool_use_id": cid, "content": text}]}}

    traj = module.build_trajectory(
        transcript(
            THINKING, TEXT, use("c1", "ls"), result("c1", "a.txt"),
            THINKING, TEXT, use("c2", "cat a.txt"), result("c2", "hello"),
            THINKING, TEXT, use("c3", "pwd"), result("c3", "/app"),
            RESULT,
        ),
        instruction="do the task",
    )
    check(traj is not None, "multi-turn: production must not be None")
    if traj is None:
        return
    agent_steps = [s for s in traj.steps if s.source == "agent"]
    check(len(agent_steps) == 3,
          f"three tool turns must produce three agent steps, got {len(agent_steps)}")
    for index, step in enumerate(agent_steps, start=1):
        calls = step.tool_calls or []
        check(len(calls) == 1,
              f"step {index} must carry exactly its own call, got {len(calls)}")
        if not calls:
            continue
        check(calls[0].tool_call_id == f"c{index}",
              f"step {index} must carry call c{index}, got {calls[0].tool_call_id!r}")
        # A result left in the accumulator would attach this turn's call to a
        # previous turn's output, or leave the observation empty.
        observed = (step.observation.results if step.observation else None) or []
        check(len(observed) == 1,
              f"step {index} must carry its own observation, got {len(observed)}")
        if observed:
            check(observed[0].source_call_id == f"c{index}",
                  f"step {index} observation must match its call, got "
                  f"{observed[0].source_call_id!r}")
    check(traj.final_metrics is not None
          and traj.final_metrics.total_steps == len(traj.steps),
          "total_steps must still match the step count")

    # Parallel calls in one turn are one step, not one each: the boundary is
    # "the turn's cycle closed", not "a result arrived".
    parallel = module.build_trajectory(
        transcript(
            use("p1", "ls"), use("p2", "pwd"),
            result("p1", "a.txt"), result("p2", "/app"),
            RESULT,
        ),
        instruction="x",
    )
    check(parallel is not None, "parallel: production must not be None")
    if parallel is not None:
        steps = [s for s in parallel.steps if s.source == "agent"]
        check(len(steps) == 1,
              f"two parallel calls are one turn, got {len(steps)} steps")
        if steps:
            check(len(steps[0].tool_calls or []) == 2,
                  "both parallel calls must land in the one step")

    # The model's closing prose makes no call, so nothing closes a tool cycle
    # and only `result` or end-of-stream flushes it. It must still appear.
    closing = module.build_trajectory(
        transcript(use("c1", "ls"), result("c1", "a.txt"), THINKING, TEXT, RESULT),
        instruction="x",
    )
    check(closing is not None, "closing-prose: production must not be None")
    if closing is not None:
        steps = [s for s in closing.steps if s.source == "agent"]
        check(len(steps) == 2,
              f"tool turn plus closing prose must be two steps, got {len(steps)}")
        if len(steps) == 2:
            check("I will look." in (steps[1].message or ""),
                  f"the closing answer must be its own step: {steps[1].message!r}")
            check(not (steps[1].tool_calls or []),
                  "the closing step must make no calls")


def check_metrics(module) -> None:
    traj = module.build_trajectory(transcript(TEXT, RESULT), instruction="x")
    assert traj is not None
    metrics = traj.final_metrics
    check(metrics is not None, "a run with usage must carry final_metrics")
    if metrics is None:
        return
    # 10 uncached + 3 cache read + 1 cache write. `input_tokens` alone is what
    # Anthropic reports as uncached; Harbor's `n_input_tokens` is documented as
    # including cache, and Codape's own `prompt_tokens` adds all three. Using
    # `input_tokens` here was a real under-count of every cache write.
    check(metrics.total_prompt_tokens == 14,
          f"total_prompt_tokens must include both cache fields: {metrics.total_prompt_tokens}")
    check(metrics.total_completion_tokens == 5,
          f"total_completion_tokens: {metrics.total_completion_tokens}")
    # A cache *write* is billed as input but is not a cache hit, so it must not
    # land here — ATIF defines this as the hit subset.
    check(metrics.total_cached_tokens == 3,
          f"total_cached_tokens is the hit subset only: {metrics.total_cached_tokens}")
    check(metrics.total_steps == len(traj.steps),
          f"total_steps must match the step count: {metrics.total_steps}")

    # A frame with no usage is absent, not zero: 0 would read as a free run.
    check(module.prompt_tokens_from({}) is None,
          "no usage must yield None, not 0")
    check(module.prompt_tokens_from({"input_tokens": 0}) == 0,
          "a reported zero must stay 0")

    # `error` is the only field that says *which* of the three paths ended a
    # run as `error_during_execution` (budget, a turn error, or an outage).
    # Four 2026-11-25 trials recorded that subtype and none of them could be
    # attributed, because the adapter read the frame without this key.
    summary = module.parse_result_summary(transcript(TEXT, FAILED)) or {}
    check(summary.get("error") == "provider unavailable after 3 retries",
          f"the failed frame's error must survive parsing: {summary.get('error')!r}")
    # And a clean run must not carry an empty one, so `"error" in metadata`
    # answers the question rather than always being true.
    clean = module.parse_result_summary(transcript(TEXT, RESULT)) or {}
    check(clean.get("error") is None,
          f"a clean frame must not invent an error: {clean.get('error')!r}")


def _trajectory_write_stubbed(module):
    """Make `_record`'s trajectory write a no-op for one call.

    The stub's models have no `model_dump_json` on purpose (see `_Model`), so
    `_record` cannot serialize a trajectory against them. Rather than making the
    model permissive — which would let the trajectory checks assert on a quietly
    stringified `Step` — the one write is skipped here. Checks that care about
    the serialized document go through `check_against_real_harbor`.
    """
    import contextlib

    @contextlib.contextmanager
    def _ctx():
        original = module.build_trajectory
        module.build_trajectory = lambda *_a, **_k: None
        try:
            yield
        finally:
            module.build_trajectory = original

    return _ctx()


def check_failure_is_attributable(module) -> None:
    """A failed run must say at the artifact boundary *why* it failed.

    `error_during_execution` is emitted by three unrelated paths — a turn task
    that ended without handing its engine back, a terminal reason of
    `BudgetExhausted`/`Error`/`ApiUnavailable`, and an `Err` from the turn — and
    the frame's `error` string is the only thing that distinguishes them. The
    2026-11-25 sweep recorded that subtype four times and could attribute none
    of them, so every explanation for those four trials was a guess.

    Driving `_record` rather than parsing in isolation is the point: the field
    can survive `parse_result_summary` and still be dropped when metadata is
    assembled, and that second half is where it was actually lost.
    """
    stream = transcript(TEXT, TOOL_USE, TOOL_RESULT, FAILED)
    stub = _ExecStub({module.STREAM_PATH: stream, module.EXIT_CODE_PATH: "0\n"})
    agent = _agent(module)
    stub.bind(agent)
    context = module.AgentContext()
    with _trajectory_write_stubbed(module):
        asyncio.run(agent._record(stub, context))

    metadata = getattr(context, "metadata", None) or {}
    check(metadata.get("error") == FAILED["error"],
          "a failed run's error must reach context.metadata; without it the "
          f"trial records a subtype nobody can explain: {metadata.get('error')!r}")
    check(metadata.get("subtype") == "error_during_execution",
          f"the subtype must still be recorded: {metadata.get('subtype')!r}")

    # A clean run must not gain the key at all, so its presence is the signal.
    clean_stub = _ExecStub({module.STREAM_PATH: transcript(TEXT, RESULT),
                            module.EXIT_CODE_PATH: "0\n"})
    clean_agent = _agent(module)
    clean_stub.bind(clean_agent)
    clean_context = module.AgentContext()
    with _trajectory_write_stubbed(module):
        asyncio.run(clean_agent._record(clean_stub, clean_context))
    clean_metadata = getattr(clean_context, "metadata", None) or {}
    check("error" not in clean_metadata,
          f"a clean run must not carry an error key: {clean_metadata.get('error')!r}")


def check_step_metrics(module) -> None:
    """Per-turn usage and stop_reason must reach the trajectory steps.

    Totals survive today; the per-turn ledger does not — which is why the
    photonic thinking-budget question needed the *Claude* arm's accidental raw
    frames to answer, and why wedged runs could not say which turn spent what.
    The mapping rule is the documented one: `prompt_tokens` includes both cache
    fields (`prompt_tokens_from`), `cached_tokens` is only the hit subset.
    """
    traj = module.build_trajectory(
        transcript(THINKING, ASSIST_USAGE, TOOL_RESULT, TEXT, RESULT), instruction="x")
    assert traj is not None
    stepped = [s for s in traj.steps if getattr(s, "tool_calls", None)]
    check(bool(stepped), "the tool-call turn must produce a step")
    if not stepped:
        return
    first = stepped[0]
    metrics = getattr(first, "metrics", None)
    check(metrics is not None,
          "an assistant frame carrying usage must not flush a step with metrics=None")
    if metrics is not None:
        check(getattr(metrics, "prompt_tokens", None) == 14,
              f"step prompt_tokens must include cache fields like the totals: "
              f"{getattr(metrics, 'prompt_tokens', None)}")
        check(getattr(metrics, "completion_tokens", None) == 5,
              f"step completion_tokens: {getattr(metrics, 'completion_tokens', None)}")
        check(getattr(metrics, "cached_tokens", None) == 3,
              f"step cached_tokens is the hit subset: "
              f"{getattr(metrics, 'cached_tokens', None)}")
    extra = getattr(first, "extra", None) or {}
    check(extra.get("stop_reason") == "tool_use",
          f"stop_reason distinguishes chose-to-stop from ceiling-cut; it must "
          f"survive in step.extra: {extra!r}")

    # Absence stays absence: a transcript whose frames carry no usage must not
    # synthesize zeros (0 would read as a free turn, not a missing telemetry).
    plain = module.build_trajectory(transcript(TEXT, RESULT), instruction="x")
    assert plain is not None
    check(all(getattr(s, "metrics", None) is None
              for s in plain.steps if getattr(s, "source", "") == "agent"),
          "a usage-free transcript must leave step.metrics None")


def check_raw_stream_collected(module) -> None:
    """The transcript itself must be collected, not just its digest.

    ATIF normalizes; when the normalization is what stands accused, only the
    raw frames settle it. The stream used to die with the container — every
    Codape trial lost the receipts the budget analyses run on.
    """
    stream = transcript(TEXT, TOOL_USE, TOOL_RESULT, RESULT)
    stub = _ExecStub({module.STREAM_PATH: stream, module.EXIT_CODE_PATH: "0\n"})
    agent = _agent(module)
    stub.bind(agent)
    with _trajectory_write_stubbed(module):
        asyncio.run(agent._record(stub, module.AgentContext()))
    collected = agent.logs_dir / "codape-stream.jsonl"
    check(collected.exists(),
          "_record must write the raw stream next to trajectory.json; a trial "
          "must not depend on which agent happened to keep session files")
    if collected.exists():
        check(collected.read_text(encoding="utf-8") == stream,
              "the collected stream must be byte-identical, not re-encoded")

    # No transcript, no file: an empty artifact would read as "the run produced
    # nothing" rather than "there was nothing to collect".
    empty_stub = _ExecStub({module.STREAM_PATH: "", module.EXIT_CODE_PATH: "0\n"})
    empty_agent = _agent(module)
    empty_stub.bind(empty_agent)
    with _trajectory_write_stubbed(module):
        asyncio.run(empty_agent._record(empty_stub, module.AgentContext()))
    check(not (empty_agent.logs_dir / "codape-stream.jsonl").exists(),
          "an empty transcript must not be collected as a file")


def check_aborted_stream_collected(module) -> None:
    """A run aborted mid-command must still leave its transcript behind.

    Harbor ends an over-budget trial by cancelling the `run` coroutine while
    Codape is still writing STREAM_PATH inside the container; `_record` only
    runs after `exec_as_agent` returns, so every AgentTimeoutError trial used
    to carry no `codape-stream.jsonl` at all — the one moment the transcript
    is needed to tell a slow model from a stuck engine. Cancellation and a
    transport failure both have to save what exists and re-raise the original
    exception unchanged.
    """
    stream = transcript(TEXT, TOOL_USE, TOOL_RESULT, RESULT)
    agent = _agent(module)
    stub = _ExecStub({"codape-stream.jsonl": stream})
    stub.bind(agent)

    async def cancelled(_environment, command, *, timeout_sec=None, **_kw):
        raise asyncio.CancelledError()

    agent.exec_as_agent = cancelled
    try:
        asyncio.run(agent.run("do it", stub, module.AgentContext()))
    except asyncio.CancelledError:
        pass
    except BaseException as exc:  # noqa: BLE001 - the original type is the point
        check(False, f"a cancelled run raised {type(exc).__name__} instead of cancelling")
        return
    else:
        check(False, "a cancelled run returned normally")
        return
    collected = agent.logs_dir / "codape-stream.jsonl"
    check(collected.exists(),
          "a cancelled run must still collect the raw stream before teardown")
    if collected.exists():
        check(collected.read_text(encoding="utf-8") == stream,
              "the aborted stream must be byte-identical, not re-encoded")

    class _Boom(RuntimeError):
        pass

    failed = _agent(module)
    fstub = _ExecStub({"codape-stream.jsonl": stream})
    fstub.bind(failed)

    async def boom(_environment, command, *, timeout_sec=None, **_kw):
        raise _Boom("docker exec died")

    failed.exec_as_agent = boom
    try:
        asyncio.run(failed.run("do it", fstub, module.AgentContext()))
    except _Boom:
        pass
    except BaseException as exc:  # noqa: BLE001
        check(False, f"a failed exec was replaced by {type(exc).__name__}")
        return
    else:
        check(False, "a failed exec must propagate its exception")
        return
    fcollected = failed.logs_dir / "codape-stream.jsonl"
    check(fcollected.exists(),
          "a failed exec must still collect the raw stream before re-raising")
    if fcollected.exists():
        check(fcollected.read_text(encoding="utf-8") == stream,
              "a failed exec's collected stream must be byte-identical")


def check_local_binary_identity(module) -> None:
    """A trial built from the tree must not be recorded as the release.

    `version` is the tarball to download, so it cannot also name a build of the
    working tree. The adapter used to pass the pin straight through, which
    meant a `--ak binary_path=...` trial wrote `agent_info.version: "v0.2.2"`
    into `result.json` — the release it never ran. That field is what the
    sweep's documents read to establish which binary produced a score
    (`docs/tb-harbor-4.1.md`), so a local-binary sweep would have been recorded
    under a version that appears, on inspection, to be entirely from a
    different commit.

    The fix is Harbor's own mechanism: with no pinned version it calls
    `get_version_command` after setup and records what the container reports.
    This asserts both halves — the pin is dropped, and the command exists and
    parses — because either alone leaves the field wrong.
    """
    handle = _writable_elf()
    try:
        local = _agent(module, binary_path=handle)
        check(local._version is None,
              "a local binary must not carry the release pin as its version, "
              f"got {local._version!r}")

        # An explicit, non-default version is the caller saying which build
        # this is. Dropping that would lose information the sweep wants.
        named = _agent(module, binary_path=handle, version="v0.2.3-rc1")
        check(named._version == "v0.2.3-rc1",
              f"an explicit version must survive, got {named._version!r}")

        # The release path keeps the pin: that is what it downloads.
        pinned = _agent(module, version="v0.2.2")
        check(pinned._version == "v0.2.2",
              f"a release run must keep its pin, got {pinned._version!r}")

        # Dropping the pin is only sound because a release run cannot lose it:
        # with nothing to download it refuses rather than curling
        # `releases/download/None`.
        try:
            _agent(module, version=None)
        except ValueError:
            pass
        else:
            check(False,
                  "a release run with no version must be refused, not rendered "
                  "as releases/download/None")
    finally:
        os.unlink(handle)

    # Harbor's hook, and the parse that makes its answer comparable to a pin.
    # `getattr` rather than attribute access: on an adapter without the hook
    # this group already has one failure, and an AttributeError would abort the
    # rest of it, hiding the metadata assertions below behind the first one.
    get_command = getattr(pinned, "get_version_command", None)
    command = get_command() if get_command else None
    check(command is not None and "codape" in command and "--version" in command,
          f"the version command must ask the installed binary, got {command!r}")
    parse = getattr(pinned, "parse_version", None)
    cases = {
        "codape 0.2.3": "v0.2.3",
        "codape 0.2.3\n": "v0.2.3",
        "codape 0.2.3-rc1": "v0.2.3-rc1",
    }
    for stdout, expected in cases.items() if parse else ():
        got = parse(stdout)
        check(got == expected,
              f"parse_version({stdout!r}) must give {expected!r}, got {got!r}")

    # The trial's own record of which file was measured. Two builds of one
    # commit report one crate version, so the path is the only thing that
    # separates them after the fact.
    stream = transcript(TEXT, RESULT)
    stub = _ExecStub({module.STREAM_PATH: stream, module.EXIT_CODE_PATH: "0\n"})
    agent = _agent(module, binary_path=_writable_elf())
    try:
        stub.bind(agent)
        context = module.AgentContext()
        with _trajectory_write_stubbed(module):
            asyncio.run(agent._record(stub, context))
        metadata = getattr(context, "metadata", None) or {}
        check(metadata.get("local_binary") == str(agent._local_binary),
              "a local-binary run must record which file produced it, "
              f"got {metadata.get('local_binary')!r}")
    finally:
        os.unlink(str(agent._local_binary))

    # A release run must not invent the key: its absence is the signal.
    downloaded = _agent(module)
    stub = _ExecStub({module.STREAM_PATH: stream, module.EXIT_CODE_PATH: "0\n"})
    stub.bind(downloaded)
    context = module.AgentContext()
    with _trajectory_write_stubbed(module):
        asyncio.run(downloaded._record(stub, context))
    metadata = getattr(context, "metadata", None) or {}
    check(metadata.get("local_binary") is None,
          "a release run has no local binary to name, got "
          f"{metadata.get('local_binary')!r}")


def _writable_elf() -> str:
    """A path the adapter accepts as a local binary."""
    handle = tempfile.NamedTemporaryFile(prefix="codape-check-elf-", delete=False)
    handle.write(b"\x7fELF")
    handle.close()
    return handle.name


def check_against_real_harbor(module) -> None:
    """When harbor is installed, validate through its own pydantic models.

    The stub branch proves the adapter's field *names*; this proves they are
    the names harbor accepts, including `extra="forbid"` on every model. Skipped
    entirely when the stub is in play — the stub's objects have no pydantic
    methods, and asserting through them would test the stub, not harbor.
    """
    try:
        from harbor.models.trajectories import Trajectory
    except ImportError:
        print("  (harbor not installed; structural checks only)")
        return
    if not hasattr(Trajectory, "model_validate_json"):
        # The stub is in play: it has no pydantic methods. Asserting through it
        # would test the stub, not harbor.
        print("  (harbor stubbed; structural checks only)")
        return
    traj = module.build_trajectory(
        transcript(THINKING, TEXT, TOOL_USE, TOOL_RESULT, RESULT),
        model_name="m",
        agent_version="v0.2.2",
        instruction="do the task",
    )
    check(traj is not None, "real-harbor: production must not be None")
    if traj is None:
        return
    text = traj.model_dump_json()
    try:
        back = Trajectory.model_validate_json(text)
    except Exception as exc:  # noqa: BLE001 - report, do not crash the check
        check(False, f"harbor rejected the trajectory: {exc}")
        return
    check(len(back.steps) >= 2, "real-harbor: steps must survive a round trip")

    # The new per-step fields must validate against the real pydantic models —
    # field-name typos (`cached` vs `cached_tokens`) are exactly what a stub
    # cannot catch.
    usage_traj = module.build_trajectory(
        transcript(THINKING, ASSIST_USAGE, TOOL_RESULT, RESULT),
        model_name="m", agent_version="v", instruction="i",
    )
    check(usage_traj is not None, "real-harbor: a usage-bearing transcript must build")
    if usage_traj is not None:
        try:
            round_trip = Trajectory.model_validate_json(usage_traj.model_dump_json())
        except Exception as exc:  # noqa: BLE001
            check(False, f"harbor rejected a step with metrics/extra: {exc}")
        else:
            carried = [s for s in round_trip.steps if s.metrics is not None]
            check(bool(carried),
                  "real-harbor: step.metrics must survive the round trip")
    print(f"  validated against harbor: {len(back.steps)} steps, "
          f"{len(text)} bytes")

    # The stub's field list is what lets CI catch a capability typo without
    # harbor installed. It is only worth anything while it matches the real
    # model — otherwise it accepts a field harbor rejects, or rejects one
    # harbor would have taken.
    from harbor.agents.capabilities import AgentCapabilities as RealCapabilities

    real_fields = set(RealCapabilities.model_fields)
    stub_fields = set(getattr(module.CodapeHarborAgent.capabilities, "known_fields", real_fields))
    check(real_fields == stub_fields,
          "the stub's AgentCapabilities field list has drifted from harbor's: "
          f"missing {sorted(real_fields - stub_fields)}, "
          f"extra {sorted(stub_fields - real_fields)}")

    check_mcp_against_real_harbor(module)


def check_mcp_against_real_harbor(module) -> None:
    """Feed Harbor's *own* MCP models to the adapter's mapping.

    The stub branch proves the adapter reads the attributes it names; only the
    real model proves those names and spellings are Harbor's. This is the check
    that would have caught the whole `medical-claims-processing` failure class:
    it constructs the same objects Harbor constructs from a `task.toml` and
    asserts the file Codape is told to read carries them.
    """
    from harbor.models.task.config import MCPServerConfig, merge_mcp_servers

    os.environ["CODAPE_CHECK_MCP_TOKEN"] = "resolved-at-runtime"
    try:
        servers = merge_mcp_servers(
            [
                MCPServerConfig(
                    name="playwright", transport="sse",
                    url="http://playwright-mcp:3080/sse",
                ),
                MCPServerConfig(
                    name="remote", transport="streamable-http",
                    url="https://mcp.example/api",
                    headers={"Authorization": "Bearer ${CODAPE_CHECK_MCP_TOKEN}"},
                ),
                MCPServerConfig(
                    name="local", transport="stdio",
                    command="npx", args=["-y", "server"],
                ),
            ]
        )
        agent = _agent(module)
        agent.mcp_servers = servers
        # Harbor's own resolver has to succeed on these headers, which is also
        # what `_validate_agent_capabilities` would require of the agent.
        header_env = agent.mcp_header_env
        check(bool(header_env.refs.get("remote")),
              "harbor must resolve the header template into a reference")

        command = agent._register_mcp_servers_command()
        check(bool(command), "real-harbor: a config command must be produced")
        # Pull the JSON back out of the shell literal and parse it, rather than
        # substring-matching: the mapping's correctness is the object, not the
        # quoting.
        payload = _json_from_printf(command or "")
        check(payload is not None,
              f"real-harbor: cannot read the JSON back out of {command!r}")
        if payload is not None:
            written = payload.get("mcpServers") or {}
            check(set(written) == {"playwright", "remote", "local"},
                  f"real-harbor: every server must be written: {sorted(written)}")
            check(written.get("playwright", {}).get("type") == "sse",
                  "real-harbor: sse must keep its spelling")
            check(written.get("playwright", {}).get("url")
                  == "http://playwright-mcp:3080/sse",
                  "real-harbor: the url must be carried through")
            # Harbor spells streamable HTTP `streamable-http`; Codape's
            # `McpTransport` aliases it to `http`, so passing it through is
            # what keeps both sides honest without a translation table.
            check(written.get("remote", {}).get("type") == "streamable-http",
                  "real-harbor: streamable-http must pass through unrewritten")
            check(written.get("remote", {}).get("headers", {}).get("Authorization")
                  == "Bearer resolved-at-runtime",
                  "real-harbor: the resolved header value must be in the file")
            check(written.get("local", {}) == {
                "type": "stdio", "command": "npx", "args": ["-y", "server"],
            }, f"real-harbor: a stdio server must map exactly: {written.get('local')}")
        print("  validated against harbor: MCP server mapping")
    finally:
        os.environ.pop("CODAPE_CHECK_MCP_TOKEN", None)


def _json_from_printf(command: str) -> dict | None:
    """Recover the JSON payload from `printf '%s\\n' '<json>' > path`."""
    import shlex

    try:
        tokens = shlex.split(command)
    except ValueError:
        return None
    if not tokens or "printf" not in tokens:
        return None
    index = tokens.index("printf")
    for token in tokens[index + 1:]:
        if token.startswith("%s"):
            continue
        try:
            value = json.loads(token)
        except json.JSONDecodeError:
            continue
        if isinstance(value, dict):
            return value
    return None


class _ExecStub:
    """Stands in for the environment, recording the budget the run asks for.

    `exec_as_agent` is a method on the *agent* in Harbor, not on the
    environment, so `bind` attaches it here; the rest of the calls in `run` and
    `_record` go to the environment. Both are recorded, because a timeout on the
    reads instead of the run would be a different defect.
    """

    def __init__(self, files: dict[str, str] | None = None):
        self.files = files or {}
        self.run_timeouts: list[int | None] = []
        self.exec_calls: list[str] = []
        # What Harbor sets while it runs `install`/`configure`/`run`
        # (`trial.py`, `with_default_user(self.task.config.agent.user)`).
        self.default_user: str | int | None = None

    def _result(self, command: str):
        stdout = next(
            (text for name, text in self.files.items() if name in command), ""
        )

        class _Result:
            return_code = 0
            stderr = ""

        result = _Result()
        result.stdout = stdout
        return result

    async def exec(self, command, *_args, **_kwargs):
        self.exec_calls.append(command)
        return self._result(command)

    async def upload_file(self, *_args, **_kwargs):
        return None

    def bind(self, agent) -> None:
        async def exec_as_agent(_environment, command, *, timeout_sec=None, **_kw):
            self.exec_calls.append(command)
            self.run_timeouts.append(timeout_sec)
            return self._result(command)

        async def exec_as_root(_environment, command, *_args, **_kw):
            return await self.exec(command)

        agent.exec_as_agent = exec_as_agent
        agent.exec_as_root = exec_as_root


def _agent(module, **kwargs):
    return module.CodapeHarborAgent(
        logs_dir=Path(tempfile.mkdtemp(prefix="codape-harbor-check-")),
        model_name="m",
        **kwargs,
    )


def check_timeout(module) -> None:
    """The adapter must not end a run Harbor was still willing to pay for.

    Every task in `terminal-bench/terminal-bench@4.1.0` declares an 8-hour agent
    budget. A fixed ceiling shorter than that ends the run early and reports
    unfinished work as a wrong answer instead of a timeout — which is what the
    previous hardcoded 1740 s would have done on all 66. The default therefore
    imposes no ceiling at all, and a configured one has to leave the exec
    transport room to record the exit status after it fires.
    """
    default = _agent(module)
    command = default._command()
    check("timeout --signal" not in command,
          f"the default must impose no wall clock of its own, got {command!r}")
    check(default._timed_out({"subtype": "interrupted"}) is False,
          "with no configured timeout an interrupted frame cannot be the adapter's doing")

    configured = _agent(module, timeout_sec="28800")
    command = configured._command()
    check("timeout --signal=TERM --kill-after=30 28800 " in command,
          f"a configured timeout must reach the command, got {command!r}")
    # `timeout_sec` has to be a number by the time it reaches the command: the
    # CLI JSON-parses `--ak` values, but a non-JSON one arrives as a string and
    # `int()` on the first real run would raise.
    check(configured._timeout_sec == 28800.0,
          f"the CLI passes agent kwargs as strings: {configured._timeout_sec!r}")
    check(configured._timed_out({"subtype": "interrupted"}) is True,
          "an interrupted frame is a timeout when a timeout was configured")
    check(configured._timed_out({"subtype": "success"}) is False,
          "only the interrupted subtype reads as a timeout")
    check(configured._timed_out(None) is False,
          "a run with no result frame is not a timeout")

    stub = _ExecStub()
    stub.bind(configured)
    asyncio.run(configured.run("do it", stub, module.AgentContext()))
    check(len(stub.run_timeouts) == 1, f"expected one run exec, got {len(stub.run_timeouts)}")
    if stub.run_timeouts:
        budget = stub.run_timeouts[0]
        check(budget is not None and budget > 28800,
              f"the run exec must outlive the inner timeout, got {budget}")

    # With no ceiling the exec is unbounded, so Harbor's timer is the only
    # deadline. An arbitrary transport limit here would be the same defect, one
    # layer down: it would end the run without the exit status being recorded.
    stub = _ExecStub()
    stub.bind(default)
    asyncio.run(default.run("do it", stub, module.AgentContext()))
    if stub.run_timeouts:
        check(stub.run_timeouts[0] is None,
              f"no configured timeout means no exec timeout, got {stub.run_timeouts[0]}")


def check_configure_writes(module) -> None:
    """`configure` must actually issue the writes, not merely know how to.

    The two builders above are pure and easy to get right while the call site
    forgets them — which is exactly the shape of the original defect: the
    capability was absent, so no code path ever asked. This drives `configure`
    through a recording stub and asserts the three files it is responsible for
    (settings, MCP config, prices) each get a command.
    """
    os.environ["CODAPE_CHECK_MCP_TOKEN"] = "t0ken"
    handle = tempfile.NamedTemporaryFile(
        "w", suffix=".json", delete=False, encoding="utf-8"
    )
    try:
        json.dump({"m": {"input_per_million": 1.0, "output_per_million": 2.0,
                         "cache_read_per_million": 0.1,
                         "cache_creation_per_million": 1.0}}, handle)
        handle.close()

        agent = _agent(module, pricing_path=handle.name)
        agent.mcp_servers = [
            _server("playwright", transport="sse", url="http://mcp:3080/sse"),
        ]
        stub = _ExecStub()
        stub.bind(agent)
        asyncio.run(agent.configure(stub))

        joined = "\n".join(stub.exec_calls)
        check("settings.json" in joined, f"configure must write settings: {joined!r}")
        check(module.MCP_CONFIG_PATH in joined,
              f"configure must write the task's MCP servers: {joined!r}")
        check(module.PRICING_PATH in joined,
              f"configure must write the supplied price table: {joined!r}")

        # The spend cap must be a knob, not a constant: a plan-billed channel
        # charges nothing while the cap is computed from real token counts, so
        # the metered-channel fuse cuts only legitimate long runs there —
        # biped-contact-dynamics died on exactly that (Tier C, 2026-12-14).
        check(f'"max_budget_usd": {module.BUDGET_USD}' in joined,
              "the default cap must still be written: "
              + [c for c in stub.exec_calls if "settings.json" in c][0][:200])
        raised = _agent(module, budget_usd=2000)
        raised.mcp_servers = []
        rstub = _ExecStub()
        rstub.bind(raised)
        asyncio.run(raised.configure(rstub))
        rjoined = "\n".join(rstub.exec_calls)
        check('"max_budget_usd": 2000' in rjoined,
              f"budget_usd must reach the seeded settings: "
              + [c for c in rstub.exec_calls if "settings.json" in c][0][:200])
        # A non-numeric cap must fail at construction, not in the container.
        try:
            _agent(module, budget_usd="2O00")
            check(False, "a typo budget must raise at construction")
        except (TypeError, ValueError):
            pass

        # And with neither feature configured, it must write neither file —
        # a stray empty `mcp.json` would be noise in 53 of the 66 tasks.
        bare = _agent(module)
        bare.mcp_servers = []
        stub = _ExecStub()
        stub.bind(bare)
        asyncio.run(bare.configure(stub))
        joined = "\n".join(stub.exec_calls)
        check(module.MCP_CONFIG_PATH not in joined,
              f"no servers must mean no MCP file: {joined!r}")
        check(module.PRICING_PATH not in joined,
              f"no price table must mean no pricing file: {joined!r}")
    finally:
        os.environ.pop("CODAPE_CHECK_MCP_TOKEN", None)
        Path(handle.name).unlink(missing_ok=True)


def check_install_prerequisites(module) -> None:
    """`install` must not assume the task image carries a downloader.

    The first task this adapter was run against — `cargo-flight-dispatch`, base
    `python:3.13-slim-bookworm` — has no `curl`, so the release step exited 127
    before any task work began. Only a real container shows that, and the
    failure looks like an agent that could not start. Harbor's own
    `ensure_system_dependencies` installs through the image's package manager;
    the reference implementation calls it before it curls anything.
    """

    agent = _agent(module, version="v0.2.2")
    calls: list[tuple] = []

    async def ensure_system_dependencies(_environment, dependencies):
        calls.append(tuple(dependencies))

    agent.ensure_system_dependencies = ensure_system_dependencies
    stub = _ExecStub()
    stub.bind(agent)
    asyncio.run(agent.install(stub))

    check(
        calls == [("curl", "ca_certificates", "xz")],
        f"install must ensure its download prerequisites first, got {calls}",
    )
    download = next(
        (c for c in stub.exec_calls if "releases/download" in c), ""
    )
    check(
        bool(download),
        "the release download should run after the prerequisites are in place",
    )
    # A single truncated stream must not fail a whole trial: the first real run
    # died with `curl: (18) HTTP/2 stream 1 was not closed cleanly`. The retry
    # has to be in the download command itself, not assumed of the host.
    check(
        "--retry" in download and "--retry-all-errors" in download,
        "the release download must retry a truncated transfer",
    )


def check_timed_out_raises(module) -> None:
    """An interrupted run must raise Harbor's timeout, not return an answer.

    A returned run is a graded run: Harbor records it as the agent's answer and
    it counts against the score. Only the exception type carries the error
    policy that says "this trial timed out".
    """
    agent = _agent(module, timeout_sec="28800")
    stub = _ExecStub({"codape-stream.jsonl": transcript(INTERRUPTED)})
    stub.bind(agent)
    try:
        asyncio.run(agent.run("do it", stub, module.AgentContext()))
    except module.AgentTimeoutError:
        return
    except Exception as exc:  # noqa: BLE001 - the type is the whole point
        check(False, f"an interrupted run raised {type(exc).__name__}, not AgentTimeoutError")
        return
    check(False, "an interrupted run returned normally instead of raising a timeout")


def check_trajectory_model_name(module) -> None:
    """The trajectory must name the model that actually ran, not Harbor's `-m`.

    `harbor run` without `-m` leaves `agents[0].model_name` **null** for a
    custom agent — that is what the first paid trial's `config.json` held — and
    Codape then falls back to the host's `CODAPE_MODEL`. `_record` used to pass
    `self.model_name` straight into `build_trajectory`, so the ATIF document of
    that run recorded `agent.model_name: null`: the one field Harbor uses to
    label a run, lost, in a document that costs real tokens to produce.

    Asserts on the **argument at the call site**, by intercepting
    `build_trajectory`. Reading the written file would need a real pydantic
    `Trajectory` (`model_dump_json`), and the stub deliberately has none, so
    this check must run without harbor — it is the one that catches a defect
    found on a paid run.
    """
    real = module.build_trajectory
    recorded: list[str | None] = []

    def capture(text, **kwargs):
        recorded.append(kwargs.get("model_name"))
        return None  # nothing to write, which is also a path `_record` handles

    module.build_trajectory = capture
    try:
        model = "deepseek-v4.1-flash"
        os.environ["CODAPE_MODEL"] = model
        try:
            agent = module.CodapeHarborAgent(
                logs_dir=Path(tempfile.mkdtemp(prefix="codape-harbor-model-")),
                model_name=None,
            )
            stub = _ExecStub({"codape-stream.jsonl": transcript(TEXT, RESULT)})
            stub.bind(agent)
            asyncio.run(agent.run("do it", stub, module.AgentContext()))
        finally:
            os.environ.pop("CODAPE_MODEL", None)

        check(recorded == [model],
              f"with no Harbor -m the trajectory must record the model the "
              f"container ran ({model!r}), got {recorded!r}")

        # The other half of the same choice: Harbor's `-m` still wins when it
        # exists, so the fix cannot silently start ignoring an explicit pick.
        recorded.clear()
        agent = module.CodapeHarborAgent(
            logs_dir=Path(tempfile.mkdtemp(prefix="codape-harbor-model-explicit-")),
            model_name="anthropic/claude-sonnet-4-5",
        )
        stub = _ExecStub({"codape-stream.jsonl": transcript(TEXT, RESULT)})
        stub.bind(agent)
        asyncio.run(agent.run("do it", stub, module.AgentContext()))
        check(recorded == ["claude-sonnet-4-5"],
              f"an explicit Harbor model must still win, got {recorded!r}")
    finally:
        module.build_trajectory = real


def _server(name, *, transport="sse", url=None, command=None, args=None,
            headers=None):
    """A stand-in for Harbor's `MCPServerConfig`, with only the fields read."""

    class _Server:
        pass

    server = _Server()
    server.name = name
    server.transport = transport
    server.url = url
    server.command = command
    server.args = list(args or [])
    server.headers = dict(headers or {})
    return server


def check_mcp_servers(module) -> None:
    """A task's MCP servers must reach Codape, and the capability must be claimed.

    Harbor refuses to prepare a trial whose task declares MCP servers unless the
    agent's `capabilities.mcp_servers` is true, and fails **before** the agent
    runs: on 2026-11-26 `medical-claims-processing` — whose `task.toml` declares
    a `playwright` SSE server — died with "Agent 'codape' does not support MCP
    servers" and produced no agent output at all. The declaration and the code
    that honours it are checked together here, because either alone is a lie.
    """
    # `getattr`, not attribute access: the CI stub's `AgentCapabilities` has no
    # fields (it stands in for `extra="forbid"` validation, not for the field
    # list), so a missing capability must read as "not declared" and produce a
    # failure message rather than an AttributeError that aborts the run.
    capabilities = module.CodapeHarborAgent.capabilities
    check(getattr(capabilities, "mcp_servers", False),
          "a task with MCP servers is rejected before the agent runs unless "
          "capabilities.mcp_servers is true")
    check(getattr(capabilities, "mcp_http_headers", False),
          "headers are written into the config file, so they must be claimed")

    # No servers: no file, and no flag pointing at one that does not exist.
    plain = _agent(module)
    plain.mcp_servers = []
    check(plain._command().find("--mcp-config") == -1,
          f"a task with no MCP servers must not pass --mcp-config: {plain._command()!r}")
    check(plain._register_mcp_servers_command() is None,
          "a task with no MCP servers must not write an empty config")

    # A header the task secrets through ${VAR}: the value must land in the
    # file, because Codape sends a header map verbatim and expands no
    # templates (`crates/mcp/src/http.rs`).
    os.environ["CODAPE_CHECK_MCP_TOKEN"] = "s3cret-token-value"
    try:
        agent = _agent(module)
        agent.mcp_servers = [
            _server("playwright", transport="sse",
                    url="http://playwright-mcp:3080/sse"),
            _server("remote", transport="streamable-http",
                    url="https://mcp.example/api",
                    headers={"Authorization": "Bearer ${CODAPE_CHECK_MCP_TOKEN}"}),
            _server("local", transport="stdio", command="npx",
                    args=["-y", "some-mcp-server"]),
        ]
        command = agent._register_mcp_servers_command()
        check(bool(command), "declared servers must produce a config command")
        # The command is shell; read the JSON back out of the quoted literal
        # rather than trusting a substring match.
        check("s3cret-token-value" in (command or ""),
              "a ${VAR} header must be resolved into the file: Codape does not "
              "expand templates in a header map")
        check("mcpServers" in (command or ""), "the file must use the mcpServers key")
        check("streamable-http" in (command or ""),
              "Codape accepts 'streamable-http' as an alias of http, so Harbor's "
              "spelling passes through rather than being rewritten")
        check("chmod 600" in (command or "") and "umask 077" in (command or ""),
              "the config now carries a resolved credential; it must be 0600")
        check("%s" in (command or ""),
              "the JSON must be written by printf, not expanded by the shell")
        check("chown" not in (command or ""),
              "with no agent user the file stays root's — `chown` to root is noise")

        # A task may run its agent as another user (`[agent] user`). Then a
        # root-owned 0600 file is unreadable and Codape starts with no servers,
        # which reads as a broken server rather than a permissions mistake.
        owned = agent._register_mcp_servers_command("agent")
        check("chown agent" in (owned or ""),
              f"a non-root agent user must own the file: {owned!r}")
        as_root = agent._register_mcp_servers_command(0)
        check("chown" not in (as_root or ""),
              "UID 0 needs no chown")

        # The flag has to be on the run command when there are servers.
        run_command = agent._command()
        check("--mcp-config" in run_command and module.MCP_CONFIG_PATH in run_command,
              f"declared servers must be passed through --mcp-config: {run_command!r}")
        # ...and not on a run that has none.
        bare = _agent(module)
        bare.mcp_servers = []
        check("--mcp-config" not in bare._command(),
              "no servers means no --mcp-config")
    finally:
        os.environ.pop("CODAPE_CHECK_MCP_TOKEN", None)


def check_pricing(module) -> None:
    """A supplied price table must reach the file Codape's tracker reads.

    Codape emits no `total_cost_usd` for a model with no price entry, and its
    built-in table is Claude-only. That refusal is correct, and it is why the
    Codape arm of the 2026-11-25 sweep recorded no dollars while the Claude arm
    recorded a figure for every trial — the adapter never supplied the one
    input that resolves it. `CostTracker::new` loads `pricing.json` from
    `CLAUDE_CONFIG_DIR`, which `_env` sets to `CONFIG_DIR`.
    """
    check(module.PRICING_PATH.startswith(module.CONFIG_DIR),
          f"the price table must live in the config home: {module.PRICING_PATH}")

    no_table = _agent(module)
    check(no_table._register_pricing_command() is None,
          "no price table must mean no file, leaving Codape's own refusal intact")

    table = {
        "deepseek-v4.1-flash": {
            "input_per_million": 5.0,
            "output_per_million": 25.0,
            "cache_read_per_million": 0.5,
            "cache_creation_per_million": 5.0,
        }
    }
    handle = tempfile.NamedTemporaryFile(
        "w", suffix=".json", delete=False, encoding="utf-8"
    )
    try:
        json.dump(table, handle)
        handle.close()
        agent = _agent(module, pricing_path=handle.name)
        check(agent._pricing == table,
              f"the table must be read and validated at construction: {agent._pricing!r}")
        command = agent._register_pricing_command()
        check(bool(command), "a supplied table must produce a write command")
        check("deepseek-v4.1-flash" in (command or ""),
              "the table must name the model")
        check("umask 077" in (command or ""),
              "the price file should not be world-readable")
        check("chown agent" in (agent._register_pricing_command("agent") or ""),
              "a non-root agent user must own the price file too")

        # A malformed table has to fail at construction, before a container is
        # built and a task paid for — not show up as a missing dollar figure.
        bad = Path(handle.name).with_suffix(".bad.json")
        bad.write_text(json.dumps({"m": {"input_per_million": 1.0}}), encoding="utf-8")
        try:
            _agent(module, pricing_path=str(bad))
        except ValueError as exc:
            check("cache_read_per_million" in str(exc),
                  f"the error should name the missing rate: {exc}")
        else:
            check(False, "an incomplete price entry must be rejected")

        not_json = Path(handle.name).with_suffix(".txt")
        not_json.write_text("input_per_million: 1.0\n", encoding="utf-8")
        try:
            _agent(module, pricing_path=str(not_json))
        except ValueError:
            pass
        else:
            check(False, "a non-JSON price file must be rejected")

        # A rate the four required names do not cover must survive the read.
        # Codape's `ModelPricing` is a plain serde struct, so an older binary
        # ignores a field it does not know instead of rejecting the file; a
        # reader that dropped it here would make the adapter the thing that
        # loses a future `cache_write_per_million`.
        forward = dict(table)
        forward["deepseek-v4.1-flash"] = {
            **table["deepseek-v4.1-flash"],
            "cache_write_per_million": 6.25,
        }
        extra = Path(handle.name).with_suffix(".extra.json")
        extra.write_text(json.dumps(forward), encoding="utf-8")
        loaded = _agent(module, pricing_path=str(extra))._pricing
        check(
            loaded.get("deepseek-v4.1-flash", {}).get("cache_write_per_million") == 6.25,
            f"a rate beyond the four required names must be carried through: {loaded!r}",
        )

        non_numeric = Path(handle.name).with_suffix(".nonnum.json")
        non_numeric.write_text(
            json.dumps({"m": {**table["deepseek-v4.1-flash"], "cache_write_per_million": "x"}}),
            encoding="utf-8",
        )
        try:
            _agent(module, pricing_path=str(non_numeric))
        except ValueError as exc:
            check("cache_write_per_million" in str(exc),
                  f"the error should name the non-numeric rate: {exc}")
        else:
            check(False, "a non-numeric rate must be rejected, not written to the file")

        # A JSON `true` is the case a bare `float()` hides: it coerces to 1.0,
        # which is a plausible-looking rate that nobody wrote. Rejecting only
        # strings would let a table price a model at $1/M by typo.
        bool_rate = Path(handle.name).with_suffix(".bool.json")
        bool_rate.write_text(
            json.dumps({"m": {**table["deepseek-v4.1-flash"], "output_per_million": True}}),
            encoding="utf-8",
        )
        try:
            coerced = _agent(module, pricing_path=str(bool_rate))._pricing
        except ValueError:
            pass
        else:
            check(False, f"a boolean rate must be rejected, not coerced: {coerced!r}")

        try:
            _agent(module, pricing_path=str(Path(handle.name).with_suffix(".absent")))
        except FileNotFoundError:
            pass
        else:
            check(False, "a missing price file must be an error, not silently ignored")
    finally:
        for path in (handle.name,):
            Path(path).unlink(missing_ok=True)


def check_verbose_tool_input(module) -> None:
    """The stream must carry each call's arguments, not just a summary.

    Without `--verbose-tool-input` a `tool_use` frame holds
    `{"summary": "Running a command"}` (`repl.rs`, `protocol_frame`), so the
    ATIF trajectory built from the stream names the tool and nothing else — a
    300-call run whose trajectory cannot say which command failed, which is the
    analysis the trajectory exists for. `run_swebench.py` has always passed the
    flag; this adapter did not.
    """
    check("--verbose-tool-input" in _agent(module)._command(),
          f"the run command must ask for the call arguments: {_agent(module)._command()!r}")


def check_skills(module) -> None:
    """A task's skills directory must reach Codape's discovery, and be claimed.

    Same shape as the MCP defect: Harbor raises in
    `_validate_agent_capabilities` for a task that declares `skills_dir`
    unless the agent claims `capabilities.skills`, so
    `cumulative-layout-shift` produced no agent output at all on 2026-11-26.
    The gate looks at the *declaration*, not at whether the directory exists —
    so the claim and the code that honours it are checked together.

    The link is the part that is easy to get wrong: Codape's roots are
    `<config home>/skills`, `<repo>/.codape/skills`, plugins and bundled, none
    of which is Harbor's `skills_dir`. A copy would drop the sibling files of
    the directory form of a skill, which is the form the one shipped 4.1 skill
    uses.
    """
    capabilities = module.CodapeHarborAgent.capabilities
    check(getattr(capabilities, "skills", False),
          "a task that declares skills_dir is rejected before the agent runs "
          "unless capabilities.skills is true")

    # A missing method must read as a failure, not abort the run with an
    # AttributeError: this file's whole point is that one bad assertion still
    # reports the rest.
    handler = getattr(_agent(module), "_register_skills_command", None)
    check(handler is not None,
          "the adapter must implement _register_skills_command: declaring "
          "capabilities.skills without it runs every skills task with no skills")
    if handler is None:
        return

    # No skills_dir: no link, so no directory appears in the config home that
    # the task never asked for.
    plain = _agent(module)
    plain.skills_dir = None
    check(plain._register_skills_command() is None,
          "a task with no skills_dir must not create a skills link")

    agent = _agent(module)
    agent.skills_dir = "/app/some-task/.agents/skills"
    command = agent._register_skills_command() or ""
    check(bool(command), "a declared skills_dir must produce a command")
    check(f"{module.CONFIG_DIR}/skills" in command,
          f"the link must land on Codape's user skill root: {command!r}")
    check("/app/some-task/.agents/skills" in command,
          f"the link must point at the task's directory: {command!r}")
    check("ln -s" in command,
          f"a symlink, not a copy: copying drops a directory skill's siblings: {command!r}")
    # Harbor raises on the declaration alone, so a task can name a path its
    # image never populated. Linking to nothing would claim skills were handed
    # over when none were.
    check("-e " in command,
          f"the link must be conditional on the directory existing: {command!r}")
    check("rm -rf" in command,
          f"a stale link from an earlier run must be cleared: {command!r}")

    # A path with a space or a quote would otherwise break the shell.
    odd = _agent(module)
    odd.skills_dir = "/app/a task/it's here/skills"
    odd_command = odd._register_skills_command() or ""
    check("it's" not in odd_command,
          f"the path must be quoted for the shell: {odd_command!r}")


def _capability_fields(capabilities) -> tuple[str, ...]:
    """Harbor's capability field names, in stub mode or against the real model.

    The stub carries the list as `known_fields`; the real pydantic model
    exposes it as `model_fields` on the class. Both are the same tuple of
    names, and `check_against_real_harbor` asserts they still agree.
    """
    names = getattr(capabilities, "known_fields", None)
    if names is not None:
        return tuple(names)
    return tuple(type(capabilities).model_fields)


def check_capability_coverage(module) -> None:
    """Every capability the adapter claims must have code behind it.

    The 2026-11-25 sweep lost two tasks to the same defect in two slots: the
    adapter declared less than Codape can do, Harbor raised in
    `_validate_agent_capabilities` before any agent code ran, and the trial
    recorded a `ValueError` that reads like a harness problem. Both were found
    by a paid run; neither is visible from the adapter alone.

    So this walks Harbor's own capability list and demands a decision on each:
    either it is declared *and* the adapter has the code that honours it, or it
    is not declared and there is a reason that is written down. Claiming one
    with nothing behind it is the failure the other checks cannot see — a
    wrong `capabilities.skills = True` would run every skills task without its
    skills and score the absence.
    """
    declared = {
        name
        for name in _capability_fields(module.CodapeHarborAgent.capabilities)
        if getattr(module.CodapeHarborAgent.capabilities, name, False)
    }
    agent = _agent(module)
    # `--mcp-config` only appears when there are servers, so the probe needs a
    # server; an agent with none is the case `check_mcp_servers` already covers.
    agent.mcp_servers = [
        _server("probe", transport="sse", url="http://probe/sse")
    ]

    # Each claim paired with the code that makes it true.
    honoured = {
        "atif": hasattr(module, "build_trajectory"),
        "base_url": module.CodapeHarborAgent.MODEL_CONNECTION is not None,
        "mcp_servers": hasattr(agent, "_register_mcp_servers_command")
        and "--mcp-config" in agent._command(),
        "mcp_http_headers": _mcp_writes_headers(module),
        "skills": hasattr(agent, "_register_skills_command"),
    }
    for name in sorted(declared):
        check(honoured.get(name, False),
              f"capability {name!r} is declared but nothing in the adapter "
              f"implements it")

    # The reverse direction, as a written decision rather than an omission.
    # These are genuinely absent: Codape has no session handoff, no per-skill
    # config file, no reasoning-effort capability surface to Harbor, and no
    # trajectory-loading entry point. Windows cannot be run by the released
    # binary's container at all.
    deliberately_absent = {
        "resume",
        "load_native_trajectory",
        "load_atif_trajectory",
        "handoff",
        "native_config",
        "native_web_tools",
        "reasoning_effort",
        "windows",
    }
    # A declaration inside that set is a contradiction: either the adapter grew
    # the code (then the name moves out of this set) or it claims something
    # false.
    contradictions = sorted(declared & deliberately_absent)
    check(not contradictions,
          f"declared but listed as deliberately absent: {contradictions}")


def _mcp_writes_headers(module) -> bool:
    """Whether the MCP config path carries headers, as the flag claims."""
    os.environ["CODAPE_CHECK_HEADER_PROBE"] = "v"
    try:
        agent = _agent(module)
        agent.mcp_servers = [
            _server("s", transport="sse", url="http://h/sse",
                    headers={"Authorization": "Bearer ${CODAPE_CHECK_HEADER_PROBE}"})
        ]
        return "Authorization" in (agent._register_mcp_servers_command() or "")
    finally:
        os.environ.pop("CODAPE_CHECK_HEADER_PROBE", None)


def main() -> int:
    module = load_adapter()
    print("harbor adapter: ATIF conversion")
    for name, function in (
        ("model_env", check_model_env),
        ("build", check_build),
        ("multi_turn", check_multi_turn),
        ("metrics", check_metrics),
        ("step_metrics", check_step_metrics),
        ("raw_stream_collected", check_raw_stream_collected),
        ("aborted_stream_collected", check_aborted_stream_collected),
        ("failure_is_attributable", check_failure_is_attributable),
        ("timeout", check_timeout),
        ("mcp_servers", check_mcp_servers),
        ("pricing", check_pricing),
        ("verbose_tool_input", check_verbose_tool_input),
        ("skills", check_skills),
        ("capability_coverage", check_capability_coverage),
        ("configure_writes", check_configure_writes),
        ("install_prerequisites", check_install_prerequisites),
        ("timed_out_raises", check_timed_out_raises),
        ("trajectory_model_name", check_trajectory_model_name),
        ("local_binary_identity", check_local_binary_identity),
        ("against_real_harbor", check_against_real_harbor),
    ):
        run_check(name, lambda: function(module))
    if FAILURES:
        print(f"\n{len(FAILURES)} failure(s):")
        for failure in FAILURES:
            print(f"  - {failure}")
        return 1
    print("  ok")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
