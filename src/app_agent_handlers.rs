//! AgentEvent handler methods split out of `app.rs`.

use tokio::sync::mpsc::error::TryRecvError;

use crate::agent::compaction::CompactionOutcome;
use crate::agent::runner::SteeringCommand;
use crate::agent::types::AgentEvent;
use crate::app::{App, RetryTarget, StreamingStatus};
use crate::app_event::AppEvent;
use crate::context_window::context_window_for_model;
use crate::live_turn::{LiveToolEntry, LiveToolResult};
use crate::llm::{AssistantPhase, DisplayRange, Message, UsageStats};
use crate::provider_manager::{active_provider_display_name, format_provider_error_for_display};
use crate::session_event::SessionEvent;
use crate::session_ipc::{CompletionPublisher, ErrorBody, IpcCommand};

/// Current wall-clock time as seconds since UNIX epoch.
pub(crate) fn now_ts() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

impl App {
    // ── Agent event handling ──────────────────────────────────────────────────

    /// Current wall-clock time as seconds since UNIX epoch.
    pub(crate) fn now_ts() -> u64 {
        now_ts()
    }

    /// Flush `pending_turn_events` to the event log and clear the buffer.
    ///
    /// Called at every turn-completion boundary (`TurnEnd`, `Done`, `Error`).
    pub(crate) fn flush_turn_events(&mut self) {
        self.session.flush_turn_events();
    }

    /// Append a single event to the event log immediately (for events that are
    /// complete units on their own: `UserMessage`, `ModelChanged`,
    /// `ThinkingLevelChanged`).
    pub(crate) fn append_event_immediate(&mut self, ev: SessionEvent) {
        self.session.append_event_immediate(ev);
    }

    pub fn apply_app_event(&mut self, ev: AppEvent) {
        match ev {
            AppEvent::Agent(ev) => {
                self.apply_agent_event(ev);
                self.drain_app_events();
            }
            AppEvent::ModelsReady(result) => self.apply_model_list(result),
            AppEvent::Login(ev) => self.apply_login_event(ev),
            AppEvent::AskUser(req) => self.receive_ask_request(req),
            #[cfg(unix)]
            AppEvent::SudoAskpass(request) => self.receive_sudo_askpass(request),
            #[cfg(unix)]
            AppEvent::SudoComplete(token) => self.complete_sudo(&token),
            AppEvent::ShellComplete { call_id, result } => self.on_shell_complete(call_id, result),
            AppEvent::ContextLoaded(ctx) => self.apply_loaded_context(ctx),
            #[cfg(all(feature = "restart", unix))]
            AppEvent::Restart => self.on_restart_requested(),
            AppEvent::Ipc(command) => self.handle_ipc_command(command),
            AppEvent::IpcNotification { cwd, event } => self.handle_ipc_notification(cwd, event),
        }
    }

    #[cfg(unix)]
    fn receive_sudo_askpass(&mut self, request: crate::sudo_ipc::AskpassRequest) {
        let Some(state) = crate::sudo_ipc::note_askpass(&request.token) else {
            let _ = request
                .reply
                .send(crate::sudo_ipc::Response::denied(request.id));
            return;
        };
        if state.askpass_count == 1
            && self.sudo.mode == Some(crate::sudo_state::ApprovalMode::AllSession)
            && let Some(password) = self.sudo.password.clone()
        {
            let _ = request
                .reply
                .send(crate::sudo_ipc::Response::password(request.id, password));
            return;
        }
        if state.askpass_count > 1 {
            self.sudo.clear_password();
        }
        self.sudo.prompt = request.prompt.clone();
        self.sudo.enqueue(request, state.command);
        self.sudo.activate_next();
        if self.sudo.active.is_some() && !self.selection.active {
            if state.askpass_count > 1
                || self.sudo.mode == Some(crate::sudo_state::ApprovalMode::AllSession)
            {
                self.sudo.password_entry = true;
                self.reset_textarea();
                self.textarea.set_mask_char('•');
            } else {
                self.enter_sudo_approval_mode();
            }
        }
    }

    #[cfg(unix)]
    fn complete_sudo(&mut self, _token: &str) {
        if matches!(self.sudo.mode, Some(crate::sudo_state::ApprovalMode::Once)) {
            self.sudo.mode = None;
            self.sudo.clear_password();
        }
        self.sudo.active = None;
        self.sudo.activate_next();
        if self.sudo.active.is_some() && !self.selection.active {
            self.enter_sudo_approval_mode();
        }
    }

