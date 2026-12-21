use std::sync::Arc;

use futures_util::StreamExt;
use tokio::sync::watch;

use crate::agent::compaction;
use crate::agent::events::{AgentEventSink, send_agent_event};
use crate::agent::loop_support::HookDispatchContext;
use crate::agent::types::{AgentEvent, CancelLevel};
use crate::hooks::{
    HookPoint, empty_payload, ipc_status_update_payload, ipc_tool_intent_payload, maybe_run_hook,
};
use crate::llm::{
    AssistantPhase, LlmEvent, LlmProvider, LlmRequestContext, Message, ToolDefinition, UsageStats,
};

// ── TurnOutcome ───────────────────────────────────────────────────────────────

/// Request metadata used for turn diagnostics and overflow handling.
pub(crate) struct TurnRequestMetadata<'a> {
    pub model: &'a str,
    pub overflow_retry_remaining: usize,
}

/// The result of one LLM streaming turn.
#[derive(Debug)]
pub(crate) enum TurnOutcome {
    /// The model produced a final answer with no tool calls.
    FinalAnswer {
        text: String,
        thinking: Option<String>,
        phase: AssistantPhase,
        usage: Option<UsageStats>,
    },
    /// The model produced tool calls that must be executed.
    ToolCalls {
        text: String,
        thinking: Option<String>,
        phase: AssistantPhase,
        usage: Option<UsageStats>,
        calls: Vec<(String, String, serde_json::Value)>,
    },
    /// The stream failed with a context-overflow error eligible for retry.
    ContextOverflow(crate::llm::ProviderError),
    /// The stream failed with a non-recoverable error, retaining safe request
    /// metadata and stream counts for the durable failed-attempt record.
    Error {
        error: crate::llm::ProviderError,
        diagnostics: Box<crate::session_event::TurnFailureDiagnostics>,
        partial_content: String,
        partial_thinking: Option<String>,
    },
    /// The model indicated a tool call was coming but no call arrived
    /// (e.g. truncated by max_tokens).
    ToolIntentWithNoCall,
    /// The provider stream was cancelled. Partial content has already been
    /// emitted to the event sink; incomplete tool calls must not be executed.
    Cancelled,
}

// ── stream_assistant_turn ─────────────────────────────────────────────────────

