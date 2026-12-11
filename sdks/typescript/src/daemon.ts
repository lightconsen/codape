/**
 * The daemon transport: connect to `codape serve`, drive a session over its
 * WebSocket, and reconnect to a session that outlived its connection.
 *
 * Every frame here is described by `daemon.generated.ts`, generated from
 * `schemas/daemon-ws-v1.json`; nothing in this file invents a message. The rules
 * it implements are the ones in docs/server-protocol.md:
 *
 * - the auth frame may declare a version, and **the ack names the version in
 *   force** — a client branches on the ack, not on what it asked for;
 * - a request's own `id` is the id an answer to it has to carry, which is why
 *   `answerPermission` takes the prompt's id and sends it back as the request id;
 * - a session belongs to the daemon, not to the socket, so {@link CodapeSession.connect}
 *   can reattach by id — and one connection per session means a second client is
 *   refused rather than sharing half a stream.
 *
 * Node's global `WebSocket` (Node ≥ 22.4) is the socket, so the package keeps no
 * runtime dependency.
 */

import { readFileSync } from 'node:fs';

import type {
  PermissionDecision,
  ResumableSession,
  SessionInfo,
  WsAuth,
  WsEvent,
  WsResponse,
} from './daemon.generated.ts';
import type { ElicitationQuestion } from './protocol.generated.ts';

/** Anything the daemon sends after the ack: a response or an event. */
export type DaemonFrame = WsResponse | WsEvent;

/** A `type`-tagged response, narrowed for the code that reads its fields. */
export type DaemonResponse = Extract<DaemonFrame, { type: string }>;

/** The permission prompt frame, as the wire spells it. */
export type PermissionPrompt = DaemonResponse & { type: 'permission_request' };

/**
 * The elicitation question frame, as the wire spells it.
 *
 * `questions` is `unknown` in the generated daemon contract because
 * `ElicitationQuestion` lives in crates that carry no schema generator on this
 * side of the wire — but the stream-json schema *does* model the same shape, and
 * the two transports carry it identically (that equivalence is documented in
 * docs/server-protocol.md). So the type is taken from there rather than left as
 * a hole every caller has to fill in by hand.
 */
export type ElicitationPrompt = DaemonResponse & {
  type: 'elicitation_request';
  questions: ElicitationQuestion[];
};

export interface DaemonOptions {
  /** `ws://host:port` — the address the daemon recorded in its state file. */
  url: string;
  /** The bearer token checked against the daemon's key list. */
  token: string;
  /**
   * Role to open as. It is a statement by the client, not a credential: it
   * narrows what the session may run, never widens it.
   */
  role?: 'remote' | 'bridge';
  /**
   * Reattach to this session instead of being issued a new one. A busy id is
   * refused (`session busy`), and an unknown id — or one another token opened —
   * starts a fresh session, so a stale cached id cannot wedge a reconnect.
   */
  session?: string;
  /** The protocol version this client speaks; the ack is the fact to branch on. */
  version?: number;
  /**
   * What this host is, as a surface id: `ide`, `desktop`, `web`, or the host's own
   * name. Mods see it as `e.surface` and use it to decide what to draw at all.
   *
   * Declare it. A served session with no declaration reports `web`, which is the
   * daemon's honest ignorance rather than your host's identity. What the surface
   * *can present* is not settable here on purpose: a press crosses this socket, so
   * `interactive` is true; no pointer event or image ever does, so `mouse` and
   * `images` are false whatever you are — a client that could claim `mouse: true`
   * would only persuade mods to draw affordance that can never be clicked.
   */
  surface?: string;
  /** Answer prompts automatically. Without it, wait for {@link answerPermission}. */
  onPermission?: (prompt: PermissionPrompt) => PermissionDecision | Promise<PermissionDecision>;
  /** Answer questions automatically. Without it, wait for {@link answerElicitation}. */
  /**
   * Every frame crossing the socket, in order: `'in'` for what the daemon sent,
   * `'out'` for what this client sent.
   *
   * The `in` half includes the frames the client swallows while establishing the
   * session — the auth ack and, on a refusal, the `{"error": …, "code": …}` frame —
   * which are exactly the ones a host validating the contract needs and cannot
   * recover from `session.frames`. Values are decoded frames, matching what
   * `onFrame` and `frames` expose; the stream transport's equivalent hook hands over
   * whole lines instead, because there the interesting cases are the lines a
   * tolerant reader throws away.
   *
   * Must not throw: it runs inside the socket's read path.
   */
  onRaw?: (direction: 'in' | 'out', frame: unknown) => void;
  onElicitation?: (prompt: ElicitationPrompt) =>
    | { selected: string[]; otherText?: string }
    | 'cancel'
    | Promise<{ selected: string[]; otherText?: string } | 'cancel'>;
  /** How long a reply may take before the call rejects. Defaults to 60 s. */
  timeoutMs?: number;
  /** How many frames to keep for {@link waitFor} and {@link frames}. Defaults to 2000. */
  history?: number;
}