    fn handle_ipc_notification(&mut self, cwd: String, event: serde_json::Value) {
        let name = event
            .get("event")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("unknown");
        let payload = event
            .get("payload")
            .cloned()
            .unwrap_or(serde_json::Value::Null);
        let cwd = crate::session_ipc::display_path(&cwd);
        let turn = payload
            .get("turn_id")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("unknown");
        let message = if name == "agent.completed" {
            let status = payload
                .get("status")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("unknown");
            let answer = payload
                .pointer("/response/content")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("");
            let error = payload
                .get("error")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("");
            format!(
                "External worker completed ({status}).\nWorkspace: {cwd}\nTurn: {turn}\n\n{answer}{error}"
            )
        } else {
            format!(
                "External worker event: {name}.\nWorkspace: {cwd}\nTurn: {turn}\nDetails: {payload}"
            )
        };
        if self.streaming() {
            if let Some(tx) = self.runtime.steering_tx()
                && tx.send(SteeringCommand::Enqueue(message.clone())).is_ok()
            {
                self.runtime.queued_steering.push(message);
            }
        } else {
            self.ipc_notifications.push(message);
        }
    }

    /// Handle the `restart_host` tool's request to re-exec the binary.
    ///
    /// Persists the in-flight turn — including the unanswered `restart_host`
    /// `ToolCall` — so the resumed process can detect and complete it, then
    /// flags the main loop to shut down and re-exec.
    #[cfg(all(feature = "restart", unix))]
    fn on_restart_requested(&mut self) {
        self.finalise_assistant_turn_event();
        self.flush_turn_events();
        self.persist_messages();
        self.pending_restart = true;
    }

    fn handle_ipc_command(&mut self, command: IpcCommand) {
        match command {
            IpcCommand::Subscribe {
                connection_id,
                events,
            } => {
                self.ipc_subscribers
                    .push((connection_id, CompletionPublisher::from_sender(events)));
            }
            IpcCommand::Disconnect { connection_id } => {
                self.ipc_subscribers.retain(|(id, _)| *id != connection_id);
                if self.ipc_owner == Some(connection_id) {
                    self.ipc_owner = None;
                    if self
                        .ipc_prompt
                        .as_ref()
                        .is_some_and(|(id, _, _)| *id == connection_id)
                    {
                        self.ipc_prompt = None;
                    }
                    self.ipc_turn = None;
                }
            }
            IpcCommand::Request {
                connection_id,
                op,
                params,
                reply,
            } => {
                // A disconnected request may already be queued in AppEvent.
                // Never grant control or enqueue input for a dead reply receiver.
                if reply.is_closed() {
                    return;
                }
                match op.as_str() {
                    "inspect_session" => {
                        let session_id = self.session.current_session_id.clone();
                        let log_path = session_id.as_ref().and_then(|id| {
                            self.session
                                .session_store
                                .as_ref()
                                .and_then(|store| store.resolve_event_log_path(id).ok())
                        });
                        let result = serde_json::json!({
                            "protocol_version": crate::session_ipc::PROTOCOL_VERSION,
                            "session_id": session_id,
                            "cwd": self.session.current_cwd,
                            "pid": std::process::id(),
                            "log_path": log_path,
                            "capabilities": ["inspect_session", "get_state", "post_prompt", "completion_events"]
                        });
                        let _ = reply.send(Ok(result));
                    }
                    "get_state" => {
                        let status = if self.streaming() { "looping" } else { "idle" };
                        let activity = if self.streaming() {
                            Some(format!("{:?}", self.agent_turn.activity).to_lowercase())
                        } else {
                            None
                        };
                        let _ = reply.send(Ok(serde_json::json!({"status": status, "activity": activity, "queued_steering_count": self.queued_steering().len(), "pending_ask": self.has_pending_ask()})));
                    }
                    "post_prompt" => {
                        let text = params
                            .get("text")
                            .and_then(serde_json::Value::as_str)
                            .unwrap_or("")
                            .trim()
                            .to_string();
                        if text.is_empty() {
                            let _ = reply.send(Err(ErrorBody {
                                code: "prompt_empty".into(),
                                message: "prompt must not be empty".into(),
                            }));
                        } else if self.streaming() {
                            if self.ipc_owner != Some(connection_id) {
                                let _ = reply.send(Err(ErrorBody {
                                    code: "control_owned".into(),
                                    message: "the active session is not owned by this IPC client"
                                        .into(),
                                }));
                            } else {
                                let accepted = self.runtime.steering_tx().is_some_and(|tx| {
                                    tx.send(SteeringCommand::Enqueue(text.clone())).is_ok()
                                });
                                if accepted {
                                    self.runtime.queued_steering.push(text);
                                }
                                let _ = reply.send(Ok(
                                serde_json::json!({"accepted": accepted, "mode": "steering", "turn_id": self.ipc_turn.as_ref().map(|(id, _)| id)}),
                            ));
                            }
                        } else if let Some(owner) = self.ipc_owner {
                            if owner != connection_id {
                                let _ = reply.send(Err(ErrorBody {
                                    code: "control_owned".into(),
                                    message: "the session is controlled by another IPC client"
                                        .into(),
                                }));
                            } else {
                                self.ipc_prompt = Some((connection_id, text, reply));
                            }
                        } else {
                            self.ipc_owner = Some(connection_id);
                            self.ipc_prompt = Some((connection_id, text, reply));
                        }
                    }
                    _ => {
                        let _ = reply.send(Err(ErrorBody {
                            code: "unknown_operation".into(),
                            message: op,
                        }));
                    }
                }
            }
        }
    }

