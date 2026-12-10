/**
 * The subprocess transport: spawn `codape -p --output-format stream-json`,
 * read its frames, answer its requests.
 *
 * This is a wrapper, not a second protocol. Everything it accepts and emits is
 * described by `protocol.generated.ts`, which is generated from
 * `schemas/protocol-v1.json`; the rules it implements — skip what you do not
 * know, echo the request id, one `result` closes a turn — are the reader rules
 * in docs/agent-protocol.md.
 */

import { spawn, type ChildProcessWithoutNullStreams } from 'node:child_process';
import { createInterface } from 'node:readline';

import type {
  AssistantFrame,
  CanUseToolRequest,
  ControlRequestFrame,
  ElicitationRequest,
  ElicitationAnswer,
  ProtocolMessage,
  ResultFrame,
  SystemFrame,
} from './protocol.generated.ts';

/** What a host decides about one tool call. */
export type Approval = 'allow' | 'allow_session' | 'deny';

/** A host's answer to the agent's question. */
export type Elicitation =
  | { behavior: 'respond'; answers: ElicitationAnswer[] }
  | { behavior: 'cancel' };

export interface RunOptions {
  /** The `codape` binary. Defaults to `$CODAPE_BIN`, then `codape` on PATH. */
  bin?: string;
  /** Working directory, which is also the workspace a run persists to. */
  cwd?: string;
  /** Extra environment, merged over `process.env`. */
  env?: Record<string, string>;
  /**
   * Start the child with `env` alone, rather than over the inherited
   * environment.
   *
   * A provider-choosing variable left in the parent's environment —
   * `ANTHROPIC_AUTH_TOKEN` especially, which outranks `ANTHROPIC_API_KEY` —
   * silently redirects a run meant for a local endpoint somewhere else. Tests
   * and any host that needs to know exactly which account a turn will spend
   * against should set this false and pass the whole environment.
   */
  inheritEnv?: boolean;
  /** Additional arguments, appended to the ones this wrapper always passes. */
  args?: string[];
  /**
   * Replace the whole argument vector.
   *
   * A test that drives a fake agent runs `node agent.mjs`, where the protocol
   * flags would be node's own; a product caller has no reason to set this.
   */
  argv?: string[];
  /**
   * Answer a `can_use_tool` request. Omit it and approvals are left waiting:
   * the agent holds the tool rather than running it unasked, and the run's own
   * timeout is the backstop.
   */
  onApproval?: (request: ControlRequestFrame) => Approval | Promise<Approval>;
  /** Answer an `elicitation` request. Same omission rule as `onApproval`. */
  onElicitation?: (request: ControlRequestFrame) => Elicitation | Promise<Elicitation>;
  /**
   * Every line crossing the boundary, verbatim and in order: `'in'` for the child's
   * stdout, `'out'` for what this client wrote to its stdin.
   *
   * Deliberately earlier than any parsing, so it reports the things the reader rules
   * throw away — a non-JSON line, an object with no `type`, a frame kind from a
   * future version. A host that validates its own traffic against
   * `schemas/protocol-v1.json`, or that records a session for replay, has to see
   * those; without this hook the only way to observe the wire was to reach around
   * the wrapper and patch the child's stdin.
   *
   * The callback must not throw into the stream: it runs inside the reader, so a
   * failure here would look like a broken run. Implementations that assert should
   * collect and check afterwards.
   */
  onRaw?: (direction: 'in' | 'out', line: string) => void;
}

/**
 * A `can_use_tool` request, as the wire actually spells it.
 *
 * The schema flattens `ControlRequestBody`'s internal `subtype` tag into a
 * union of its two arms — schemars puts the discriminator in the JSON but not
 * in the type — so the tag is re-declared here rather than in the generated
 * file. These two aliases and the guards below are the one place that loss is
 * paid back; a host should not have to cast at every call site.
 */
export type ApprovalRequest = ControlRequestFrame & {
  request: CanUseToolRequest & { subtype: 'can_use_tool' };
};

/** An `elicitation` request, same caveat as {@link ApprovalRequest}. */
export type QuestionRequest = ControlRequestFrame & {
  request: ElicitationRequest & { subtype: 'elicitation' };
};

/** Whether this request asks about a tool call. */
export function isApproval(request: ControlRequestFrame): request is ApprovalRequest {
  return (request.request as { subtype?: string }).subtype === 'can_use_tool';
}

/** Whether this request asks the host to choose. */
export function isQuestion(request: ControlRequestFrame): request is QuestionRequest {
  return (request.request as { subtype?: string }).subtype === 'elicitation';
}

