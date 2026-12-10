/**
 * The codape agent protocol, from TypeScript.
 *
 * Two transports, one contract each, both pinned to a committed JSON Schema:
 *
 * - {@link CodapeRun} drives `codape -p --output-format stream-json` as a
 *   subprocess — the frames are `protocol.generated.ts`, generated from
 *   `schemas/protocol-v1.json`.
 * - {@link CodapeSession} drives `codape serve` over its WebSocket — version
 *   negotiation, reattach to a session that outlived its socket, `list_sessions`,
 *   `resume_session`, prompts, questions, and mod buttons. Its frames are
 *   `daemon.generated.ts`, generated from `schemas/daemon-ws-v1.json`.
 *
 * Nothing here adds a wire behavior. If a field or frame is not in the schema,
 * this SDK does not send it.
 */

export { CodapeRun, isApproval, isQuestion, textOf } from './run.ts';
export type { ApprovalRequest, QuestionRequest } from './run.ts';
export type { Approval, Elicitation, RunOptions } from './run.ts';
export type {
  AssistantFrame,
  CanUseToolRequest,
  ControlRequestBody,
  ControlRequestFrame,
  ControlResponseBody,
  ControlResponseEnvelope,
  ControlResponseFrame,
  ElicitationAnswer,
  ElicitationAnswers,
  ElicitationOption,
  ElicitationQuestion,
  ElicitationRequest,
  MessageBody,
  ModActionFrame,
  ProtocolMessage,
  ResultFrame,
  StreamEventFrame,
  SystemFrame,
  UserFrame,
} from './protocol.generated.ts';
// The daemon transport. `CodapeSession` is the client; the `Daemon*` aliases are
// the frames it speaks, narrowed from the generated contract.
export { CodapeSession, DaemonError, kindOf } from './daemon.ts';
export type {
  DaemonOptions,
  DaemonFrame,
  DaemonResponse,
  DaemonState,
  ElicitationPrompt,
  PermissionPrompt,
  TurnResult,
} from './daemon.ts';
export type {
  PermissionDecision,
  ResumableSession,
  SessionInfo,
  WsAuth,
  WsEvent,
  WsRequest,
  WsResponse,
} from './daemon.generated.ts';