    pub(crate) fn take_ipc_prompt(&mut self) -> Option<crate::session_ipc::PendingPrompt> {
        let prompt = self.ipc_prompt.take()?;
        if prompt.2.is_closed() {
            if self.ipc_owner == Some(prompt.0) {
                self.ipc_owner = None;
                self.ipc_turn = None;
            }
            return None;
        }
        Some(prompt)
    }

    // ── AgentEvent handlers ───────────────────────────────────────────────────

    /// Dispatch an `AgentEvent` to the appropriate named handler.
    pub fn apply_agent_event(&mut self, ev: AgentEvent) {
        match ev {
            AgentEvent::ActivityChanged(activity) => self.agent_turn.set_activity(activity),
            AgentEvent::TurnStart { continuation } => self.on_turn_start(continuation),
            AgentEvent::ThinkingToken(token) => self.on_thinking_token(token),
            AgentEvent::Usage(usage) => self.on_usage(usage),
            AgentEvent::TextToken { text, phase } => self.on_text_token(text, phase),
            AgentEvent::ToolCallIntent {
                id,
                name,
                streaming_field,
            } => self.on_tool_call_intent(id, name, streaming_field),
            AgentEvent::ToolCallArgsDelta { id, partial_json } => {
                self.on_tool_call_args_delta(id, partial_json)
            }
            AgentEvent::SteeringConsumed { text } => self.on_steering_consumed(text),
            AgentEvent::StatusUpdate(msg) => self.on_status_update(msg),
            AgentEvent::Compacting => self.on_compacting(),
            AgentEvent::CompactionDone(outcome) => self.on_compaction_done(outcome),
            AgentEvent::ToolCallStart { id, name, args } => self.on_tool_call_start(id, name, args),
            AgentEvent::ToolOutputChunk { id, chunk } => self.on_tool_output_chunk(id, chunk),
            AgentEvent::ToolCallEnd { id, result } => self.on_tool_call_end(id, result),
            AgentEvent::ExternalFileChange { paths: _, changes } => {
                self.on_external_file_change(changes)
            }
            AgentEvent::TurnEnd => self.on_turn_end(),
            AgentEvent::FinalResponse { text } => self.notify_agent_loop_halt(&text),
            AgentEvent::Done => self.on_agent_done(),
            AgentEvent::Cancelled => self.on_agent_cancelled(),
            AgentEvent::Error {
                error,
                diagnostics,
                partial_content,
                partial_thinking,
            } => self.on_agent_error(error, diagnostics, partial_content, partial_thinking),
        }
    }

    fn on_thinking_token(&mut self, token: String) {
        self.agent_turn.record_chunk(std::time::Instant::now());
        self.session
            .live_turn
            .assistant_thinking
            .get_or_insert_with(String::new)
            .push_str(&token);
    }

    fn on_usage(&mut self, usage: UsageStats) {
        self.latest_usage = Some(usage);

        // Detect unexpected prompt cache misses: the current response shows
        // zero cached tokens even though a recent previous turn (within the
        // 5-minute TTL) should have populated the cache.
        if usage.cached_tokens == Some(0) {
            let current_input = usage.input_tokens.unwrap_or(0);
            // Only warn when the current input is large enough that caching
            // would be meaningful (>= the Sonnet 4.6 minimum threshold).
            if current_input >= 1024 {
                // Scan the session event log for a recent previous assistant
                // turn whose total tokens exceeded the minimum threshold.
                let now = now_ts();
                let found_recent_turn = self.session.session_state.as_ref().is_some_and(|ss| {
                    ss.events().iter().rev().any(|ev| {
                        if let SessionEvent::AssistantMessage {
                            usage: Some(prev),
                            timestamp,
                            ..
                        } = ev
                        {
                            let within_ttl = now.saturating_sub(*timestamp) < 300;
                            let prev_had_enough = prev.total_tokens.unwrap_or(0) >= 1024;
                            within_ttl && prev_had_enough
                        } else {
                            false
                        }
                    })
                });
                self.cache_miss_warning = found_recent_turn;
                if found_recent_turn {
                    log::warn!(
                        "prompt cache miss: input={}, a previous turn <5min ago should have populated the cache",
                        current_input,
                    );
                }
            }
        } else {
            // Any non-zero (or absent) cache report clears the warning.
            self.cache_miss_warning = false;
        }
    }

