//! What a request is made of: the system/user/tool-call messages pushed
//! into the turn's history, the provider-shaped message list, the
//! structured-output validation, and the per-request context. Split out of
//! the engine monolith (§6.5).

use super::{
    AssembledContext, EngineEvent, Message, PromptCompiler, PromptContext, QueryEngine,
    RequestContext, SubmitOptions, ThinkingBlock, TurnRuntime, ValidationResult, content_blocks,
    prepend_thinking_block, push_assistant_content,
};
use crate::tool_executor::ToolInfo;
use crate::types::ToolCall;

impl QueryEngine {
    /// Append one history message to both the session and this turn's request.
    ///
    /// Writing both lists is what keeps the next request and `close_turn`
    /// agreeing. The write to `turn.messages` lands at the end of the history
    /// range rather than at the end of the list: the per-turn injections that
    /// follow the history (denied-tool summaries, a caller's extra system
    /// prompt, the JSON-schema instruction) are rebuilt every turn and must
    /// not be absorbed into the range compaction may replace.
    pub(super) fn push_history_message(&mut self, turn: &mut TurnRuntime, msg: Message) {
        self.session.messages.push(msg.clone());
        if let Some((start, end)) = turn.history_range
            && start <= end
            && end <= turn.messages.len()
        {
            turn.messages.insert(end, msg);
            turn.history_range = Some((start, end + 1));
        } else {
            turn.messages.push(msg);
        }
    }

    pub(super) fn persist_assistant_tool_calls(
        &mut self,
        turn: &mut TurnRuntime,
        tool_calls: &[ToolCall],
    ) {
        for tool_call in tool_calls {
            let msg = Message {
                role: crate::types::Role::Assistant,
                content: crate::types::MessageContent::ToolCall(tool_call.clone()),
            };
            self.push_history_message(turn, msg);
        }
    }

    /// Replace the most recent user text message in `messages`.
    pub(super) fn replace_last_user_text(messages: &mut [Message], updated: &str) -> bool {
        for message in messages.iter_mut().rev() {
            if message.role == crate::types::Role::User
                && let crate::types::MessageContent::Text(text) = &mut message.content
            {
                *text = updated.to_string();
                return true;
            }
        }
        false
    }