/** One turn's outcome. */
export interface TurnResult {
  /** The answer, concatenated from `stream_chunk` frames. */
  answer: string;
  /** `completed`, `interrupted`, `token_limit_stop` — not a synonym for success. */
  reason: string;
  /** Every frame the turn produced, in arrival order. */
  frames: DaemonFrame[];
}

/**
 * A daemon's state file, which is how a local client finds it: it lives at
 * `<config home>/daemon.pid` — `$CLAUDE_CONFIG_DIR/daemon.pid` when that variable
 * points the config elsewhere, `~/.codape/daemon.pid` only when it does not.
 */
export interface DaemonState {
  pid: number;
  address: string;
  token?: string;
  /** Absent when the file predates versioning — unknown, not "1". */
  version?: number;
}

/** The daemon refused the request; the code is the protocol's, not this SDK's. */
/**
 * The field a daemon frame is switched on: `type` for a response, `event` for an
 * event, `frame` for anything else.
 *
 * The daemon's frames are tagged two different ways — replies carry `type`,
 * pushed events carry `event` — so a host that reads only one of them silently
 * misses half the stream. This is the same rule the Python client exposes as
 * `CodapeSession.kind_of`, spelled with truthiness on both sides: an empty-string
 * tag falls through to the next field rather than becoming a kind.
 */
export function kindOf(frame: DaemonFrame): string {
  const shape = frame as { type?: string; event?: string };
  return shape.type || shape.event || 'frame';
}

export class DaemonError extends Error {
  readonly code: string;

  constructor(code: string, message: string) {
    super(`${code}: ${message}`);
    this.name = 'DaemonError';
    this.code = code;
  }
}

interface Waiter {
  /** Settle on this frame? Returning false keeps the waiter running. */
  accepts: (frame: DaemonFrame) => boolean;
  resolve: (frame: DaemonFrame) => void;
  reject: (error: Error) => void;
  timer: ReturnType<typeof setTimeout>;
}

/** The reply kinds that end a correlated call, per request type. */
const REPLIES = {
  ping: ['pong'],
  listSessions: ['session_list'],
  resume: ['session_resumed'],
  interrupt: ['query_done'],
} as const;

/** One authenticated WebSocket to a codape daemon, holding one session. */
export class CodapeSession {
  readonly sessionId: string;
  readonly protocolVersion: number;

  readonly #socket: WebSocket;
  readonly #options: DaemonOptions;
  readonly #history: DaemonFrame[] = [];
  readonly #maxHistory: number;
  readonly #listeners = new Set<(frame: DaemonFrame) => void>();
  readonly #waiters = new Map<string, Waiter>();
  #nextId = 0;
  #closed = false;
  #failure: Error | null = null;

  private constructor(socket: WebSocket, options: DaemonOptions, ack: AckInfo) {
    this.#socket = socket;
    this.#options = options;
    this.#maxHistory = options.history ?? 2000;
    this.sessionId = ack.sessionId;
    this.protocolVersion = ack.protocolVersion;
  }