    fn on_text_token(&mut self, text: String, phase: AssistantPhase) {
        self.agent_turn.record_chunk(std::time::Instant::now());
        self.session.live_turn.assistant_content.push_str(&text);
        if phase != AssistantPhase::Unknown {
            self.session.live_turn.assistant_phase = phase;
        }
    }

    fn on_tool_call_intent(&mut self, id: String, name: String, streaming_field: Option<String>) {
        self.session.live_turn.assistant_phase = AssistantPhase::Provisional;
        // Create a live entry with no args yet — partial args will stream in.
        self.session.live_turn.tool_entries.push(LiveToolEntry {
            id,
            name,
            args: serde_json::Value::Object(Default::default()),
            partial_args: String::new(),
            partial_snapshot: None,
            streaming_field,
            running_output: String::new(),
            running_output_line_count: 0,
            last_output_line_count: 0,
            result: None,
        });
    }

    fn on_tool_call_args_delta(&mut self, id: String, partial_json: String) {
        if let Some(entry) = self.session.live_turn.find_tool_entry_mut(&id) {
            // Argument deltas are streamed model output too. Refresh the
            // throbber hold-off even when the rendered tool preview has not
            // gained another visual row.
            self.agent_turn.record_chunk(std::time::Instant::now());
            entry.partial_args.push_str(&partial_json);
            if let Ok(completed) = jawohl::complete_json(&entry.partial_args)
                && let Ok(parsed) = serde_json::from_str::<serde_json::Value>(&completed)
            {
                entry.partial_snapshot = Some(parsed);
            }
        }
    }

    fn on_steering_consumed(&mut self, text: String) {
        if let Some(crate::agent_runtime::QueueSelection::PendingSteering {
            text: selected,
            consumed,
        }) = self.runtime.queue_selection.as_mut()
            && selected == &text
        {
            *consumed = true;
        }
        if let Some(pos) = self
            .runtime
            .withdrawn_steering
            .iter()
            .position(|m| m == &text)
        {
            self.runtime.withdrawn_steering.remove(pos);
            if let Some(stash_pos) = self.session.drafts.iter().position(|m| m == &text) {
                let mut drafts = self.session.drafts.clone();
                drafts.remove(stash_pos);
                let session_id = self.session.current_session_id.clone();
                if let (Some(store), Some(session_id)) =
                    (self.session.session_store.as_ref(), session_id.as_deref())
                    && store.save_stash_for_session(session_id, &drafts).is_ok()
                {
                    self.session.drafts = drafts;
                    self.session.refresh_resume_availability();
                } else {
                    self.push_notice(Message::assistant(
                        "[consumed steering could not be removed from the saved draft stash]",
                    ));
                }
            }
            self.append_user_message(text);
            return;
        }
        if let Some(pos) = self.runtime.queued_steering.iter().position(|m| m == &text) {
            self.runtime.queued_steering.remove(pos);
        }
        // Flush any buffered assistant turn events first so the assistant
        // response appears before the steering message in the conversation log.
        // (The agent sends SteeringConsumed before TurnEnd, so without this the
        // UserMessage would be committed before the AssistantMessage.)
        if !self.session.pending_turn_events.is_empty() {
            self.finalise_assistant_turn_event();
            self.flush_turn_events();
        }
        // Steering messages are user messages — append immediately.
        self.append_user_message(text);
    }

    fn on_status_update(&mut self, msg: String) {
        self.agent_turn.set_status(Some(if msg.is_empty() {
            StreamingStatus::Waiting
        } else {
            StreamingStatus::Message(msg)
        }));
    }

    fn on_compacting(&mut self) {
        self.agent_turn
            .set_status(Some(StreamingStatus::Message("compacting…".to_string())));
    }

