/**
 * The SDK against the real binary: `codape -p --output-format stream-json`
 * driven by this wrapper, talking to the same static Anthropic-compatible
 * provider the Rust E2E suites use. No network, no credentials.
 *
 * Point it at the built binaries:
 *
 *     cargo build -p codape-cli --bins
 *     CODAPE_BIN=target/debug/codape \
 *     CODAPE_STATIC_BIN=target/debug/static-anthropic-server \
 *     npm test
 *
 * With `CODAPE_SDK_REQUIRE_E2E=1` (what CI sets) a missing binary is a failure
 * instead of a skip, so the suite cannot go green by quietly not running.
 */

import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import { readFileSync } from 'node:fs';
import { mkdtemp, writeFile } from 'node:fs/promises';
import { createConnection } from 'node:net';
import { tmpdir } from 'node:os';
import { fileURLToPath } from 'node:url';
import test, { after, before } from 'node:test';

import { CodapeRun, isApproval, textOf } from '../src/index.ts';
import type { ProtocolMessage } from '../src/index.ts';

const bin = process.env['CODAPE_BIN'];
const provider = process.env['CODAPE_STATIC_BIN'];
const responses = fileURLToPath(new URL('../../../tests/responses.json', import.meta.url));

/** `false` runs the test; a string is the reason it is skipped or failing. */
function requireBinaries(): string | boolean {
  if (bin && provider) return false;
  if (process.env['CODAPE_SDK_REQUIRE_E2E'] === '1') {
    throw new Error('CODAPE_SDK_REQUIRE_E2E=1 but CODAPE_BIN / CODAPE_STATIC_BIN are missing');
  }
  return 'set CODAPE_BIN and CODAPE_STATIC_BIN to exercise the real binary';
}

/**
 * One provider for the whole file.
 *
 * Spawning a fresh one per test looked tidier and was not: the ports the OS
 * hands back get reused, and a runner that is mid-teardown of one provider can
 * send the next run's first request into a socket nobody is serving any more —
 * which codape reports as `error_during_execution` with no frame in between,
 * indistinguishable from a protocol bug. One long-lived provider removes that
 * class of failure, and `--record` leaves the proof of what it actually served.
 */
const providerDir = await mkdtemp(`${tmpdir()}/codape-sdk-provider-`);
const recordPath = `${providerDir}/requests.jsonl`;
let baseUrl = '';
let providerChild: ReturnType<typeof spawn> | null = null;

before(async () => {
  if (requireBinaries() !== false) return;
  const started = await startProvider(recordPath);
  baseUrl = started.url;
  providerChild = started.child;
});

after(() => {
  providerChild?.kill();
  providerChild = null;
});

/** What the provider saw, newest last — the difference between "no request" and "a request it could not answer". */
function recordTail(lines = 3): string {
  try {
    const text = readFileSync(recordPath, 'utf8').trim();
    if (text === '') return '(the provider recorded nothing)';
    return text.split('\n').slice(-lines).map((l) => l.slice(0, 200)).join('\n');
  } catch {
    return '(no record file)';
  }
}

/** Start the static provider and learn the port it chose. */
async function startProvider(
  record: string,
): Promise<{ url: string; child: ReturnType<typeof spawn> }> {
  const child = spawn(provider!, ['--port', '0', '--responses', responses, '--record', record], {
    stdio: ['ignore', 'ignore', 'pipe'],
  });
  const address = await new Promise<string>((resolve, reject) => {
    let buffered = '';
    const timer = setTimeout(() => reject(new Error('the provider never announced a port')), 10_000);
    child.stderr.setEncoding('utf8');
    child.stderr.on('data', (chunk: string) => {
      buffered += chunk;
      const match = /listening on (\S+)/.exec(buffered);
      if (match?.[1]) {
        clearTimeout(timer);
        resolve(match[1]);
      }
    });
    child.on('exit', (code) => {
      clearTimeout(timer);
      reject(new Error(`the provider exited early (${code})`));
    });
  });
  // Announcing the port and accepting on it are two different instants. On a
  // loaded runner the first connection can arrive between them, and codape
  // retries its way to `error_during_execution` — which reads like a protocol
  // bug and is a readiness bug in the harness. Wait for a socket that actually
  // connects before handing the URL back.
  const port = Number(/:(\d+)$/.exec(address)?.[1] ?? '0');
  await waitForPort(port);
  return { url: `http://${address}`, child };
}

async function waitForPort(port: number, deadlineMs = 10_000): Promise<void> {
  const deadline = Date.now() + deadlineMs;
  for (;;) {
    const open = await new Promise<boolean>((resolve) => {
      const socket = createConnection({ host: '127.0.0.1', port });
      socket.once('connect', () => {
        socket.destroy();
        resolve(true);
      });
      socket.once('error', () => resolve(false));
    });
    if (open) return;
    if (Date.now() > deadline) throw new Error(`nothing accepted on port ${port}`);
    await new Promise((r) => setTimeout(r, 50));
  }
}