    pub(super) fn provider_messages(messages: &[Message]) -> Vec<serde_json::Value> {
        // Thinking is not a message of its own: it is the first block of the
        // assistant turn that follows it. Hold it until that turn arrives.
        let mut pending_thinking: Option<ThinkingBlock> = None;
        let mut out: Vec<(String, serde_json::Value)> = Vec::new();
        // The engine stores one tool result per message, but a provider turn
        // has one user message holding every `tool_result` for the preceding
        // assistant turn. Without this, two calls in one assistant message
        // leave the second `tool_use` unanswered in the next message and the
        // provider rejects the request.
        let mut last_user_is_tool_results = false;

        for m in messages
            .iter()
            .filter(|m| !matches!(m.role, crate::types::Role::System))
        {
            if let crate::types::MessageContent::Thinking(block) = &m.content {
                pending_thinking =
                    matches!(m.role, crate::types::Role::Assistant).then(|| block.clone());
                continue;
            }

            // An attached image rides in its own message so that nothing which
            // reads text has to know about it; here it joins the user turn it
            // belongs to as an image block. A tool-result message is off
            // limits — its blocks are already ordered for the provider — so
            // that case opens a fresh user message instead.
            if let crate::types::MessageContent::Image(image) = &m.content {
                pending_thinking = None;
                let block = serde_json::json!({
                    "type": "image",
                    "source": {
                        "type": "base64",
                        "media_type": &image.media_type,
                        "data": &image.data,
                    }
                });
                if !last_user_is_tool_results
                    && let Some((role, existing)) = out.last_mut()
                    && role == "user"
                {
                    let mut blocks = content_blocks(std::mem::take(existing));
                    blocks.push(block);
                    *existing = serde_json::Value::Array(blocks);
                } else {
                    out.push(("user".to_string(), serde_json::Value::Array(vec![block])));
                    last_user_is_tool_results = false;
                }
                continue;
            }

            // A block the provider produced by running its own tool is part
            // of the assistant turn that contains it and is sent back
            // verbatim. Thinking is not involved: a server call is not the
            // model's reasoning, and putting it after a thinking block would
            // be a turn the provider never produced.
            if let crate::types::MessageContent::ServerBlock(server) = &m.content {
                pending_thinking = None;
                last_user_is_tool_results = false;
                push_assistant_content(&mut out, server.block.clone());
                continue;
            }

            let Some(role_str) = (match (&m.role, &m.content) {
                (crate::types::Role::User, _)
                | (crate::types::Role::Tool, crate::types::MessageContent::ToolResult(_)) => {
                    Some("user")
                }
                (crate::types::Role::Assistant, _) => Some("assistant"),
                _ => None,
            }) else {
                pending_thinking = None;
                continue;
            };

            let content = match &m.content {
                crate::types::MessageContent::Text(t) => serde_json::Value::String(t.clone()),
                crate::types::MessageContent::ToolCall(tc) => serde_json::json!([
                    {"type": "tool_use", "id": &tc.id, "name": &tc.name, "input": &tc.input}
                ]),
                crate::types::MessageContent::ToolResult(tr) if tr.images.is_empty() => {
                    serde_json::json!([
                        {"type": "tool_result", "tool_use_id": &tr.tool_call_id, "content": &tr.output}
                    ])
                }
                crate::types::MessageContent::ToolResult(tr) => {
                    let mut blocks: Vec<serde_json::Value> = Vec::new();
                    if !tr.output.is_empty() {
                        blocks.push(serde_json::json!({"type": "text", "text": &tr.output}));
                    }
                    for image in &tr.images {
                        blocks.push(serde_json::json!({
                            "type": "image",
                            "source": {
                                "type": "base64",
                                "media_type": &image.media_type,
                                "data": &image.data,
                            }
                        }));
                    }
                    serde_json::json!([
                        {"type": "tool_result", "tool_use_id": &tr.tool_call_id, "content": blocks}
                    ])
                }
                // Thinking, images and server blocks are handled above; kept
                // so the match stays exhaustive.
                crate::types::MessageContent::Thinking(_)
                | crate::types::MessageContent::Image(_)
                | crate::types::MessageContent::ServerBlock(_) => unreachable!(),
            };

            if role_str == "assistant" {
                last_user_is_tool_results = false;
                if let Some(block) = pending_thinking.take() {
                    let content = prepend_thinking_block(&block, content);
                    push_assistant_content(&mut out, content);
                } else {
                    push_assistant_content(&mut out, content);
                }
            } else if matches!(m.role, crate::types::Role::Tool) {
                if last_user_is_tool_results
                    && let Some((role, existing)) = out.last_mut()
                    && role == "user"
                {
                    let mut blocks = content_blocks(std::mem::take(existing));
                    blocks.extend(content_blocks(content));
                    *existing = serde_json::Value::Array(blocks);
                    continue;
                }
                pending_thinking = None;
                out.push((role_str.to_string(), content));
                last_user_is_tool_results = true;
            } else {
                // Thinking can only belong to an assistant turn; a user or
                // tool message means there is no turn to attach it to.
                pending_thinking = None;
                last_user_is_tool_results = false;
                out.push((role_str.to_string(), content));
            }
        }

        out.into_iter()
            .map(|(role, content)| serde_json::json!({"role": role, "content": content}))
            .collect()
    }

    pub(super) fn build_request_context(
        &self,
        turn_number: u32,
        options: &SubmitOptions,
    ) -> RequestContext {
        let mut context = RequestContext {
            session_id: Some(self.session.session_id.to_string()),
            device_id: std::env::var("CODAPE_DEVICE_ID").ok(),
            turn_id: Some(turn_number.to_string()),
            agent_id: options.agent_id.clone(),
            request_id: None,
            provider_hints: options.provider_hints.clone().into_iter().collect(),
        };
        // The session's effort is a default, not an override: a level the
        // caller set on this turn's options wins, which is also what lets a
        // future per-turn control land without touching this.
        if context.reasoning_effort().is_none()
            && let Some(effort) = self.reasoning_effort
        {
            context.set_reasoning_effort(effort);
        }
        context
    }