    #[allow(clippy::too_many_arguments)]
    fn on_compaction_done(&mut self, outcome: CompactionOutcome) {
        let tokens_after = outcome.tokens_after;
        let ev = SessionEvent::CompactionSummary {
            summary: outcome.summary,
            trigger_reason: outcome.trigger_reason,
            context_window: outcome.context_window,
            reserve_tokens: outcome.reserve_tokens,
            keep_recent_tokens: outcome.keep_recent_tokens,
            tokens_before: outcome.tokens_before,
            tokens_after: outcome.tokens_after,
            retained_event_count: Some(outcome.retained_event_count),
            read_files: outcome.read_files,
            modified_files: outcome.modified_files,
            timestamp: Self::now_ts(),
        };
        self.append_event_immediate(ev);
        // append_immediate already updates display incrementally via SessionState.
        self.latest_usage = Some(UsageStats {
            input_tokens: Some(tokens_after),
            output_tokens: None,
            total_tokens: Some(tokens_after),
            cached_tokens: None,
        });
        self.log_view.auto_scroll = true;
        self.persist_messages();
    }

    fn on_tool_call_start(&mut self, id: String, name: String, args: serde_json::Value) {
        // The live entry was already created by on_tool_call_intent when the
        // LLM started the tool block. Update it with the complete args.
        // If for some reason no intent entry exists (e.g. provider that skips
        // ToolCallIntent), push a new one.
        if let Some(entry) = self.session.live_turn.find_tool_entry_mut(&id) {
            entry.args = args.clone();
            entry.partial_snapshot = Some(args.clone());
            // Args are now complete — clear the streaming buffer so the UI
            // uses the finalized rendering path rather than the partial one.
            entry.partial_args.clear();
        } else {
            self.session.live_turn.tool_entries.push(LiveToolEntry {
                id: id.clone(),
                name: name.clone(),
                args: args.clone(),
                partial_args: String::new(),
                partial_snapshot: Some(args.clone()),
                streaming_field: None,
                running_output: String::new(),
                running_output_line_count: 0,
                last_output_line_count: 0,
                result: None,
            });
        }
        // ToolCall is buffered; only flushed together with its result.
        self.session
            .pending_turn_events
            .push(SessionEvent::ToolCall {
                id,
                name,
                args,
                include_in_llm: true,
                timestamp: Self::now_ts(),
            });
    }

    fn on_tool_output_chunk(&mut self, id: String, chunk: String) {
        if let Some(entry) = self.session.live_turn.find_tool_entry_mut(&id) {
            // Count newlines in just the incoming chunk (O(1) relative to
            // the accumulated output) instead of re-scanning the entire
            // running_output string every time.
            let chunk_newlines = chunk.chars().filter(|&c| c == '\n').count();
            entry.running_output.push_str(&chunk);
            entry.running_output_line_count += chunk_newlines;

            // Truncate running_output during streaming so that memory and
            // render cost stay bounded even for long-running commands that
            // produce huge volumes of output (e.g. reading from /dev/ttyUSB0).
            // Uses the same limits as the final truncation: 2000 lines / 50 KiB.
            use crate::agent::tools::truncate::truncate_tail_with_limits;
            let tr = truncate_tail_with_limits(
                &entry.running_output,
                crate::agent::tools::truncate::DEFAULT_MAX_LINES,
                crate::agent::tools::truncate::DEFAULT_MAX_BYTES,
            );
            if tr.truncated {
                entry.running_output = tr.content;
                // The pre-truncation line count is no longer accurate after
                // lines were dropped from the head.  Cap it at the number of
                // lines actually kept.
                entry.running_output_line_count =
                    entry.running_output_line_count.min(tr.output_lines);
            }

            // Only signal visible output when the visual block grows.
            // Tail-truncated bodies are capped at 8 lines (default tail_lines).
            // Once the visual block stops growing, new chunks merely scroll
            // within the same window — keep the throbber visible so it
            // doesn't flicker and shift the text.
            entry.last_output_line_count = entry.running_output_line_count;
        }
    }