/**
 * The assistant text a frame carries, concatenated.
 *
 * Content blocks are passed through unmodelled by the schema (the protocol
 * models the envelope, not every block kind), so this is the accessor that
 * reads the one block kind every surface shows.
 */
export function textOf(frame: AssistantFrame | { message?: AssistantFrame['message'] }): string {
  const blocks = frame.message?.content ?? [];
  let text = '';
  for (const block of blocks) {
    if (
      block !== null &&
      typeof block === 'object' &&
      (block as { type?: unknown }).type === 'text' &&
      typeof (block as { text?: unknown }).text === 'string'
    ) {
      text += (block as { text: string }).text;
    }
  }
  return text;
}

/** The frame stream ended; `null` never reaches a host's iterator. */
const END = Symbol('end');

/**
 * One running `codape` turn, driven over its stdio.
 *
 * The child is spawned eagerly by {@link CodapeRun.start}; read frames with
 * {@link frames} (or await {@link result}) and call {@link close} to stop it.
 */
export class CodapeRun {
  readonly child: ChildProcessWithoutNullStreams;
  readonly exit: Promise<number>;
  readonly #options: RunOptions;

  #stderr = '';
  #queue: ProtocolMessage[] = [];
  #puller: ((frame: ProtocolMessage | typeof END) => void) | null = null;
  #ended = false;
  #sawResult = false;
  #handshake: SystemFrame | null = null;
  #handshakeSettled!: (frame: SystemFrame | null) => void;
  readonly handshake: Promise<SystemFrame | null>;
  readonly result: Promise<ResultFrame | null>;
  #resultSettled!: (frame: ResultFrame | null) => void;

