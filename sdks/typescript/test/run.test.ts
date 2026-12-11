/**
 * The wrapper's own behavior, against a scripted agent: what it skips, what it
 * answers, and what it writes when a host cannot answer.
 *
 * `fake-agent.mjs` is deliberately hostile in the ways the protocol allows —
 * non-JSON lines, a JSON array, an object with no `type`, a frame kind from a
 * later version, and two `result` frames for one turn. Those are the cases
 * docs/agent-protocol.md promises a tolerant reader survives, and a wrapper is
 * where they actually bite.
 */

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import test from 'node:test';
import { fileURLToPath } from 'node:url';

import { CodapeRun, kindOf } from '../src/index.ts';
import type {
  ControlRequestFrame,
  RunOptions,
  Elicitation,
  ProtocolMessage,
  SystemFrame,
} from '../src/index.ts';

const fake = fileURLToPath(new URL('./fake-agent.mjs', import.meta.url));

/** The shared conformance vectors both SDK fixtures replay. */
const vectors = JSON.parse(
  readFileSync(fileURLToPath(new URL('../../conformance/stream-json-v1.json', import.meta.url)), 'utf8'),
) as {
  expect: { yielded_types: string[]; result_count: number };
  host_writes: Record<string, unknown>[];
  outbound_init: { capabilities: Record<string, boolean> };
};

/**
 * Every expected field is present and equal; extra fields are the host's own
 * wording (an empty `message`, an explicit `other_text`) and not protocol.
 */
function matchesSubset(actual: unknown, expected: unknown): boolean {
  if (Array.isArray(expected)) {
    return (
      Array.isArray(actual) &&
      actual.length === expected.length &&
      expected.every((item, index) => matchesSubset(actual[index], item))
    );
  }
  if (expected !== null && typeof expected === 'object') {
    if (actual === null || typeof actual !== 'object') return false;
    const record = actual as Record<string, unknown>;
    return Object.entries(expected as Record<string, unknown>).every(([key, value]) =>
      matchesSubset(record[key], value),
    );
  }
  return actual === expected;
}

/** Frames the protocol actually produced, without the fixture's own echoes. */
function protocolFrames(frames: ProtocolMessage[]): ProtocolMessage[] {
  return frames.filter((frame) => (frame as { subtype?: string }).subtype !== 'host_line');
}

const options = {
  bin: process.execPath,
  argv: [fake],
};

/** A frame the fake agent echoed back from the SDK's stdin. */
type Written = {
  type: string;
  id?: string;
  response?: {
    request_id?: string;
    subtype?: string;
    error?: string;
    response?: { behavior?: string; elicitation?: { answers?: unknown } };
  };
};

/** Collect a run's frames and the lines it wrote back to the agent. */
async function drive(
  overrides: Partial<{
    onApproval: (request: ControlRequestFrame) => ReturnType<NonNullable<RunOptions['onApproval']>>;
    onElicitation: (request: ControlRequestFrame) => Elicitation;
    onRaw: (direction: 'in' | 'out', line: string) => void;
  }> = {},
): Promise<{ frames: ProtocolMessage[]; written: Written[] }> {
  const run = CodapeRun.start('hello', {
    ...options,
    onApproval: overrides.onApproval ?? (() => 'deny'),
    onElicitation: overrides.onElicitation ?? (() => ({
      behavior: 'respond',
      answers: [{ header: 'q', selected: ['A'] }],
    })),
    onRaw: overrides.onRaw,
  });
  const frames: ProtocolMessage[] = [];
  for await (const frame of run.frames()) {
    frames.push(frame);
    // The fake agent waits for three writes before it closes the turn, so the
    // press is part of the fixture's contract, not an extra.
    if (frame.type === 'system' && frame.subtype === 'mod_ui') run.press('go');
  }
  const written = frames
    .filter((frame) => frame.type === 'system' && frame.subtype === 'host_line')
    .map<Written>((frame) => JSON.parse(String((frame as unknown as SystemFrame & { line: string }).line)));
  await run.close();
  return { frames, written };
}

test('a handshake arrives before any content frame, and names the capabilities', async () => {
  const run = CodapeRun.start('hello', options);
  const handshake = await run.handshake;
  await run.close();
  assert.equal(handshake?.subtype, 'init');
  assert.equal(handshake?.protocol_version, 1);
  // Compared against the vector's own handshake rather than a copy of it here, so
  // the fixture cannot drift from what the test claims it proves.
  assert.deepEqual(handshake?.capabilities, vectors.outbound_init.capabilities);
});

test('junk and unknown frame kinds are skipped rather than raised', async () => {
  const { frames } = await drive();
  const yielded = protocolFrames(frames).map((frame) => frame.type);
  assert.ok(
    !(frames.map((frame) => frame.type) as string[]).includes('from_a_future_version'),
    'unknown kinds are skipped',
  );
  // The sequence comes from the shared vectors, not from a list kept beside the
  // assertion — a fixture-local expectation would only prove the fixture agrees
  // with itself.
  assert.deepEqual(
    yielded,
    vectors.expect.yielded_types,
    frames.map((frame) => `${frame.type}:${(frame as SystemFrame).subtype ?? ''}`).join(' '),
  );
});