    fn on_tool_call_end(&mut self, id: String, result: crate::agent::types::ToolResult) {
        let display_range = result.truncation.as_ref().map(|tr| DisplayRange {
            first_line: tr.first_kept_line,
            last_line: tr.first_kept_line + tr.output_lines - 1,
            total_lines: tr.total_lines,
        });
        // Update the matching live tool entry with its result.
        if let Some(entry) = self.session.live_turn.find_tool_entry_mut(&id) {
            entry.running_output.clear();
            entry.result = Some(LiveToolResult {
                content: result.content.as_text().to_string(),
                is_error: result.is_error,
                display_range: display_range.clone(),
                image_data: result.content.image_base64().map(|(mime, b64)| {
                    crate::llm::ImageData {
                        base64: b64,
                        mime_type: mime.to_string(),
                    }
                }),
            });
        }
        // Resolve the matching pending ToolCall so the result can be inserted
        // immediately after its own intent. Parallel batches emit every
        // `ToolCallStart` (intent) before any `ToolCallEnd` (result), so
        // appending would batch all results after all intents and break the
        // ToolCall/ToolResult pairing the renderer and LLM projection rely on.
        let call_pos = self
            .session
            .pending_turn_events
            .iter()
            .rposition(|e| matches!(e, SessionEvent::ToolCall { id: cid, .. } if cid == &id));
        let name = call_pos
            .and_then(|pos| match &self.session.pending_turn_events[pos] {
                SessionEvent::ToolCall { name, .. } => Some(name.clone()),
                _ => None,
            })
            .unwrap_or_default();
        let insert_at = call_pos
            .map(|pos| pos + 1)
            .unwrap_or(self.session.pending_turn_events.len());
        self.session.pending_turn_events.insert(
            insert_at,
            SessionEvent::ToolResult {
                id,
                name,
                content: result.content.as_text().to_string(),
                image_data: result.content.image_base64().map(|(mime, base64)| {
                    crate::llm::ImageData {
                        base64,
                        mime_type: mime.to_string(),
                    }
                }),
                is_error: result.is_error,
                display_range,
                include_in_llm: true,
                timestamp: Self::now_ts(),
            },
        );
    }

    fn on_shell_complete(&mut self, call_id: String, result: crate::agent::types::ToolResult) {
        // Persist the tool call and result as session events (visible in UI,
        // excluded from LLM projection).
        let ts = Self::now_ts();

        // Extract the command/prefix from the live entry before removing it.
        let (name, args) = if let Some(entry) = self.session.live_turn.find_tool_entry_mut(&call_id)
        {
            // Set the result on the live entry so it renders as complete.
            entry.running_output.clear();
            entry.result = Some(crate::live_turn::LiveToolResult {
                content: result.content.as_text().to_string(),
                is_error: result.is_error,
                display_range: result
                    .truncation
                    .as_ref()
                    .map(|tr| crate::llm::DisplayRange {
                        first_line: tr.first_kept_line,
                        last_line: tr.first_kept_line + tr.output_lines - 1,
                        total_lines: tr.total_lines,
                    }),
                image_data: result.content.image_base64().map(|(mime, b64)| {
                    crate::llm::ImageData {
                        base64: b64,
                        mime_type: mime.to_string(),
                    }
                }),
            });
            (entry.name.clone(), entry.args.clone())
        } else {
            return;
        };

        let content = result.content.as_text().to_string();
        self.append_event_immediate(SessionEvent::ToolCall {
            id: call_id.clone(),
            name,
            args,
            include_in_llm: false,
            timestamp: ts,
        });
        self.append_event_immediate(SessionEvent::ToolResult {
            id: call_id.clone(),
            name: "local_shell".to_string(),
            content,
            image_data: None,
            is_error: result.is_error,
            display_range: None,
            include_in_llm: false,
            timestamp: ts,
        });

        // Remove the live entry now that committed events render it.
        self.session.live_turn.remove_tool_entry(&call_id);
        self.runtime.pending_shell_handle = None;
    }

    fn on_external_file_change(&mut self, changes: Vec<crate::session_event::EnvironmentChange>) {
        self.append_event_immediate(SessionEvent::EnvironmentNotification {
            changes,
            timestamp: Self::now_ts(),
        });
    }

    fn on_turn_start(&mut self, continuation: bool) {
        if continuation {
            self.continue_agent_turn_after_tool();
        } else if !self.agent_turn.is_active() {
            self.agent_turn.start();
            self.log_view.begin_turn(self.agent_turn.turn_generation());
        }
    }

    fn on_turn_end(&mut self) {
        // TurnStart explicitly manages model-invocation state. TurnEnd only
        // finalizes the completed response; Done ends the overall loop.
        // Finalise the assistant message in the pending buffer before
        // flushing, using the current in-memory messages state.
        self.finalise_assistant_turn_event();
        self.flush_turn_events();
        self.persist_messages();

        // If the context window is still unknown for an Ollama model,
        // the first turn may have just loaded it — refresh /api/ps.
        self.maybe_refresh_ollama_context();
    }