/// Drive one LLM streaming turn and return a typed [`TurnOutcome`].
///
/// Streams all events from the provider, accumulates text/thinking/tool-calls,
/// and returns the appropriate outcome variant. No session state is mutated.
pub(crate) async fn stream_assistant_turn(
    provider: Arc<dyn LlmProvider>,
    messages: Vec<Message>,
    tool_defs: Vec<ToolDefinition>,
    sink: &dyn AgentEventSink,
    request: TurnRequestMetadata<'_>,
    hook_ctx: HookDispatchContext<'_>,
    cancel_rx: &mut watch::Receiver<CancelLevel>,
) -> TurnOutcome {
    // Build a lookup from tool name → streaming_field for intent events.
    let streaming_fields: std::collections::HashMap<String, Option<String>> = tool_defs
        .iter()
        .map(|t| (t.name.clone(), t.streaming_field.clone()))
        .collect();

    if *cancel_rx.borrow() >= CancelLevel::HardAbort {
        return TurnOutcome::Cancelled;
    }

    let request_summary = serde_json::json!({
        "model": request.model,
        "messages": messages,
        "tools": tool_defs.iter().map(|tool| serde_json::json!({
            "name": tool.name,
            "description": tool.description,
            "parameters": tool.parameters,
            "streaming_field": tool.streaming_field,
        })).collect::<Vec<_>>(),
    });
    let request_payload = serde_json::to_vec(&request_summary).unwrap_or_default();
    let request_bytes = request_payload.len();
    let request_fingerprint = {
        use sha2::{Digest, Sha256};
        Sha256::digest(&request_payload)
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>()
    };
    let mut diagnostics = crate::session_event::TurnFailureDiagnostics {
        model: request.model.to_string(),
        request_fingerprint,
        request_bytes,
        ..Default::default()
    };

    let mut stream = provider.stream_chat_with_tools(
        messages,
        tool_defs,
        LlmRequestContext {
            prompt_cache_key: Some(hook_ctx.session_id.to_string()),
        },
    );

    let mut assistant_text = String::new();
    let mut assistant_thinking: Option<String> = None;
    let mut assistant_phase = AssistantPhase::Unknown;
    let mut pending_tool_calls: Vec<(String, String, serde_json::Value)> = Vec::new();
    let mut tool_intent_seen = false;
    let mut latest_usage = None;
    let mut first_thinking_token = true;
    let mut first_text_token = true;
    let mut cancel_open = true;

    loop {
        let next_event = tokio::select! {
            biased;
            changed = cancel_rx.changed(), if cancel_open => {
                match changed {
                    Ok(()) if *cancel_rx.borrow() >= CancelLevel::HardAbort => {
                        return TurnOutcome::Cancelled;
                    }
                    Ok(()) => continue,
                    Err(_) => {
                        cancel_open = false;
                        continue;
                    }
                }
            }
            event = stream.next() => event,
        };
        let Some(ev) = next_event else {
            break;
        };
        match ev {
            LlmEvent::Token { text, phase } => {
                if first_text_token {
                    first_text_token = false;
                    hook_ctx.hook_ipc.publish(
                        hook_ctx.session_id,
                        HookPoint::OnFirstTextToken,
                        None,
                        empty_payload(),
                    );
                    maybe_run_hook(
                        hook_ctx.hooks,
                        HookPoint::OnFirstTextToken,
                        hook_ctx.session_id,
                        None,
                        None,
                    )
                    .await;
                }
                diagnostics.text_delta_count += 1;
                diagnostics.text_bytes = diagnostics.text_bytes.saturating_add(text.len());
                send_agent_event(
                    sink,
                    AgentEvent::TextToken {
                        text: text.clone(),
                        phase,
                    },
                );
                assistant_text.push_str(&text);
                if phase != AssistantPhase::Unknown {
                    assistant_phase = phase;
                }
            }
            LlmEvent::ThinkingToken(t) => {
                if first_thinking_token {
                    first_thinking_token = false;
                    hook_ctx.hook_ipc.publish(
                        hook_ctx.session_id,
                        HookPoint::OnFirstThinkingToken,
                        None,
                        empty_payload(),
                    );
                    maybe_run_hook(
                        hook_ctx.hooks,
                        HookPoint::OnFirstThinkingToken,
                        hook_ctx.session_id,
                        None,
                        None,
                    )
                    .await;
                }
                diagnostics.thinking_delta_count += 1;
                diagnostics.thinking_bytes = diagnostics.thinking_bytes.saturating_add(t.len());
                send_agent_event(sink, AgentEvent::ThinkingToken(t.clone()));
                assistant_thinking
                    .get_or_insert_with(String::new)
                    .push_str(&t);
            }
            LlmEvent::Usage(usage) => {
                latest_usage = Some(usage);
                send_agent_event(sink, AgentEvent::Usage(usage));
            }
            LlmEvent::ToolCallStart { id, name } => {
                let streaming_field = streaming_fields.get(&name).and_then(|f| f.clone());
                send_agent_event(
                    sink,
                    AgentEvent::ToolCallIntent {
                        id,
                        name: name.clone(),
                        streaming_field,
                    },
                );
                assistant_phase = AssistantPhase::Provisional;
                tool_intent_seen = true;
                hook_ctx.hook_ipc.publish(
                    hook_ctx.session_id,
                    HookPoint::OnToolIntent,
                    Some(&name),
                    ipc_tool_intent_payload(&name),
                );
                crate::hooks::maybe_run_hook(
                    hook_ctx.hooks,
                    HookPoint::OnToolIntent,
                    hook_ctx.session_id,
                    Some(crate::hooks::tool_json(&name, &serde_json::Value::Null)),
                    Some(&name),
                )
                .await;
            }
            LlmEvent::ToolCallArgsDelta { id, partial_json } => {
                diagnostics.tool_delta_count += 1;
                send_agent_event(sink, AgentEvent::ToolCallArgsDelta { id, partial_json });
            }
            LlmEvent::ToolCall { id, name, args } => {
                pending_tool_calls.push((id, name, args));
            }
            LlmEvent::Done => break,
            LlmEvent::Error(e) => {
                if request.overflow_retry_remaining > 0 && compaction::is_context_overflow_error(&e)
                {
                    return TurnOutcome::ContextOverflow(e);
                }
                diagnostics.provider_source = e.source.clone();
                diagnostics.status_code = e.status_code;
                diagnostics.error_code = e.code.clone();
                diagnostics.request_id = e.request_id.clone();
                return TurnOutcome::Error {
                    error: e,
                    diagnostics: Box::new(diagnostics),
                    partial_content: assistant_text,
                    partial_thinking: assistant_thinking,
                };
            }
            LlmEvent::StatusUpdate(msg) => {
                send_agent_event(sink, AgentEvent::StatusUpdate(msg.clone()));
                hook_ctx.hook_ipc.publish(
                    hook_ctx.session_id,
                    HookPoint::OnStatusUpdate,
                    None,
                    ipc_status_update_payload(&msg),
                );
                maybe_run_hook(
                    hook_ctx.hooks,
                    HookPoint::OnStatusUpdate,
                    hook_ctx.session_id,
                    Some(serde_json::json!({"status": msg})),
                    None,
                )
                .await;
            }
        }
    }

    if tool_intent_seen && pending_tool_calls.is_empty() {
        return TurnOutcome::ToolIntentWithNoCall;
    }

    let final_phase = if pending_tool_calls.is_empty() {
        AssistantPhase::Final
    } else if assistant_phase == AssistantPhase::Unknown {
        AssistantPhase::Provisional
    } else {
        assistant_phase
    };

    if pending_tool_calls.is_empty() {
        TurnOutcome::FinalAnswer {
            text: assistant_text,
            thinking: assistant_thinking,
            phase: final_phase,
            usage: latest_usage,
        }
    } else {
        TurnOutcome::ToolCalls {
            text: assistant_text,
            thinking: assistant_thinking,
            phase: final_phase,
            usage: latest_usage,
            calls: pending_tool_calls,
        }
    }
}
