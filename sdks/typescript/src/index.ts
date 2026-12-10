/**
 * The codape agent protocol, from TypeScript.
 *
 * Two transports, one contract each, both pinned to a committed JSON Schema:
 *
 * - {@link CodapeRun} drives `codape -p --output-format stream-json` as a
 *   subprocess — the frames are `protocol.generated.ts`, generated from
 *   `schemas/protocol-v1.json`.
 * - `daemon.generated.ts` describes the daemon's WebSocket frames (generated
 *   from `schemas/daemon-ws-v1.json`). The socket client that uses it is the
 *   next step; the types land first so a daemon host can type-check against the
 *   contract today.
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
export type {
  DaemonFrame,
  PermissionDecision,
  ResumableSession,
  SessionInfo,
  WsAuth,
  WsEvent,
  WsRequest,
  WsResponse,
} from './daemon.generated.ts';