    /// Validate structured output if a schema is configured.
    ///
    /// Returns the validated content string. If validation fails and retries
    /// are exhausted, returns the original content with a warning appended.
    pub(super) fn validate_structured_output(&self, content: String) -> String {
        let Some(ref validator) = self.structured_output else {
            return content;
        };

        // First attempt (retries tracked per-turn)
        let result = validator.validate(&content, 0);
        match result {
            ValidationResult::Valid(_) => content,
            ValidationResult::Invalid { error, retries } => {
                tracing::warn!("Structured output validation failed: {error} (retry {retries})");
                let warning = format!("\n\n<!-- Structured output validation failed: {error} -->");
                format!("{content}{warning}")
            }
        }
    }

    /// Record a provider thinking block as part of the assistant turn.
    ///
    /// It is stored as its own [`Message`] so the runtime keeps the block
    /// intact; [`Self::provider_messages`] folds it into the next assistant
    /// message when the request is built.
    pub(super) fn push_thinking_message(
        &mut self,
        turn: &mut TurnRuntime,
        thinking: Option<ThinkingBlock>,
    ) {
        let Some(block) = thinking else {
            return;
        };
        let msg = Message {
            role: crate::types::Role::Assistant,
            content: crate::types::MessageContent::Thinking(block),
        };
        self.push_history_message(turn, msg);
    }

    pub(super) fn push_visible_assistant_message(
        &mut self,
        turn: &mut TurnRuntime,
        content: String,
    ) {
        if content.trim().is_empty() {
            return;
        }
        let assistant_msg = Message::assistant(content);
        turn.messages.push(assistant_msg.clone());
        self.session.messages.push(assistant_msg);
    }

    /// Record an assistant answer with any provider-run tool block in place.
    ///
    /// The engine stores one message per block kind, but a provider turn is a
    /// single assistant message whose blocks are ordered — a search result is
    /// emitted *before* the text that cites it. Writing the text first and
    /// the blocks after would replay a turn the provider never produced, and
    /// it validates the replay. Each block arrives with the byte offset of
    /// the text that preceded it, so the text is split there and the pieces
    /// are written in order.
    ///
    /// Offsets are clamped to a character boundary: a provider that reports a
    /// position inside a multi-byte character must not be able to panic the
    /// turn, and losing a character's worth of ordering is a smaller harm
    /// than losing the table.
    pub(super) fn push_assistant_content_with_server_blocks(
        &mut self,
        turn: &mut TurnRuntime,
        content: String,
        server_blocks: &[(usize, serde_json::Value)],
    ) {
        if server_blocks.is_empty() {
            self.push_visible_assistant_message(turn, content);
            return;
        }

        let mut cursor = 0usize;
        for (offset, block) in server_blocks {
            let mut offset = (*offset).min(content.len());
            while offset > cursor && !content.is_char_boundary(offset) {
                offset -= 1;
            }
            if offset > cursor {
                let segment = content[cursor..offset].to_string();
                self.push_visible_assistant_message(turn, segment);
                cursor = offset;
            }
            let msg = Message {
                role: crate::types::Role::Assistant,
                content: crate::types::MessageContent::ServerBlock(crate::types::ServerBlock::new(
                    block.clone(),
                )),
            };
            turn.messages.push(msg.clone());
            self.session.messages.push(msg);
        }

        if cursor < content.len() {
            let tail = content[cursor..].to_string();
            self.push_visible_assistant_message(turn, tail);
        }
    }