  /**
   * Connect, authenticate, and wait for `session_ready`.
   *
   * Frames are recorded from the moment the socket is live, so a caller that
   * subscribes after a turn still finds what the turn emitted.
   */
  static async connect(options: DaemonOptions): Promise<CodapeSession> {
    const socket = new WebSocket(options.url);
    const timeoutMs = options.timeoutMs ?? 60_000;
    const history: DaemonFrame[] = [];

    const ack = await new Promise<AckInfo>((resolve, reject) => {
      const giveUp = setTimeout(
        () => reject(new Error(`the daemon at ${options.url} never answered the auth frame`)),
        timeoutMs,
      );
      socket.addEventListener('open', () => {
        const auth: WsAuth = {
          token: options.token,
          role: options.role,
          session_id: options.session,
          surface: options.surface,
          version: options.version,
        };
        options.onRaw?.('out', auth);
        socket.send(JSON.stringify(auth));
      });
      socket.addEventListener('error', () => {
        clearTimeout(giveUp);
        reject(new Error(`could not reach the daemon at ${options.url}`));
      });
      socket.addEventListener('message', (event) => {
        const frame = parse(String(event.data));
        if (frame === null) return;
        // Reported here rather than in `#deliver`: the handshake frames — the ack,
        // and on a refusal the `{"error": …}` — are consumed before a session object
        // exists, and on the refusal path one never exists, so a hook downstream
        // would miss precisely the frame a host most needs to see.
        options.onRaw?.('in', frame);
        history.push(frame);
        const shape = frame as unknown as {
          session_id?: string;
          protocol_version?: number;
          error?: string;
          code?: string;
        };
        if (typeof shape.session_id === 'string') {
          clearTimeout(giveUp);
          resolve({
            sessionId: shape.session_id,
            protocolVersion: Number(shape.protocol_version ?? 0),
          });
        } else if (typeof shape.error === 'string') {
          // Authentication failures are not error frames: the daemon answers
          // `{"error": …, "code": …}` and closes. Surfacing it here is what turns a
          // `session busy` refusal into a rejected promise instead of a hang — and
          // the code is what a caller branches on, so reconnecting for a busy
          // session is not written as a substring test on somebody's prose.
          // A daemon older than the `code` field still lands on `auth`.
          clearTimeout(giveUp);
          const code = typeof shape.code === 'string' ? shape.code : 'auth';
          reject(new DaemonError(code, shape.error));
        }
      });
    });

    const session = new CodapeSession(socket, options, ack);
    // Hand the frames that arrived during the handshake to the real dispatcher,
    // then start recording normally.
    for (const frame of history.splice(0)) session.#deliver(frame);
    socket.addEventListener('message', (event) => {
      const frame = parse(String(event.data));
      if (frame === null) return;
      options.onRaw?.('in', frame);
      session.#deliver(frame);
    });
    socket.addEventListener('close', () => {
      const error = new Error('the daemon closed the connection');
      session.#failure = error;
      for (const waiter of session.#waiters.values()) {
        clearTimeout(waiter.timer);
        waiter.reject(error);
      }
      session.#waiters.clear();
    });

    // The ack arrives before `session_ready`; consuming the event here means a
    // caller's first read is a reply, never a welcome message.
    await session
      .waitFor((frame) => 'event' in frame && frame.event === 'session_ready', timeoutMs)
      .catch(() => {
        // A daemon that answers no session_ready is still usable for requests;
        // the readiness wait is a convenience, not a gate.
      });

    session.#autoAnswer();
    return session;
  }

  /** Read the daemon's own state file and connect from it. */
  static fromStateFile(
    path: string,
    overrides: Partial<Omit<DaemonOptions, 'url' | 'token'>> = {},
  ): Promise<CodapeSession> {
    const state = JSON.parse(readFileSync(path, 'utf8')) as DaemonState;
    if (!state.address) throw new Error(`${path}: the daemon recorded no address`);
    if (!state.token) {
      throw new Error(
        `${path}: the daemon recorded no token, so it expects keys from its own environment`,
      );
    }
    return CodapeSession.connect({
      url: `ws://${state.address}`,
      token: state.token,
      // Speak what the daemon advertised. A file without the field predates
      // versioning: sending `1` would claim knowledge the file does not carry.
      version: state.version,
      ...overrides,
    });
  }

  /** The frame's discriminator — see {@link kindOf}. Mirrors Python's `kind_of`. */
  static kindOf(frame: DaemonFrame): string {
    return kindOf(frame);
  }

  /** Every frame seen so far, oldest first, capped by the `history` option. */
  get frames(): readonly DaemonFrame[] {
    return this.#history;
  }

  /** Subscribe to frames as they arrive. Returns an unsubscribe function. */
  onFrame(listener: (frame: DaemonFrame) => void): () => void {
    this.#listeners.add(listener);
    return () => this.#listeners.delete(listener);
  }

  /**
   * Resolve with the first matching frame — one already recorded or one that
   * arrives later. Rejects with {@link DaemonError} if the daemon answers
   * `error` first, or after the timeout.
   */
  waitFor(
    match: (frame: DaemonFrame) => boolean,
    timeoutMs = this.#options.timeoutMs ?? 60_000,
  ): Promise<DaemonFrame> {
    const seen = this.#history.find(match);
    if (seen !== undefined) return Promise.resolve(seen);
    return new Promise<DaemonFrame>((resolve, reject) => {
      const timer = setTimeout(() => {
        stop();
        reject(
          new Error(
            `no frame matched within ${timeoutMs}ms (last: ${this.#history
              .slice(-4)
              .map(describe)
              .join(', ') || 'nothing'})`,
          ),
        );
      }, timeoutMs);
      const listener = (frame: DaemonFrame): void => {
        if (!match(frame)) {
          if ('type' in frame && frame.type === 'error') {
            clearTimeout(timer);
            stop();
            const shape = frame as unknown as { code: string; message: string };
            reject(new DaemonError(shape.code, shape.message));
          }
          return;
        }
        clearTimeout(timer);
        stop();
        resolve(frame);
      };
      const stop = this.onFrame(listener);
    });
  }

