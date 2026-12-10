/**
 * The daemon transport against the real binary: a `codape serve` process, found
 * through the state file it writes, driven over its WebSocket.
 *
 *     cargo build -p codape-cli --bins
 *     CODAPE_BIN=target/debug/codape \
 *     CODAPE_STATIC_BIN=target/debug/static-anthropic-server \
 *     CODAPE_SDK_REQUIRE_E2E=1 npm test
 *
 * Every test here is a claim about the *documented* contract in
 * docs/server-protocol.md — the ack's version, one connection per session, a
 * session surviving its socket, resumable transcripts, mod buttons — checked
 * against the daemon rather than against this SDK's own types.
 */

import assert from 'node:assert/strict';
import { spawn, type ChildProcess } from 'node:child_process';
import { mkdir, mkdtemp, writeFile } from 'node:fs/promises';
import { existsSync, readFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { fileURLToPath } from 'node:url';
import test, { after, before } from 'node:test';

import { CodapeSession, DaemonError } from '../src/index.ts';
import type { DaemonFrame, TurnResult } from '../src/index.ts';

const bin = process.env['CODAPE_BIN'];
const providerBin = process.env['CODAPE_STATIC_BIN'];
const responses = fileURLToPath(new URL('../../../tests/responses.json', import.meta.url));

function requireBinaries(): string | boolean {
  if (bin && providerBin) return false;
  if (process.env['CODAPE_SDK_REQUIRE_E2E'] === '1') {
    throw new Error('CODAPE_SDK_REQUIRE_E2E=1 but CODAPE_BIN / CODAPE_STATIC_BIN are missing');
  }
  return 'set CODAPE_BIN and CODAPE_STATIC_BIN to exercise the real daemon';
}

interface Harness {
  /** The `ws://` URL from the daemon's own state file. */
  url: string;
  /** The token the daemon minted for loopback clients. */
  token: string;
  /** The state file path, so a test can assert what the daemon recorded. */
  statePath: string;
  /** The workspace the daemon was started in — where transcripts live. */
  workspace: string;
  stderr(): string;
}

interface DaemonHandle {
  harness: Harness;
  stop: () => void;
}

let providerUrl = '';
let providerChild: ChildProcess | null = null;
const daemons: ChildProcess[] = [];

/** One static provider for the file, on the same reasoning as the run E2E. */
async function startProvider(): Promise<{ url: string; child: ChildProcess }> {
  const child = spawn(providerBin!, ['--port', '0', '--responses', responses], {
    stdio: ['ignore', 'ignore', 'pipe'],
  });
  const address = await new Promise<string>((resolve, reject) => {
    let buffered = '';
    const timer = setTimeout(() => reject(new Error('the provider never announced a port')), 15_000);
    child.stderr!.setEncoding('utf8');
    child.stderr!.on('data', (chunk: string) => {
      buffered += chunk;
      const match = /listening on (\S+)/.exec(buffered);
      if (match?.[1]) {
        clearTimeout(timer);
        resolve(match[1]);
      }
    });
    child.once('exit', (code) => {
      clearTimeout(timer);
      reject(new Error(`the provider exited early (${code})`));
    });
  });
  return { url: `http://${address}`, child };
}

before(async () => {
  if (requireBinaries() !== false) return;
  const started = await startProvider();
  providerUrl = started.url;
  providerChild = started.child;
});

after(() => {
  for (const daemon of daemons.splice(0)) daemon.kill('SIGKILL');
  providerChild?.kill('SIGKILL');
  providerChild = null;
});

/**
 * Start a daemon on port 0 and read back what it recorded.
 *
 * No `CODAPE_API_KEYS`, so the daemon takes the loopback path the docs describe:
 * it mints a token and writes it into `daemon.pid` — which is also what the SDK's
 * {@link CodapeSession.fromStateFile} is for, so the test exercises the discovery
 * path a real editor uses rather than a URL assembled by hand.
 */
async function startDaemon(options: { mods?: string } = {}): Promise<DaemonHandle> {
  const home = await mkdtemp(`${tmpdir()}/codape-daemon-home-`);
  const workspace = await mkdtemp(`${tmpdir()}/codape-daemon-ws-`);
  // A first run asks the person things, on the stdin a served session has no use
  // for. Seeded, so the daemon comes up ready.
  await writeFile(
    `${home}/settings.json`,
    JSON.stringify({ config_version: 4, telemetry_enabled: false }),
  );

  const env: Record<string, string> = {
    PATH: process.env['PATH'] ?? '/usr/bin:/bin',
    HOME: process.env['HOME'] ?? home,
    ANTHROPIC_API_KEY: 'mock',
    ANTHROPIC_BASE_URL: providerUrl,
    ANTHROPIC_MODEL: 'claude-sonnet-4-6',
    CLAUDE_CONFIG_DIR: home,
    CODAPE_LOG: 'off',
    CODAPE_SERVER_NO_PERSIST: '1',
  };
  if (options.mods) {
    env['CODAPE_MODS'] = '1';
    env['CODAPE_MODS_DIR'] = options.mods;
  }

  const child = spawn(bin!, ['serve', '--port', '0'], {
    cwd: workspace,
    env,
    stdio: ['ignore', 'ignore', 'pipe'],
  });
  daemons.push(child);
  let errorLog = '';
  child.stderr!.setEncoding('utf8');
  child.stderr!.on('data', (chunk: string) => {
    errorLog += chunk;
    if (errorLog.length > 32_768) errorLog = errorLog.slice(-16_384);
  });
  child.once('exit', (code) => {
    if (code !== 0 && code !== null) errorLog += `\n[daemon exited with ${code}]`;
  });

  const statePath = `${home}/daemon.pid`;
  const deadline = Date.now() + 30_000;
  for (;;) {
    if (existsSync(statePath)) {
      const raw = readFileSync(statePath, 'utf8');
      try {
        const state = JSON.parse(raw) as { address?: string; token?: string; version?: number };
        if (state.address && state.token) {
          return {
            harness: {
              url: `ws://${state.address}`,
              token: state.token,
              statePath,
              workspace,
              stderr: () => errorLog,
            },
            stop: () => child.kill('SIGKILL'),
          };
        }
      } catch {
        // A bare PID is a daemon that has not bound yet; keep waiting.
      }
    }
    if (Date.now() > deadline) {
      throw new Error(`the daemon wrote no usable state file in 30s; stderr:\n${errorLog.slice(-1500)}`);
    }
    await new Promise((resolve) => setTimeout(resolve, 100));
  }
}

/**
 * A mod that reports the surface it is running in.
 *
 * `e.surface` is how a mod decides whether to draw something at all, so a served
 * session has to be able to tell it the truth — which is what the auth frame's
 * `surface` field is for. Nothing but a real daemon can show that the value
 * travelled from the client through the socket into the mod realm, so this is the
 * test that carries the feature.
 */
async function writeSurfaceMod(dir: string): Promise<void> {
  await writeFile(
    `${dir}/surface.js`,
    'function register(on) { on("UserPromptSubmit", "*", function ($, e) {' +
      ' $.ui.render($.ui.text("surface=" + e.surface +' +
      ' " interactive=" + e.surfaceCapabilities.interactive +' +
      ' " mouse=" + e.surfaceCapabilities.mouse, "dim")); }); }',
  );
}

/** A frame of the kind the SDK narrows on. */
function kindOf(frame: DaemonFrame): string {
  const shape = frame as { type?: string; event?: string };
  return shape.type ?? shape.event ?? 'frame';
}

function kinds(frames: readonly DaemonFrame[]): string[] {
  return frames.map(kindOf);
}

test(
  'the state file and the ack agree on the session and the protocol version',
  { skip: requireBinaries(), timeout: 120_000 },
  async () => {
    const { harness, stop } = await startDaemon();
    try {
      const session = await CodapeSession.fromStateFile(harness.statePath);
      assert.equal(session.protocolVersion, 1, 'the ack names the version in force');
      assert.match(session.sessionId, /^sess_/);
      const state = JSON.parse(readFileSync(harness.statePath, 'utf8')) as { version?: number };
      assert.equal(state.version, session.protocolVersion, 'the file and the socket agree');
      assert.equal(await session.ping(), true);
      session.close();
    } finally {
      stop();
    }
  },
);

test(
  'a served query streams an answer and closes with a reason',
  { skip: requireBinaries(), timeout: 120_000 },
  async () => {
    const { harness, stop } = await startDaemon();
    try {
      const session = await CodapeSession.connect({ url: harness.url, token: harness.token });
      const turn = await session.query('hello');
      assert.equal(turn.reason, 'completed');
      assert.match(turn.answer, /Hello/, `the answer reached the client: ${turn.answer.slice(0, 80)}`);
      assert.ok(kinds(turn.frames).includes('stream_chunk'), 'the answer streamed');
      session.close();
    } finally {
      stop();
    }
  },
);

test(
  'a permission prompt reaches the client and its answer is recorded',
  { skip: requireBinaries(), timeout: 180_000 },
  async () => {
    const { harness, stop } = await startDaemon();
    try {
      const asked: string[] = [];
      const session = await CodapeSession.connect({
        url: harness.url,
        token: harness.token,
        onPermission: (prompt) => {
          asked.push(prompt.tool);
          return 'denied';
        },
      });
      const turn = await session.query('run a command with sudo');
      const prompts = turn.frames.filter((frame) => kindOf(frame) === 'permission_request');
      assert.ok(prompts.length > 0, `no prompt arrived; frames: ${kinds(turn.frames).join(' ')}`);
      const prompt = prompts[0] as Extract<DaemonFrame, { type: 'permission_request' }>;
      assert.equal(prompt.tool, 'Bash');
      assert.ok(prompt.request_id, 'a prompt carries the id its answer must name');
      assert.deepEqual(asked, ['Bash']);
      assert.ok(
        kinds(turn.frames).includes('permission_recorded'),
        `the answer was not acknowledged; frames: ${kinds(turn.frames).join(' ')}`,
      );
      assert.equal(turn.reason, 'completed');
      session.close();
    } finally {
      stop();
    }
  },
);

test(
  'an elicitation carries its questions and an answer lets the turn close',
  { skip: requireBinaries(), timeout: 180_000 },
  async () => {
    const { harness, stop } = await startDaemon();
    try {
      let headers: string[] = [];
      const session = await CodapeSession.connect({
        url: harness.url,
        token: harness.token,
        // The scripted model asks again and reaches for Bash on the way back, so
        // this turn needs both handlers: an unanswered prompt is a turn that
        // waits, by design (docs/server-protocol.md), which is why a host that
        // cannot prompt still has to answer.
        onPermission: () => 'denied',
        onElicitation: (prompt) => {
          headers = prompt.questions.map((question) => question.header);
          const first = prompt.questions[0];
          return { selected: [first?.options[0]?.label ?? 'Continue'] };
        },
      });
      const turn = await session.query('elicit a choice');
      const questions = turn.frames.filter((frame) => kindOf(frame) === 'elicitation_request');
      assert.ok(questions.length > 0, `no question arrived; frames: ${kinds(turn.frames).join(' ')}`);
      assert.equal(turn.reason, 'completed', 'answering the question let the turn close');
      assert.ok(headers.length > 0 && headers[0] !== undefined, 'the question carried a header');
      session.close();
    } finally {
      stop();
    }
  },
);

test(
  'a session survives its socket, and a second client is refused while it is held',
  { skip: requireBinaries(), timeout: 120_000 },
  async () => {
    const { harness, stop } = await startDaemon();
    try {
      const first = await CodapeSession.connect({ url: harness.url, token: harness.token });
      const id = first.sessionId;

      // One connection per session: the holder has not let go yet.
      await assert.rejects(
        () => CodapeSession.connect({ url: harness.url, token: harness.token, session: id }),
        (error: unknown) =>
          // The code, not the prose: busy is worth retrying, a bad key is not.
          error instanceof DaemonError &&
          /busy/.test(error.message) &&
          error.code === 'session_busy',
        'a live session must refuse a second client rather than share it',
      );

      first.close();
      await new Promise((resolve) => setTimeout(resolve, 300));
      const again = await CodapeSession.connect({ url: harness.url, token: harness.token, session: id });
      assert.equal(again.sessionId, id, 'the reconnect returned to the same session');
      // And the daemon lists it as attached, which is how a surface decides
      // between reattaching and resuming.
      const { sessions } = await again.sessions();
      const mine = sessions.find((entry) => entry.id === id);
      assert.ok(mine, 'the caller’s own session is listed');
      assert.equal(mine?.attached, true);
      again.close();
    } finally {
      stop();
    }
  },
);

test(
  'a transcript in the daemon workspace is listed and becomes a live session',
  { skip: requireBinaries(), timeout: 120_000 },
  async () => {
    const { harness, stop } = await startDaemon();
    try {
      // The line format is the transcript store's: externally tagged `role` and
      // `content`, which is what `list_sessions` reports as resumable and
      // `resume_session` reads back.
      const dir = `${harness.workspace}/.codape/transcripts`;
      await mkdir(dir, { recursive: true });
      await writeFile(
        `${dir}/transcript_1.jsonl`,
        [
          { role: 'User', content: { Text: 'earlier question' } },
          { role: 'Assistant', content: { Text: 'earlier answer' } },
        ]
          .map((entry) => JSON.stringify(entry))
          .join('\n') + '\n',
      );

      const session = await CodapeSession.connect({ url: harness.url, token: harness.token });
      const { resumable } = await session.sessions();
      assert.ok(
        resumable.some((entry) => entry.id === 'transcript_1'),
        `the transcript is resumable; saw: ${resumable.map((entry) => entry.id).join(', ')}`,
      );

      const resumed = await session.resume('transcript_1');
      assert.match(resumed, /^sess_/);
      assert.notEqual(resumed, session.sessionId, 'a resume starts a session, it does not hijack one');

      session.close();
      // The resumed session is detached until a client attaches to it.
      await new Promise((resolve) => setTimeout(resolve, 300));
      const client = await CodapeSession.connect({ url: harness.url, token: harness.token, session: resumed });
      const turn = await client.query('hello');
      assert.equal(turn.reason, 'completed');
      client.close();
    } finally {
      stop();
    }
  },
);

/**
 * A declared surface reaches the mod, and the capabilities stay the daemon's.
 *
 * The two assertions are the two halves of the design: the host's *name* is its own
 * to claim, while `interactive`/`mouse` describe the transport, so a client cannot
 * talk a mod into drawing a pointer affordance that the socket can never deliver.
 */
test(
  'a declared surface reaches the mod and capabilities stay the transport\u2019s',
  { skip: requireBinaries(), timeout: 180_000 },
  async () => {
    const mods = await mkdtemp(`${tmpdir()}/codape-daemon-surface-`);
    await writeSurfaceMod(mods);
    const { harness, stop } = await startDaemon({ mods });
    try {
      const session = await CodapeSession.connect({
        url: harness.url,
        token: harness.token,
        surface: 'ide',
      });
      const collected: DaemonFrame[] = [];
      session.onFrame((frame) => collected.push(frame));
      await session.query('hello');
      session.close();

      const tree = collected.find(
        (frame) => kindOf(frame) === 'mod_ui' && JSON.stringify(frame).includes('surface='),
      );
      assert.ok(tree, `no surface tree arrived: ${collected.map(kindOf).join(' ')}`);
      const text = JSON.stringify(tree);
      assert.ok(text.includes('surface=ide'), `the host's name reached the mod: ${text}`);
      assert.ok(text.includes('interactive=true'), `a press crosses the socket: ${text}`);
      assert.ok(text.includes('mouse=false'), `no pointer event does: ${text}`);
    } finally {
      stop();
    }
  },
);

/** With nothing declared the daemon says what it knows, which is `web`. */
test(
  'an undeclared surface is served as web',
  { skip: requireBinaries(), timeout: 180_000 },
  async () => {
    const mods = await mkdtemp(`${tmpdir()}/codape-daemon-surface-`);
    await writeSurfaceMod(mods);
    const { harness, stop } = await startDaemon({ mods });
    try {
      const session = await CodapeSession.connect({ url: harness.url, token: harness.token });
      const collected: DaemonFrame[] = [];
      session.onFrame((frame) => collected.push(frame));
      await session.query('hello');
      session.close();

      const tree = collected.find(
        (frame) => kindOf(frame) === 'mod_ui' && JSON.stringify(frame).includes('surface='),
      );
      assert.ok(tree, `no surface tree arrived: ${collected.map(kindOf).join(' ')}`);
      assert.ok(
        JSON.stringify(tree).includes('surface=web'),
        `the default is the daemon\u2019s honest ignorance: ${JSON.stringify(tree)}`,
      );
    } finally {
      stop();
    }
  },
);

test(
  "a mod's tree reaches the client and a press is answered",
  { skip: requireBinaries(), timeout: 180_000 },
  async () => {
    const mods = await mkdtemp(`${tmpdir()}/codape-daemon-mods-`);
    await writeFile(
      `${mods}/buttons.js`,
      'function register(on) { \
         $.ui.onActivate("show-details", function ($) { \
           return [$.ui.text("activated-by-press", "notice")]; }); \
         on("UserPromptSubmit", "*", function ($) { \
           $.ui.render($.ui.box({ title: "Report" }, \
             $.ui.text("before the press", "dim"), \
             $.ui.button("Show details", "show-details"))); }); }',
    );
    const { harness, stop } = await startDaemon({ mods });
    try {
      const session = await CodapeSession.connect({ url: harness.url, token: harness.token });
      const collected: DaemonFrame[] = [];
      const stopCollect = session.onFrame((frame) => collected.push(frame));
      const turn: TurnResult = await session.query('hello');
      assert.ok(turn, 'the turn ran');

      const drawn = collected.find(
        (frame) => kindOf(frame) === 'mod_ui' && JSON.stringify(frame).includes('show-details'),
      );
      assert.ok(drawn, `no mod tree arrived; frames: ${kinds(collected).join(' ')}`);

      session.press('show-details');
      const recorded = await session.waitFor(
        (frame) => kindOf(frame) === 'mod_recorded',
        30_000,
      );
      assert.equal((recorded as { pressed?: string }).pressed, 'show-details');
      const answered = await session.waitFor(
        (frame) => kindOf(frame) === 'mod_ui' && JSON.stringify(frame).includes('activated-by-press'),
        30_000,
      );
      assert.ok(answered, 'the handler drew a new tree');
      stopCollect();
      session.close();
    } finally {
      stop();
    }
  },
);

test(
  'the raw observer sees the frames the client swallows, both ways',
  { skip: requireBinaries(), timeout: 120_000 },
  async () => {
    const { harness, stop } = await startDaemon();
    try {
      const seen: Array<[string, Record<string, unknown>]> = [];
      const session = await CodapeSession.connect({
        url: harness.url,
        token: harness.token,
        onRaw: (direction, frame) => seen.push([direction, frame as Record<string, unknown>]),
      });

      // The auth frame is the first thing this client writes, and it is written
      // before the session object exists — the one place a hook could easily miss.
      assert.deepEqual(seen[0]?.[0], 'out', 'the first event is the client writing');
      assert.equal(seen[0]?.[1].token, harness.token, 'the auth frame is reported whole');

      // The ack used to be consumed in connect and never surfaced anywhere; a host
      // that validates every frame has to be able to see it.
      const ack = seen.find(([, frame]) => frame.protocol_version !== undefined);
      assert.ok(ack, `the ack reached the observer: ${JSON.stringify(seen.map(([d, f]) => [d, f.type ?? f.protocol_version]))}`);
      assert.equal(ack[0], 'in');
      assert.equal(seen.find(([, f]) => f.event === 'session_ready')?.[0], 'in');

      await session.query('hello');
      assert.ok(
        seen.some(([d, f]) => d === 'out' && f.type === 'query'),
        'the query the client sent is on the record',
      );
      assert.ok(
        seen.some(([d, f]) => d === 'in' && f.type === 'stream_chunk'),
        'and so are the frames that streamed back',
      );
      assert.ok(
        seen.filter(([d, f]) => d === 'in' && f.type === 'query_done').length >= 1,
        'the turn closed on the record too',
      );

      // A refusal is the case the integrator could not observe at all: the promise
      // rejects and the frame that explained why used to disappear with it.
      const refused: Array<[string, Record<string, unknown>]> = [];
      await assert.rejects(
        () => CodapeSession.connect({
          url: harness.url,
          token: harness.token,
          session: session.sessionId,
          onRaw: (direction, frame) => refused.push([direction, frame as Record<string, unknown>]),
        }),
      );
      const refusal = refused.find(([, frame]) => typeof frame.error === 'string');
      assert.ok(refusal, `the refusal frame was reported before the rejection: ${JSON.stringify(refused)}`);
      assert.equal(refusal[0], 'in');

      session.close();
    } finally {
      stop();
    }
  },
);