  constructor(options: RunOptions = {}, prompt: string) {
    this.#options = options;
    const bin = options.bin ?? process.env['CODAPE_BIN'] ?? 'codape';
    this.child = spawn(
      bin,
      options.argv ?? ['-p', '--output-format', 'stream-json', ...(options.args ?? []), prompt],
      {
        cwd: options.cwd,
        env:
          options.inheritEnv === false
            ? options.env
            : { ...process.env, ...(options.env ?? {}) },
        stdio: ['pipe', 'pipe', 'pipe'],
      },
    );
    this.exit = new Promise((resolve) => {
      this.child.on('exit', (code) => resolve(code ?? -1));
      this.child.on('error', () => resolve(-1));
    });
    this.handshake = new Promise((resolve) => {
      this.#handshakeSettled = resolve;
    });
    this.result = new Promise((resolve) => {
      this.#resultSettled = resolve;
    });

    // The child's stderr is diagnostic output (progress lines, hook reports,
    // the mods load banner). It has to be drained: a pipe nobody reads fills at
    // 64 KiB and the child blocks on its next write, which looks exactly like a
    // hung run. The tail is kept so a failing host can print why.
    this.child.stderr.setEncoding('utf8');
    this.child.stderr.on('data', (chunk: string) => {
      this.#stderr += chunk;
      if (this.#stderr.length > 32_768) this.#stderr = this.#stderr.slice(-16_384);
    });

    const lines = createInterface({ input: this.child.stdout });
    lines.on('line', (line) => this.#onLine(line, options));
    lines.on('close', () => this.#finish());
  }

  /**
   * What the run wrote to stderr, most recent last (truncated at 16 KiB).
   *
   * Protocol failures do not travel on stdout — a provider rejection, a hook
   * that refused to load, the mods banner — so this is where a host looks when
   * a turn ended without saying why.
   */
  get stderrText(): string {
    return this.#stderr;
  }

  /** Spawn a run. Kept separate from the constructor so a caller can await setup. */
  static start(prompt: string, options: RunOptions = {}): CodapeRun {
    return new CodapeRun(options, prompt);
  }

  /**
   * The frames, as they arrive.
   *
   * Tolerant by construction: a line that is not JSON, not an object, or not a
   * frame type this build knows is skipped rather than raised, because both
   * protocols add frame kinds without a version bump and an older host must
   * keep working against a newer agent.
   */
  async *frames(): AsyncGenerator<ProtocolMessage> {
    for (;;) {
      const frame = this.#queue.shift() ?? (await this.#awaitFrame());
      if (frame === END) return;
      yield frame;
    }
  }

  /** Write a `control_response` answering `requestId`. */
  answer(requestId: string, body: { behavior: Approval } | Elicitation): void {
    const response =
      body.behavior === 'respond' || body.behavior === 'cancel'
        ? body.behavior === 'cancel'
          ? { behavior: 'cancel', message: '' }
          : { behavior: 'respond', message: '', elicitation: { answers: body.answers } }
        : { behavior: body.behavior, message: '' };
    this.#write({
      type: 'control_response',
      response: { subtype: 'success', request_id: requestId, response },
    });
  }

  /** Report a request this host could not answer, which fails the call closed. */
  refuse(requestId: string, error: string): void {
    this.#write({
      type: 'control_response',
      response: { subtype: 'error', request_id: requestId, error },
    });
  }

  /**
   * Press a button a mod drew.
   *
   * Nothing is awaited: a press answers no request, and what the mod's handler
   * returns arrives on {@link frames} as new `mod_ui` / `mod_panel` frames. The
   * agent only routes presses while a turn is running.
   */
  press(buttonId: string): void {
    this.#write({ type: 'mod_action', id: buttonId });
  }

  /** Stop the run. A process that already exited is not an error. */
  async close(): Promise<void> {
    if (this.child.exitCode === null) {
      this.child.kill('SIGTERM');
      await Promise.race([this.exit, new Promise((r) => setTimeout(r, 2_000))]);
      if (this.child.exitCode === null) this.child.kill('SIGKILL');
    }
  }

  #write(value: unknown): void {
    const line = `${JSON.stringify(value)}\n`;
    this.#options.onRaw?.('out', line);
    this.child.stdin.write(line);
  }

  #onLine(line: string, options: RunOptions): void {
    // Reported before the tolerant-reader rules, so a host sees what the protocol
    // dropped rather than only what it kept.
    options.onRaw?.('in', line);
    const trimmed = line.trim();
    if (trimmed === '') return;
    let parsed: unknown;
    try {
      parsed = JSON.parse(trimmed);
    } catch {
      // Not JSON. A host reading a stream it does not fully model must not fail
      // because some line was decoration.
      return;
    }
    if (parsed === null || typeof parsed !== 'object' || Array.isArray(parsed)) return;
    const frame = parsed as ProtocolMessage;
    if (typeof (frame as { type?: unknown }).type !== 'string') return;

    if (frame.type === 'system' && (frame as SystemFrame).subtype === 'init') {
      if (this.#handshake === null) {
        this.#handshake = frame as SystemFrame;
        this.#handshakeSettled(this.#handshake);
      }
    }
    if (frame.type === 'result') {
      // The agent guarantees exactly one per turn. A second would mean the
      // writer regressed, and forwarding it would let a host end a turn twice.
      if (this.#sawResult) return;
      this.#sawResult = true;
      this.#resultSettled(frame as ResultFrame);
      // The turn is over, and a headless run holds its stdin open waiting to
      // see whether the host has more input — so a wrapper that keeps the pipe
      // open has built a process that never exits. Half-close it: every request
      // this protocol answers arrives before the `result` that ends the turn.
      try {
        this.child.stdin.end();
      } catch {
        // Already closed by the child exiting first, which is the normal race.
      }
    }
    if (frame.type === 'control_request') {
      void this.#answerRequest(frame as ControlRequestFrame, options);
    }

    this.#push(frame);
  }

  async #answerRequest(request: ControlRequestFrame, options: RunOptions): Promise<void> {
    // `subtype` is the JSON discriminator on the request body. It is not in the
    // schema's view of the type — schemars flattens an internally tagged enum
    // into a union of its arms, dropping the tag — so the reader looks it up
    // structurally rather than trusting the union.
    try {
      if (isApproval(request)) {
        if (!options.onApproval) return;
        this.answer(request.request_id, { behavior: await options.onApproval(request) });
      } else if (isQuestion(request)) {
        if (!options.onElicitation) return;
        this.answer(request.request_id, await options.onElicitation(request));
      }
    } catch (error) {
      // A host that cannot answer says so: the agent fails the tool closed
      // rather than running something nobody approved.
      this.refuse(request.request_id, String(error));
    }
  }

  #push(frame: ProtocolMessage): void {
    if (this.#puller) {
      const puller = this.#puller;
      this.#puller = null;
      puller(frame);
      return;
    }
    this.#queue.push(frame);
  }

  #awaitFrame(): Promise<ProtocolMessage | typeof END> {
    if (this.#ended) return Promise.resolve(END);
    return new Promise((resolve) => {
      this.#puller = resolve;
    });
  }

  #finish(): void {
    this.#ended = true;
    if (this.#puller) {
      const puller = this.#puller;
      this.#puller = null;
      puller(END);
    }
    // A stream that ended without a handshake or a result must not leave a host
    // awaiting a promise that can never settle.
    if (this.#handshake === null) this.#handshakeSettled(null);
    if (!this.#sawResult) this.#resultSettled(null);
  }
}