    /// If the current provider is Ollama (or Open WebUI with Ollama API)
    /// and the context window is unknown, query `/api/ps` to see if the
    /// model was loaded during the just-completed turn.
    fn maybe_refresh_ollama_context(&self) {
        use crate::provider_instance::ApiType;

        if context_window_for_model(&self.provider.current_model).is_some() {
            return;
        }
        let instance = &self.provider.current_instance;
        if instance.api_type != ApiType::OllamaChatApi {
            return;
        }
        let base_url = instance
            .base_url
            .clone()
            .unwrap_or_else(|| "http://localhost:11434".to_string());
        let api_key = instance.api_key.clone();

        tokio::spawn(async move {
            crate::llm::ollama::fetch_and_cache_running_contexts(&base_url, api_key.as_deref())
                .await;
        });
    }

    fn append_loop_interruption(&mut self, message: &str) {
        self.append_event_immediate(SessionEvent::LoopInterrupted {
            message: message.to_string(),
            timestamp: Self::now_ts(),
        });
    }

    fn on_agent_cancelled(&mut self) {
        let steering_preserved = self.preserve_queued_steering();
        self.clear_pending_ask_after_agent_exit();
        self.publish_ipc_completion("interrupted", None);
        self.end_agent_turn();
        self.runtime.clear_agent_handle();
        if steering_preserved {
            self.runtime.queue_selection = None;
            self.runtime.queue_saved_input = None;
        }
        self.agent_turn
            .set_status(Some(StreamingStatus::CompletedMessage(
                "[agent loop aborted]".to_string(),
            )));
        self.agent_turn.holdoff_started_at = None;
        self.append_loop_interruption("Agent loop interrupted by user request");
        self.persist_messages();
    }

    fn on_agent_done(&mut self) {
        let interrupted = self.runtime.abort_stage >= crate::agent::types::CancelLevel::SoftStop;
        let steering_preserved = !interrupted || self.preserve_queued_steering();
        self.clear_pending_ask_after_agent_exit();
        self.publish_ipc_completion(
            if interrupted {
                "interrupted"
            } else {
                "success"
            },
            None,
        );
        self.end_agent_turn();
        self.runtime.clear_agent_handle();
        if !interrupted {
            self.runtime.queued_steering.clear();
        }
        if steering_preserved {
            self.runtime.queue_selection = None;
            self.runtime.queue_saved_input = None;
        }
        if interrupted {
            self.append_loop_interruption("Agent loop stopped after turn by user request");
        }
        // The final TurnEnd already flushed the turn buffer.
        // Done only cleans up live streaming state.
        self.persist_messages();
    }

    fn publish_ipc_completion(&mut self, status: &str, error: Option<&str>) {
        let session_id = self.session.current_session_id.clone().unwrap_or_default();
        let log_path = self
            .session
            .session_store
            .as_ref()
            .and_then(|store| store.resolve_event_log_path(&session_id).ok())
            .unwrap_or_default();
        let (turn_id, event_start) = self.ipc_turn.take().unwrap_or_default();
        let response = (status == "success")
            .then(|| {
                self.session.session_state.as_ref().and_then(|state| {
                    state
                        .events()
                        .get(event_start..)
                        .unwrap_or_default()
                        .iter()
                        .rev()
                        .find(|event| matches!(event, SessionEvent::AssistantMessage { .. }))
                })
            })
            .flatten();
        let event = crate::session_ipc::completion_event(
            &session_id,
            &turn_id,
            status,
            &log_path,
            response,
            error,
        );
        if let Some(owner) = self.ipc_owner.take() {
            for (id, subscriber) in &self.ipc_subscribers {
                if *id == owner {
                    subscriber.publish(event.clone());
                }
            }
        }
    }