/**
 * A scratch config home and workspace.
 *
 * The workspace matters as much as the config home: run from a checkout, the
 * project's own permission settings answer the tool call before the control
 * channel is ever consulted, and the approval test would prove nothing. A fresh
 * directory is the state the Rust control-channel suites run in, for the same
 * reason.
 */
async function environment(url: string): Promise<{ env: Record<string, string>; cwd: string }> {
  const home = await mkdtemp(`${tmpdir()}/codape-sdk-`);
  const cwd = await mkdtemp(`${tmpdir()}/codape-sdk-ws-`);
  // Seeded, not left empty: a config home without a version marker is a first
  // run, and a first run asks the person things — over the same stdin the
  // control channel uses. The Rust headless suites seed it for the same reason.
  await writeFile(
    `${home}/settings.json`,
    JSON.stringify({ config_version: 4, telemetry_enabled: false }),
  );
  const env = {
    // The binaries need a PATH and a HOME; nothing else is inherited, so a
    // provider credential in the caller's environment cannot steer this run to
    // a real endpoint. See `RunOptions.inheritEnv`.
    PATH: process.env['PATH'] ?? '/usr/bin:/bin',
    HOME: process.env['HOME'] ?? home,
    ANTHROPIC_API_KEY: 'mock',
    ANTHROPIC_BASE_URL: url,
    ANTHROPIC_MODEL: 'claude-sonnet-4-6',
    CLAUDE_CONFIG_DIR: home,
    CODAPE_LOG: 'off',
  };
  return { env, cwd };
}

test(
  'a real turn yields a handshake, content, and exactly one result',
  { skip: requireBinaries(), timeout: 120_000 },
  async () => {
    const url = baseUrl;
    {
      const { env, cwd } = await environment(url);
      const run = CodapeRun.start('hello', { bin, cwd, env, inheritEnv: false });
      const handshake = await run.handshake;
      assert.equal(handshake?.subtype, 'init');
      assert.equal(handshake?.protocol_version, 1);
      const capabilities = (handshake?.capabilities ?? {}) as Record<string, unknown>;
      assert.equal(capabilities['can_use_tool'], true);

      let text = '';
      let content = 0;
      for await (const frame of run.frames()) {
        if (frame.type === 'assistant') text += textOf(frame);
        if (frame.type === 'assistant' || frame.type === 'stream_event') content += 1;
      }
      const result = await run.result;
      assert.ok(
        result,
        `the stream ended without a result frame; stderr: ${run.stderrText.slice(-1500) || '(none)'}`,
      );
      assert.equal(result?.is_error, false);
      assert.ok(content > 0, 'the turn produced no content frame at all');
      // A text-only answer may stream as deltas with no complete assistant
      // frame, so the text is asserted wherever the agent put it.
      const said = text || String(result?.result ?? '');
      assert.match(said, /Hello/, `the scripted answer reached the host: ${said.slice(0, 80)}`);
      assert.equal(
        await run.exit,
        0,
        `the binary exited non-zero; stderr: ${run.stderrText.slice(-1200)}\nprovider saw:\n${recordTail()}`,
      );
    }
  },
);

test(
  'a real tool approval round-trips through the wrapper',
  { skip: requireBinaries(), timeout: 120_000 },
  async () => {
    const url = baseUrl;
    {
      const asked: string[] = [];
      // "run a command with sudo" is the prompt the Rust control-channel suite
      // uses for a denial, so what the scripted provider does here is known:
      // the model asks, the denial is honored, and the turn closes.
      const { env, cwd } = await environment(url);
      const run = CodapeRun.start('run a command with sudo', {
        bin,
        cwd,
        env,
        inheritEnv: false,
        onApproval: (request) => {
          asked.push(isApproval(request) ? request.request.tool_name : 'untagged');
          return 'deny';
        },
      });
      let approvals = 0;
      const seen: ProtocolMessage[] = [];
      for await (const frame of run.frames()) {
        seen.push(frame);
        if (frame.type === 'control_request' && isApproval(frame)) approvals += 1;
      }
      assert.ok(
        approvals > 0,
        [
          'the run never asked for an approval. frames:',
          seen
            .map((frame) => `${frame.type}:${String((frame as { subtype?: string }).subtype ?? '')}`)
            .join(' '),
          `result: ${JSON.stringify(await run.result)}`,
          `stderr: ${run.stderrText.slice(-1500) || '(none)'}`,
          `provider saw:\n${recordTail()}`,
        ].join('\n'),
      );
      assert.ok(asked.length === approvals, 'every request reached the handler');
      const result = await run.result;
      assert.ok(result, 'the turn never closed');
      assert.equal(
        await run.exit,
        0,
        `the binary exited non-zero after a denial; stderr: ${run.stderrText.slice(-1200)}\nprovider saw:\n${recordTail()}`,
      );
    }
  },
);