test('one result closes the stream, even when the writer sends two', async () => {
  const { frames } = await drive();
  const results = frames.filter((frame) => frame.type === 'result');
  assert.equal(
    results.length,
    vectors.expect.result_count,
    'a duplicate result would end a turn twice',
  );
  const first = results[0];
  assert.equal(first?.type === 'result' ? first.result : null, 'done');
});

test('an approval and an elicitation are answered on the channel that asked', async () => {
  const { written } = await drive();
  assert.equal(
    written.length,
    vectors.host_writes.length,
    `expected ${vectors.host_writes.length} writes, saw ${written.length}`,
  );
  for (const [index, expected] of vectors.host_writes.entries()) {
    assert.ok(
      matchesSubset(written[index], expected),
      `write ${index} does not satisfy ${JSON.stringify(expected)}: ${JSON.stringify(written[index])}`,
    );
  }
  const [approval, question] = written;
  assert.equal(approval?.response?.request_id, 'r1');
  assert.equal(approval?.response?.response?.behavior, 'deny');
  assert.equal(question?.response?.request_id, 'e1');
  assert.deepEqual(question?.response?.response?.elicitation?.answers, [
    { header: 'q', selected: ['A'] },
  ]);
});

test('a host that cannot answer says so, which fails the call closed', async () => {
  const { written } = await drive({
    onApproval: () => {
      throw new Error('this host will not decide');
    },
  });
  const refusal = written[0];
  assert.equal(refusal?.response?.subtype, 'error', JSON.stringify(refusal));
  assert.match(String(refusal?.response?.error), /will not decide/);
  // The other request is still answered, so one bad handler does not strand a turn.
  assert.equal(written[1]?.response?.response?.behavior, 'respond');
});

test('a press carries only the button id and waits for nothing', async () => {
  const { written } = await drive();
  const press = written[2];
  assert.deepEqual(press, { type: 'mod_action', id: 'go' } satisfies Written);
});

test('the raw observer reports what the tolerant reader discards', async () => {
  const seen: Array<[string, string]> = [];
  // Through `drive`, so the fixture's own contract (it closes the turn only after
  // the host presses the mod button) is not reimplemented here badly.
  const { frames } = await drive({ onRaw: (direction, line) => seen.push([direction, line]) });
  const inbound = seen.filter(([direction]) => direction === 'in').map(([, line]) => line.trim());

  // The fixture replays the conformance vectors' hostile lines, each of which is
  // *valid JSON* and still not a frame: a quoted string, an array, an object with no
  // `type`, a kind from a later version. `frames()` yields none of them — that is the
  // reader rule — so the only way a host can assert it survived them is to see them,
  // which is what this hook is for.
  const discarded = [
    'this line is not json at all',
    '[1,2,3]',
    'unparseable_object_without_type',
    'from_a_future_version',
  ];
  for (const marker of discarded) {
    assert.ok(
      inbound.some((line) => line.includes(marker)),
      `"${marker}" reached the reader but not the observer: ${inbound.length} lines`,
    );
  }
  for (const marker of discarded) {
    assert.ok(
      !frames.some((frame) => JSON.stringify(frame).includes(marker)),
      `"${marker}" must not surface as a frame`,
    );
  }

  const outbound = seen.filter(([direction]) => direction === 'out').map(([, line]) => line);
  assert.ok(outbound.every((line) => line.endsWith('\n')), 'a written line keeps its newline');
  assert.ok(
    outbound.some((line) => line.includes('"behavior":"deny"')),
    `the approval denial is on the record as written: ${outbound.join(' | ')}`,
  );
  assert.ok(
    outbound.some((line) => line.includes('"elicitation"') && line.includes('"behavior":"respond"')),
    'the elicitation answer too, nested as the protocol spells it',
  );
  assert.ok(
    outbound.some((line) => line.includes('"type":"mod_action"')),
    'and the button press, the one frame a host writes that answers nothing',
  );

  // Order is part of the contract: the run begins with the agent speaking, and the
  // handshake precedes anything the client writes.
  assert.equal(seen[0]?.[0], 'in');
  assert.ok(inbound[0]?.includes('"subtype":"init"'), 'the handshake is the first line');
});

test('kindOf names the field a host switches on, identically to Python', () => {
  assert.equal(kindOf({ type: 'query_done' } as never), 'query_done', 'a reply is tagged by type');
  assert.equal(kindOf({ event: 'session_ready' } as never), 'session_ready', 'a push is tagged by event');
  assert.equal(kindOf({} as never), 'frame', 'anything else is named, not crashed on');
  // Truthiness rather than `??`: an empty tag falls through. The Python client reads
  // `frame.get("type") or frame.get("event") or "frame"`, and two SDKs that disagree
  // here would give a host two different answers for one frame.
  assert.equal(kindOf({ type: '', event: 'idle_warning' } as never), 'idle_warning');
});