  /**
   * Ask one question and collect the turn until `query_done`.
   *
   * The turn's prompts are delivered to `onFrame` as they happen (and to
   * {@link onFrame} subscribers) because a client has to answer them mid-turn:
   * the turn is paused on a `permission_request` until an answer arrives.
   */
  async query(prompt: string, onFrame?: (frame: DaemonFrame) => void): Promise<TurnResult> {
    const id = this.#newId();
    const frames: DaemonFrame[] = [];
    let answer = '';
    // Everything that arrives while the turn is in flight belongs to it — not
    // just the frames carrying this request's id. A prompt answered mid-turn is
    // acknowledged under the *prompt's* id (`permission_recorded` names the
    // prompt it reached), and an id filter here would drop exactly the frames a
    // host needs to see to know its answer landed.
    const stop = this.onFrame((frame) => {
      frames.push(frame);
      onFrame?.(frame);
      if ('type' in frame && frame.type === 'stream_chunk') answer += frame.chunk;
    });
    const done = await this.#request(id, { type: 'query', content: prompt }, ['query_done']);
    stop();
    return { answer, reason: 'reason' in done ? String(done.reason) : 'unknown', frames };
  }

  /** Which sessions the daemon holds, and which transcripts it can resume. */
  async sessions(): Promise<{ sessions: SessionInfo[]; resumable: ResumableSession[] }> {
    const frame = await this.#request(this.#newId(), { type: 'list_sessions' }, REPLIES.listSessions);
    const shape = frame as unknown as { sessions?: SessionInfo[]; resumable?: ResumableSession[] };
    return { sessions: shape.sessions ?? [], resumable: shape.resumable ?? [] };
  }