    fn on_agent_error(
        &mut self,
        e: crate::llm::ProviderError,
        diagnostics: Box<crate::session_event::TurnFailureDiagnostics>,
        partial_content: String,
        partial_thinking: Option<String>,
    ) {
        let mut diagnostics = *diagnostics;
        self.end_agent_turn();
        self.runtime.clear_agent_handle();

        let is_unauthorized = e.kind == crate::llm::ProviderErrorKind::Unauthorized;

        if is_unauthorized
            && self.login.auth_retry_budget > 0
            && self.trigger_auth_refresh(RetryTarget::AgentTurn)
        {
            self.runtime.queued_steering.clear();
            self.runtime.queue_selection = None;
            self.runtime.queue_saved_input = None;
            log::debug!(
                "received 401, refresh triggered: provider={} remaining_budget= {}",
                self.provider.current_instance.id,
                self.login.auth_retry_budget
            );
            self.login.auth_retry_budget -= 1;
            // Discard pending events and in-flight turn state — the turn will be
            // retried after the token refresh completes. The throbber stays
            // visible via login.refresh_in_progress while the refresh is in flight.
            self.session.pending_turn_events.clear();
            self.session.live_turn.clear_turn();
        } else {
            if self.runtime.abort_stage >= crate::agent::types::CancelLevel::SoftStop {
                self.preserve_queued_steering();
            } else {
                self.runtime.queued_steering.clear();
                self.runtime.queue_selection = None;
                self.runtime.queue_saved_input = None;
            }
            self.publish_ipc_completion("error", Some(&e.message));
            let provider_label = active_provider_display_name(
                &self.provider.current_instance.id,
                &self.provider.instances,
            );
            let rendered = format_provider_error_for_display(&provider_label, &e);
            diagnostics.provider = self.provider.current_instance.id.clone();
            diagnostics.api_route = crate::provider::diagnostic_api_route(
                &self.provider.current_instance,
                &self.provider.current_model,
            );
            if diagnostics.model.is_empty() {
                diagnostics.model = self.provider.current_model.clone();
            }
            if diagnostics.provider_source.is_empty() {
                diagnostics.provider_source = e.source.clone();
            }
            if diagnostics.error_code.is_none() {
                diagnostics.error_code = e.code.clone();
            }
            if diagnostics.request_id.is_none() {
                diagnostics.request_id = e.request_id.clone();
            }
            diagnostics.status_code = diagnostics.status_code.or(e.status_code);
            // Retain the partial streamed response and safe diagnostics with the
            // failure, while clearing uncommitted tool batches. The failed
            // attempt stays out of the LLM projection and remains visible.
            let partial_content = if partial_content.is_empty() {
                self.session.live_turn.assistant_content.clone()
            } else {
                partial_content
            };
            let partial_thinking =
                partial_thinking.or_else(|| self.session.live_turn.assistant_thinking.clone());
            self.session.pending_turn_events.clear();
            self.session.live_turn.clear_turn();
            self.append_event_immediate(SessionEvent::FailedTurn {
                partial_content,
                partial_thinking,
                error: rendered,
                diagnostics,
                timestamp: Self::now_ts(),
            });
            self.persist_messages();
        }
    }

    /// Assemble the `AssistantMessage` session event from `LiveTurnState` fields
    /// and insert it into `pending_turn_events`.
    ///
    /// Called just before flushing the turn buffer so that the final content,
    /// thinking, phase, and usage are captured directly from `live_turn` —
    /// not read back from committed display state.
    pub(crate) fn finalise_assistant_turn_event(&mut self) {
        let content = self.session.live_turn.assistant_content.clone();
        let thinking = self.session.live_turn.assistant_thinking.clone();
        let phase = self.session.live_turn.assistant_phase;

        // Don't record a completely empty assistant turn with no tools either.
        let has_tools = self
            .session
            .pending_turn_events
            .iter()
            .any(|e| matches!(e, SessionEvent::ToolCall { .. }));
        if content.is_empty() && thinking.is_none() && !has_tools {
            return;
        }

        let ev = SessionEvent::AssistantMessage {
            content,
            thinking,
            phase: if phase == AssistantPhase::Unknown {
                AssistantPhase::Final
            } else {
                phase
            },
            usage: self.latest_usage,
            timestamp: Self::now_ts(),
        };

        // Replace existing AssistantMessage in the buffer or prepend.
        if let Some(pos) = self
            .session
            .pending_turn_events
            .iter()
            .position(|e| matches!(e, SessionEvent::AssistantMessage { .. }))
        {
            self.session.pending_turn_events[pos] = ev;
        } else {
            self.session.pending_turn_events.insert(0, ev);
        }
    }

    /// Drain buffered app events from the channel, processing at most
    /// [`DRAIN_BATCH_LIMIT`] events before yielding back to the main loop
    /// so the renderer and throbber tick get CPU time even when the channel
    /// is flooded with tool-output chunks.
    const DRAIN_BATCH_LIMIT: usize = 64;

    pub fn drain_app_events(&mut self) {
        let mut remaining = Self::DRAIN_BATCH_LIMIT;
        loop {
            if remaining == 0 {
                break;
            }
            match self.runtime.try_recv_app_event() {
                Ok(AppEvent::Agent(ev)) => self.apply_agent_event(ev),
                Ok(other) => self.apply_app_event(other),
                Err(TryRecvError::Empty | TryRecvError::Disconnected) => break,
            }
            remaining -= 1;
        }
    }
}