    /// Format the installed team context for injection into the request.
    ///
    /// Returns `None` when no context is installed or it carries no notes,
    /// work items, or activity, so an empty context never changes the prompt.
    /// The lists are bounded: a long-lived team can accumulate hundreds of
    /// entries, and the point of the injection is shared working state, not a
    /// full audit log.
    pub(super) fn team_context_block(&self) -> Option<String> {
        use std::fmt::Write as _;

        const MAX_NOTES: usize = 20;
        const MAX_WORK_ITEMS: usize = 10;
        const MAX_ACTIVITY: usize = 10;

        let context = self.team_context.as_ref()?.lock().ok()?;
        if context.shared_notes.is_empty()
            && context.in_progress.is_empty()
            && context.recent_activity.is_empty()
        {
            return None;
        }

        let mut block = format!("Team context (team {}):", context.team_id);
        if !context.shared_notes.is_empty() {
            block.push_str("\nShared notes:");
            for note in context.shared_notes.iter().take(MAX_NOTES) {
                let _ = write!(
                    block,
                    "\n- {} (by {}): {}",
                    note.title, note.author_id, note.content
                );
            }
        }
        if !context.in_progress.is_empty() {
            block.push_str("\nIn progress:");
            for item in context.in_progress.iter().take(MAX_WORK_ITEMS) {
                let _ = write!(
                    block,
                    "\n- {} (worker {}, {} steps remaining)",
                    item.description, item.worker_id, item.remaining_steps
                );
            }
        }
        if !context.recent_activity.is_empty() {
            block.push_str("\nRecent activity:");
            for entry in context.recent_activity.iter().take(MAX_ACTIVITY) {
                let _ = write!(block, "\n- {}: {}", entry.member_id, entry.description);
            }
        }
        Some(block)
    }

    /// Build the prompt context from session state.
    /// The prompt this turn is answering.
    ///
    /// `execute_turn` takes no prompt parameter — the prompt is the last user
    /// message on the session — and the `UserPromptSubmit` hook used to be
    /// handed `custom_system_prompt` instead. That is almost always empty, so a
    /// hook that inspects the prompt it is supposedly being told about saw
    /// nothing at all.
    pub(super) fn submitted_prompt(&self) -> String {
        self.session
            .messages
            .iter()
            .rev()
            .find_map(|message| match (&message.role, &message.content) {
                (crate::types::Role::User, crate::types::MessageContent::Text(text)) => {
                    Some(text.clone())
                }
                _ => None,
            })
            .unwrap_or_default()
    }

    /// Replace the prompt the user just submitted with a hook's
    /// `updatedInput`.
    ///
    /// The prompt is already in the session and, because `build_context` runs
    /// before the pre-submit hook, in this turn's request snapshot. Both are
    /// updated so the model sees the replacement and later turns keep it.
    pub(super) fn apply_updated_prompt(&mut self, turn: &mut TurnRuntime, updated: &str) {
        if Self::replace_last_user_text(&mut self.session.messages, updated) {
            Self::replace_last_user_text(&mut turn.messages, updated);
        }
    }

    /// Estimate the tokens the serialized tool schemas add to a request.
    ///
    /// The API client builds this array from the same [`ToolInfo`] values, in
    /// the same shape, so the estimate covers exactly what is sent: the
    /// schemas are not messages, and a request's biggest fixed cost after the
    /// system prompt is usually this array.
    pub(super) fn tool_schema_tokens(tools: &[ToolInfo]) -> usize {
        if tools.is_empty() {
            return 0;
        }
        let schemas: Vec<serde_json::Value> =
            tools.iter().map(ToolInfo::request_declaration).collect();
        PromptCompiler::estimate_tokens(&serde_json::Value::Array(schemas).to_string())
    }