  /**
   * Turn a transcript into a new session and report its id.
   *
   * The resumed session starts detached, so a client attaches to it with
   * {@link reattach} — the conversation is not carried on *this* socket.
   */
  async resume(transcriptId: string): Promise<string> {
    const frame = await this.#request(
      this.#newId(),
      { type: 'resume_session', transcript_id: transcriptId },
      REPLIES.resume,
    );
    return String((frame as unknown as { session_id: string }).session_id);
  }

  /** Stop this session's running turn. Reports `nothing running` when idle. */
  async interrupt(): Promise<string> {
    const frame = await this.#request(this.#newId(), { type: 'interrupt' }, REPLIES.interrupt);
    return 'reason' in frame ? String(frame.reason) : 'unknown';
  }

  /** Liveness, and the cheapest proof the socket still works. */
  async ping(): Promise<boolean> {
    const frame = await this.#request(this.#newId(), { type: 'ping' }, REPLIES.ping);
    return 'type' in frame && frame.type === 'pong';
  }

  /**
   * Answer a permission prompt. The id is the prompt's `request_id`; the daemon
   * treats the request's own id as the prompt it answers.
   */
  answerPermission(requestId: string, decision: PermissionDecision): void {
    this.#send({ id: requestId, type: 'permission_response', decision });
  }

  /** Answer an elicitation by choosing option labels. */
  answerElicitation(requestId: string, selected: string[], otherText?: string): void {
    this.#send({
      id: requestId,
      type: 'elicitation_response',
      selected,
      other_text: otherText ?? null,
      cancel: false,
    });
  }

  /** Decline an elicitation; the turn proceeds without an answer. */
  cancelElicitation(requestId: string): void {
    this.#send({ id: requestId, type: 'elicitation_response', cancel: true });
  }

  /**
   * Press a mod's button. Nothing is awaited: the mod's answer arrives as
   * `mod_ui` / `mod_panel` frames after `mod_recorded`, and an activation that
   * drew nothing is still acknowledged.
   */
  press(buttonId: string): void {
    this.#send({ id: this.#newId(), type: 'mod_activate', pressed: buttonId });
  }

  /** Ask what a resolved command would be. A role's whitelist decides. */
  async resolveCommand(line: string): Promise<{ command: string; description: string }> {
    const frame = await this.#request(this.#newId(), { type: 'command', line }, [
      'command_resolved',
    ]);
    return {
      command: String((frame as { command?: string }).command ?? ''),
      description: String((frame as { description?: string }).description ?? ''),
    };
  }

  /** Reconnect to this session id under the same credentials. */
  reattach(): Promise<CodapeSession> {
    return CodapeSession.connect({ ...this.#options, session: this.sessionId });
  }

  close(): void {
    if (this.#closed) return;
    this.#closed = true;
    this.#socket.close();
  }

  #newId(): string {
    return `sdk_${(this.#nextId += 1)}`;
  }

  #send(payload: Record<string, unknown>): void {
    if (this.#failure !== null) throw this.#failure;
    // Reported before the socket call, so a frame the transport failed to send is
    // still in the record: what the client *decided* to put on the wire is the
    // assertion a host usually wants.
    this.#options.onRaw?.('out', payload);
    this.#socket.send(JSON.stringify(payload));
  }

  /** Route one frame: history, listeners, then any correlated waiter. */
  #deliver(frame: DaemonFrame): void {
    this.#history.push(frame);
    if (this.#history.length > this.#maxHistory) this.#history.splice(0, 500);
    for (const listener of this.#listeners) listener(frame);

    const id = (frame as { id?: string }).id;
    if (id === undefined) return;
    const waiter = this.#waiters.get(id);
    if (waiter !== undefined && waiter.accepts(frame)) {
      this.#waiters.delete(id);
      clearTimeout(waiter.timer);
      if ('type' in frame && frame.type === 'error') {
        const shape = frame as unknown as { code: string; message: string };
        waiter.reject(new DaemonError(shape.code, shape.message));
      } else {
        waiter.resolve(frame);
      }
    }
  }

  async #request(
    id: string,
    kind: Record<string, unknown>,
    terminal: readonly string[],
  ): Promise<DaemonResponse> {
    const timeoutMs = this.#options.timeoutMs ?? 60_000;
    const settled = new Promise<DaemonFrame>((resolve, reject) => {
      const timer = setTimeout(() => {
        this.#waiters.delete(id);
        reject(
          new Error(
            `the daemon never answered ${JSON.stringify(kind)} (last: ${this.#history
              .slice(-5)
              .map((frame) => ((frame as { type?: string; event?: string }).type ??
                (frame as { event?: string }).event ??
                'frame'))
              .join(', ') || 'nothing'})`,
          ),
        );
      }, timeoutMs);
      this.#waiters.set(id, {
        accepts: (frame) => {
          const type = (frame as { type?: string }).type;
          return type === 'error' || (type !== undefined && terminal.includes(type));
        },
        resolve,
        reject,
        timer,
      });
    });
    this.#send({ id, ...kind });
    return (await settled) as DaemonResponse;
  }

  #autoAnswer(): void {
    const { onPermission, onElicitation } = this.#options;
    if (!onPermission && !onElicitation) return;
    this.onFrame((frame) => {
      if ('type' in frame && frame.type === 'permission_request' && onPermission) {
        void Promise.resolve(onPermission(frame))
          .then((decision) => this.answerPermission(frame.request_id, decision))
          .catch((error: unknown) => this.#handlerFailed(error));
      }
      if ('type' in frame && frame.type === 'elicitation_request' && onElicitation) {
        // The cast is the documented equivalence, not a hope: the daemon emits
        // the same `ElicitationQuestion` array the stream-json schema models, and
        // only the generated type here is wider because the Rust type behind it
        // carries no schema on this side.
        void Promise.resolve(onElicitation(frame as unknown as ElicitationPrompt))
          .then((answer) =>
            answer === 'cancel'
              ? this.cancelElicitation(frame.request_id)
              : this.answerElicitation(frame.request_id, answer.selected, answer.otherText),
          )
          .catch((error: unknown) => this.#handlerFailed(error));
      }
    });
  }

  #handlerFailed(error: unknown): void {
    // A handler that throws leaves the prompt unanswered, which is the same
    // state as a host that never replied: the turn waits, and the daemon's own
    // limits are the backstop. It must not take the connection down.
    console.error(`codape sdk: a daemon control handler threw: ${String(error)}`);
  }
}

interface AckInfo {
  sessionId: string;
  protocolVersion: number;
}

function parse(text: string): DaemonFrame | null {
  try {
    const value: unknown = JSON.parse(text);
    if (value === null || typeof value !== 'object' || Array.isArray(value)) return null;
    return value as DaemonFrame;
  } catch {
    // A frame that is not JSON is skipped rather than thrown: a tolerant reader
    // is the documented rule on both transports.
    return null;
  }
}

function describe(frame: DaemonFrame): string {
  const tagged = frame as { type?: string; event?: string; code?: string };
  return tagged.type ?? tagged.event ?? 'frame';
}