    pub(super) fn build_context(&mut self, turn: &mut TurnRuntime, options: &SubmitOptions) {
        // Assemble context using PromptCompiler. The tool list is the request's
        // own — provider-run declarations included when the session uses them —
        // so the schema-token estimate covers what is actually sent.
        let available_tools = self.request_tools();
        turn.tool_schema_tokens = Self::tool_schema_tokens(&available_tools);
        let ctx = PromptContext {
            cwd: self.session.cwd.as_path(),
            available_tools,
            denied_tools: &self.denied_tools,
            model: &self.model,
            budget: &turn.budget,
        };
        let assembled: AssembledContext = self.prompt_compiler.assemble(&ctx);

        let denied_count = self.denied_tools.len();

        // Prepend context messages (CLAUDE.md wrapped as user message)
        for msg in &assembled.context_messages {
            turn.messages.push(msg.clone());
        }

        // Add system prompt
        turn.messages.push(Message::system(assembled.system_prompt));

        // Team collaboration: the CLI installs a `TeamContext` only when the
        // flag is on. Reading it here makes the shared notes, in-progress work
        // and recent activity part of every request. With no context installed
        // (the default) this adds nothing, so the prompt is unchanged.
        if let Some(team_context) = self.team_context_block() {
            turn.messages.push(Message::system(team_context));
        }

        // Add session conversation messages (after system context). Note the
        // range: this is the only part of the request that is history, and
        // the only part compaction may replace.
        let history_start = turn.messages.len();
        turn.messages.extend(self.session.messages.iter().cloned());
        turn.set_history_range(history_start, turn.messages.len());

        // Inject denied tool call summaries from previous turns
        if !self.denied_tools.is_empty() {
            let denied_summary = self.format_denied_tools_summary();
            turn.messages.push(Message::system(denied_summary));
            self.denied_tools.clear();
        }

        // Surface a test regression once, in the turn that follows it. The
        // reminder is deliberately advisory: the model may still have a good
        // reason for the failure, but it cannot miss that a test it ran green
        // went red after an edit.
        for reminder in self.test_guard.take_pending() {
            turn.messages.push(Message::system(reminder));
        }

        // A background job that finished since the previous request says so
        // here, for the same reason: it is news the model did not ask for.
        // Measured cost of not having it — on `biped` the run spent 27 tool
        // calls waiting for jobs it had started, and on `ks-solver` 16, because
        // nothing ever told it one had ended. It is a system message rather
        // than a tool result because there is no request to attach it to: the
        // job's supervisor is a spawned task, and its exit lands wherever it
        // likes.
        for notice in self.settled_jobs.take_pending() {
            // Also on the event channel: the model reads the message, and a
            // person watching the session sees the job end without having to
            // re-read the transcript. `turn.messages` is per-request, so this
            // is the only surface that outlives it.
            let _ = self.event_tx.send(EngineEvent::Notification {
                message: notice.clone(),
            });
            // Placement matters and is the same as the two injections above:
            // every system message joins into one `system` string and the cache
            // breakpoint goes before the working-tree snapshot, so this text
            // sits inside the cached prefix. That bounds the cost of a notice
            // to one prefix re-write per job, which is the price the denied-tool
            // and test-guard summaries already pay; do not move this below the
            // snapshot, or the cached prefix stops being byte-identical between
            // turns.
            turn.messages.push(Message::system(notice));
        }

        // Append custom system prompt if provided
        if let Some(ref prompt) = options.custom_system_prompt {
            turn.messages.push(Message::system(prompt.clone()));
        }

        // Append turn-specific system prompt
        if let Some(ref prompt) = options.append_system_prompt {
            turn.messages.push(Message::system(prompt.clone()));
        }

        // Inject JSON schema instructions for structured output
        if let Some(ref schema) = options.json_schema {
            let instruction = format!(
                "You must respond with ONLY valid JSON that matches this schema:\n{}",
                serde_json::to_string_pretty(schema).unwrap_or_default()
            );
            turn.messages.push(Message::system(instruction));
        }

        // The working-tree snapshot goes last of the system messages.
        //
        // Two things depend on that placement. The request builder splits the
        // joined `system` string at [`PromptCompiler::SYSTEM_CONTEXT_MARKER`]
        // and puts the cache breakpoint on the stable block *before* the
        // snapshot, so only the snapshot's own bytes are re-written when a
        // tool touches the tree — that is what keeps the cached prefix stable
        // across the turns of a session. And the cassette digest strips the
        // same tail, so a recording is not pinned to one working tree. The
        // marker is last here, and the snapshot must stay last, or the split
        // would leave volatile text inside the marked block.
        if !assembled.system_context.is_empty() {
            turn.messages.push(Message::system(format!(
                "{}{}",
                PromptCompiler::SYSTEM_CONTEXT_MARKER,
                assembled.system_context
            )));
        }

        // Replay user messages if provided (for session resume)
        if let Some(ref replay) = options.replay_user_messages {
            for msg in replay {
                turn.messages.push(msg.clone());
            }
        }

        tracing::debug!(
            "BuildContext: {} messages, {} estimated tokens ({} denied tools injected)",
            turn.messages.len(),
            assembled.estimated_tokens,
            denied_count,
        );
    }
}
