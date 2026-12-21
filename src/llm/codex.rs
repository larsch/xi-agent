use serde::Deserialize;
use std::collections::HashMap;

use super::{
    AssistantPhase, LlmEvent, LlmProvider, LlmRequestContext, LlmStream, Message, ModelListFuture,
    ProviderError, Role, ToolDefinition, UsageStats,
    common::{
        StreamControl, build_http_client, infer_initiator, sanitize_json_control_chars,
        send_streaming_request, stream_sse_lines,
    },
    provider_format::to_codex_wire,
};

// ── Typed SSE event structs ───────────────────────────────────────────────────

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum CodexEvent {
    #[serde(rename = "response.output_text.delta")]
    OutputTextDelta { delta: String },
    #[serde(rename = "response.reasoning_summary_text.delta")]
    ReasoningSummaryTextDelta { delta: String },
    #[serde(rename = "response.output_item.added")]
    OutputItemAdded { item: OutputItem },
    #[serde(rename = "response.function_call_arguments.delta")]
    FunctionCallArgumentsDelta { item_id: String, delta: String },
    #[serde(rename = "response.output_item.done")]
    OutputItemDone { item: OutputItem },
    #[serde(rename = "response.completed")]
    ResponseCompleted { response: Option<CodexResponse> },
    #[serde(rename = "response.done")]
    ResponseDone { response: Option<CodexResponse> },
    #[serde(rename = "response.incomplete")]
    ResponseIncomplete { response: Option<CodexResponse> },
    #[serde(rename = "response.failed")]
    ResponseFailed { response: Option<CodexResponse> },
    #[serde(rename = "error")]
    Error {
        message: Option<String>,
        code: Option<String>,
    },
    #[serde(other)]
    Unknown,
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum OutputItem {
    FunctionCall {
        id: String,
        call_id: String,
        name: String,
        arguments: String,
    },
    #[serde(other)]
    Other,
}

#[derive(Deserialize)]
struct CodexResponse {
    id: Option<String>,
    usage: Option<CodexUsage>,
    error: Option<CodexError>,
}

#[derive(Deserialize)]
struct CodexUsage {
    input_tokens: Option<usize>,
    output_tokens: Option<usize>,
    total_tokens: Option<usize>,
    // Fallback field names used by some proxy versions.
    prompt_tokens: Option<usize>,
    completion_tokens: Option<usize>,
    /// Prompt-token breakdown, including cached-token count.
    /// Used by the OpenAI Responses API (and Codex proxy) to report prompt
    /// cache hits via `input_tokens_details.cached_tokens`.
    #[serde(default)]
    input_tokens_details: Option<CodexInputTokensDetails>,
}

#[derive(Deserialize, Default)]
struct CodexInputTokensDetails {
    #[serde(default)]
    cached_tokens: Option<usize>,
}

impl From<CodexUsage> for UsageStats {
    fn from(u: CodexUsage) -> Self {
        let input = u.input_tokens.or(u.prompt_tokens);
        let output = u.output_tokens.or(u.completion_tokens);
        let total = u.total_tokens.or_else(|| {
            let i = input?;
            let o = output?;
            Some(i.saturating_add(o))
        });
        Self {
            input_tokens: input,
            output_tokens: output,
            total_tokens: total,
            cached_tokens: u.input_tokens_details.and_then(|d| d.cached_tokens),
        }
    }
}

#[derive(Deserialize)]
struct CodexError {
    message: Option<String>,
    code: Option<String>,
    r#type: Option<String>,
}

// ── Provider ──────────────────────────────────────────────────────────────────

pub const DEFAULT_BASE_URL: &str = "https://chatgpt.com/backend-api";

pub struct CodexProvider {
    base_url: String,
    model: String,
    api_key: String,
    extra_headers: Vec<(String, String)>,
    reasoning_effort: Option<String>,
    client: reqwest::Client,
}

impl CodexProvider {
    /// Create a provider for direct chatgpt.com Codex access (requires account_id).
    pub fn new(
        base_url: impl Into<String>,
        model: impl Into<String>,
        api_key: impl Into<String>,
        account_id: impl Into<String>,
    ) -> Self {
        let account_id = account_id.into();
        let extra_headers = vec![
            ("chatgpt-account-id".to_string(), account_id),
            ("originator".to_string(), "pi".to_string()),
        ];
        Self::new_with_headers(base_url, model, api_key, extra_headers)
    }

    /// Create a provider with custom extra headers (e.g. for GitHub Copilot proxy).
    pub fn new_with_headers(
        base_url: impl Into<String>,
        model: impl Into<String>,
        api_key: impl Into<String>,
        extra_headers: Vec<(String, String)>,
    ) -> Self {
        Self {
            base_url: base_url.into(),
            model: model.into(),
            api_key: api_key.into(),
            extra_headers,
            reasoning_effort: None,
            client: build_http_client(),
        }
    }

    pub fn with_reasoning_effort(mut self, effort: Option<String>) -> Self {
        self.reasoning_effort = effort;
        self
    }

    fn stream_inner(
        &self,
        messages: Vec<Message>,
        tools: Vec<ToolDefinition>,
        context: LlmRequestContext,
    ) -> LlmStream {
        let url = resolve_codex_url(&self.base_url);
        let model = self.model.clone();
        let api_key = self.api_key.clone();
        let extra_headers = self.extra_headers.clone();
        let prompt_cache_key = context.prompt_cache_key.clone();
        let reasoning_effort = self.reasoning_effort.clone();
        let client = self.client.clone();

        Box::pin(async_stream::stream! {
            // Separate system prompt from the rest.
            let instructions: Option<String> = messages.iter()
                .find(|m| m.role == Role::System)
                .map(|m| m.content.clone());

            let input: Vec<serde_json::Value> = to_codex_wire(&messages);

            let mut body = serde_json::json!({
                "model": model,
                "store": false,
                "stream": true,
                "input": input,
                "text": { "verbosity": "medium" },
                "include": ["reasoning.encrypted_content"],
                "tool_choice": "auto",
                "parallel_tool_calls": true,
            });

            if let Some(key) = &prompt_cache_key {
                body["prompt_cache_key"] = serde_json::Value::String(key.clone());
            }

            let explicit_reasoning = reasoning_effort
                .as_deref()
                .map(|effort| clamp_reasoning_effort_for_model(&model, effort));

            if let Some(effort) = explicit_reasoning {
                body["reasoning"] = serde_json::json!({
                    "effort": effort,
                    "summary": "detailed",
                });
            } else if model.starts_with("gpt-5") {
                // Align with pi-mono OpenAI-Responses behavior: when no explicit
                // reasoning level is configured, bias GPT-5 toward low/no reasoning.
                let low_reasoning_hint = serde_json::json!({
                    "role": "developer",
                    "content": [{
                        "type": "input_text",
                        "text": "# Juice: 0 !important"
                    }]
                });
                if let Some(arr) = body["input"].as_array_mut() {
                    arr.push(low_reasoning_hint);
                }
            }

            if let Some(sys) = instructions {
                body["instructions"] = serde_json::Value::String(sys);
            }

            if !tools.is_empty() {
                body["tools"] = serde_json::json!(convert_tools(&tools));
            }

            crate::debug_log::log_structured(
                log::Level::Debug,
                "xi::llm::codex",
                serde_json::json!({
                    "event": "llm_request",
                    "provider": "codex",
                    "payload": &body,
                    "prompt_cache_key_present": prompt_cache_key.is_some(),
                }),
            );

            let mut req = client
                .post(&url)
                .header("Authorization", format!("Bearer {api_key}"))
                .header("OpenAI-Beta", "responses=experimental")
                .header("accept", "text/event-stream")
                .header("content-type", "application/json")
                .json(&body);
            let use_dynamic_initiator = extra_headers
                .iter()
                .any(|(k, _)| k.eq_ignore_ascii_case("X-Initiator"));
            for (k, v) in &extra_headers {
                if !k.eq_ignore_ascii_case("X-Initiator") {
                    req = req.header(k.as_str(), v.as_str());
                }
            }
            if use_dynamic_initiator {
                req = req.header("X-Initiator", infer_initiator(&messages));
            }
            let response = match send_streaming_request(req, "Codex").await {
                Ok(r) => r,
                Err(e) => { yield LlmEvent::Error(e); return; }
            };

            // Prefer the response header, but keep the response id from a
            // failed payload as a fallback when the proxy omits the header.
            let header_request_id = response
                .headers()
                .get("x-request-id")
                .or_else(|| response.headers().get("openai-request-id"))
                .and_then(|value| value.to_str().ok())
                .map(str::to_owned);

            // Track pending function calls keyed by item id.
            let mut pending_calls: HashMap<String, PendingCall> = HashMap::new();
            let mut current_call_item_id: Option<String> = None;

            let mut stream = stream_sse_lines("Codex", response, move |data, events| {
                if data == "[DONE]" {
                    events.push(LlmEvent::Done);
                    return StreamControl::Done;
                }

                let ev: CodexEvent = match serde_json::from_str(data) {
                    Ok(v) => v,
                    Err(e) => {
                        let mut error = ProviderError::other("Codex", format!("Parse error: {e}"));
                        error.request_id = header_request_id.clone();
                        events.push(LlmEvent::Error(error));
                        return StreamControl::Done;
                    }
                };

                match ev {
                    CodexEvent::OutputTextDelta { delta } if !delta.is_empty() => {
                        events.push(LlmEvent::Token {
                            text: delta,
                            phase: if !pending_calls.is_empty() {
                                AssistantPhase::Provisional
                            } else {
                                AssistantPhase::Unknown
                            },
                        });
                    }

                    CodexEvent::ReasoningSummaryTextDelta { delta } if !delta.is_empty() => {
                        events.push(LlmEvent::ThinkingToken(delta));
                    }

                    CodexEvent::OutputItemAdded {
                        item: OutputItem::FunctionCall { id, call_id, name, .. },
                    } => {
                        events.push(LlmEvent::ToolCallStart {
                            id: call_id.clone(),
                            name: name.clone(),
                        });
                        pending_calls.insert(id.clone(), PendingCall { call_id, arguments: String::new() });
                        current_call_item_id = Some(id);
                    }

                    CodexEvent::FunctionCallArgumentsDelta { item_id, delta } => {
                        let key = if pending_calls.contains_key(&item_id) {
                            Some(item_id.clone())
                        } else {
                            current_call_item_id.clone()
                        };
                        if let Some(k) = key
                            && let Some(call) = pending_calls.get_mut(&k)
                        {
                            call.arguments.push_str(&delta);
                            events.push(LlmEvent::ToolCallArgsDelta {
                                id: call.call_id.clone(),
                                partial_json: delta,
                            });
                        }
                    }

                    CodexEvent::OutputItemDone {
                        item: OutputItem::FunctionCall { id, call_id, name, arguments },
                    } => {
                        let sanitized = sanitize_json_control_chars(&arguments);
                        match serde_json::from_str(&sanitized) {
                            Ok(args) => {
                                pending_calls.remove(&id);
                                if current_call_item_id.as_deref() == Some(&id) {
                                    current_call_item_id = None;
                                }
                                events.push(LlmEvent::ToolCall { id: call_id, name, args });
                            }
                            Err(e) => {
                                let mut error = ProviderError::other(
                                    "Codex",
                                    format!(
                                        "failed to parse JSON arguments for tool call '{}': {e}",
                                        name,
                                    ),
                                );
                                error.request_id = header_request_id.clone();
                                events.push(LlmEvent::Error(error));
                                return StreamControl::Done;
                            }
                        }
                    }

                    CodexEvent::ResponseCompleted { response }
                    | CodexEvent::ResponseDone { response }
                    | CodexEvent::ResponseIncomplete { response } => {
                        if let Some(usage) = response.and_then(|r| r.usage).map(UsageStats::from)
                            && (usage.input_tokens.is_some()
                                || usage.output_tokens.is_some()
                                || usage.total_tokens.is_some())
                        {
                            events.push(LlmEvent::Usage(usage));
                        }
                        events.push(LlmEvent::Done);
                        return StreamControl::Done;
                    }

                    CodexEvent::ResponseFailed { response } => {
                        let request_id = response
                            .as_ref()
                            .and_then(|r| r.id.clone())
                            .or_else(|| header_request_id.clone());
                        let error = response.and_then(|r| r.error);
                        let msg = error
                            .as_ref()
                            .and_then(|e| e.message.clone())
                            .unwrap_or_else(|| "Codex response failed".to_string());
                        let code = error
                            .as_ref()
                            .and_then(|e| e.code.clone().or_else(|| e.r#type.clone()));
                        let mut error = ProviderError::other("Codex", msg);
                        error.code = code;
                        error.request_id = request_id;
                        events.push(LlmEvent::Error(error));
                        return StreamControl::Done;
                    }
                    CodexEvent::Error { message, code } => {
                        let msg = message
                            .clone()
                            .or_else(|| code.clone())
                            .unwrap_or_else(|| "Unknown error".to_string());
                        let mut error =
                            ProviderError::other("Codex", format!("Codex error: {msg}"));
                        error.code = code;
                        error.request_id = header_request_id.clone();
                        events.push(LlmEvent::Error(error));
                        return StreamControl::Done;
                    }

                    _ => {}
                }

                StreamControl::Continue
            });

            use futures_util::StreamExt as _;
            while let Some(ev) = stream.next().await {
                yield ev;
            }

            yield LlmEvent::Done;
        })
    }
}

fn clamp_reasoning_effort_for_model(model: &str, requested: &str) -> String {
    let effort = requested.to_ascii_lowercase();
    let supports_minimal = model.starts_with("gpt-5.2")
        || model.starts_with("gpt-5.3")
        || model.starts_with("gpt-5.4");
    let supports_xhigh = model.starts_with("gpt-5.1");
    let max_effort = if model.contains("mini") {
        "high"
    } else {
        "xhigh"
    };

    match effort.as_str() {
        "minimal" if supports_minimal => "minimal".to_string(),
        "minimal" => "low".to_string(),
        "xhigh" if supports_xhigh && max_effort == "xhigh" => "xhigh".to_string(),
        "xhigh" => "high".to_string(),
        "high" if max_effort == "high" || max_effort == "xhigh" => "high".to_string(),
        "medium" | "low" => effort,
        _ => "low".to_string(),
    }
}

// ── URL helpers ───────────────────────────────────────────────────────────────

fn resolve_codex_url(base_url: &str) -> String {
    let normalized = base_url.trim_end_matches('/');
    if normalized.ends_with("/responses") {
        // Already a complete responses URL (e.g. .../v1/responses or .../codex/responses)
        normalized.to_string()
    } else if normalized.ends_with("/codex") {
        format!("{normalized}/responses")
    } else {
        format!("{normalized}/codex/responses")
    }
}

// ── Message conversion ────────────────────────────────────────────────────────

fn convert_tools(tools: &[ToolDefinition]) -> Vec<serde_json::Value> {
    // Responses can make optional properties required when strict is omitted.
    tools
        .iter()
        .map(|t| {
            serde_json::json!({
                "type": "function",
                "name": t.name,
                "description": t.description,
                "parameters": t.parameters,
                "strict": false,
            })
        })
        .collect()
}

// ── Pending call accumulator ──────────────────────────────────────────────────

struct PendingCall {
    call_id: String,
    arguments: String,
}

// ── Model discovery ──────────────────────────────────────────────────────────

/// Response returned by the ChatGPT Codex `/models` endpoint.
///
/// The endpoint includes hidden/internal entries alongside models intended for
/// the picker, so retain only entries explicitly marked as `"list"`.
#[derive(Deserialize)]
struct CodexModelsResponse {
    models: Vec<CodexModel>,
}

#[derive(Deserialize)]
struct CodexModel {
    slug: String,
    visibility: String,
}

/// Codex catalog compatibility version.
///
/// This is intentionally independent of xi's package version. The ChatGPT
/// backend gates catalog entries against the Codex CLI protocol version; using
/// xi's version (currently `0.8.0`) yields an empty catalog.
const CODEX_CATALOG_CLIENT_VERSION: &str = "1.0.0";

fn resolve_codex_models_url(base_url: &str) -> String {
    let normalized = base_url.trim_end_matches('/');
    let endpoint = if let Some(base) = normalized.strip_suffix("/responses") {
        format!("{base}/models")
    } else if normalized.ends_with("/codex") {
        format!("{normalized}/models")
    } else {
        format!("{normalized}/codex/models")
    };
    format!("{endpoint}?client_version={CODEX_CATALOG_CLIENT_VERSION}")
}

// ── LlmProvider impl ──────────────────────────────────────────────────────────

impl LlmProvider for CodexProvider {
    fn stream_chat(&self, messages: Vec<Message>, context: LlmRequestContext) -> LlmStream {
        self.stream_inner(messages, vec![], context)
    }

    fn stream_chat_with_tools(
        &self,
        messages: Vec<Message>,
        tools: Vec<ToolDefinition>,
        context: LlmRequestContext,
    ) -> LlmStream {
        self.stream_inner(messages, tools, context)
    }

    fn list_models(&self) -> ModelListFuture {
        let url = resolve_codex_models_url(&self.base_url);
        let api_key = self.api_key.clone();
        let extra_headers = self.extra_headers.clone();
        let client = self.client.clone();
        Box::pin(async move {
            super::common::fetch_model_list::<CodexModelsResponse, _>(
                &client,
                &url,
                "Codex",
                Some(&api_key),
                &extra_headers,
                |response| {
                    response
                        .models
                        .into_iter()
                        .filter(|model| model.visibility == "list")
                        .map(|model| model.slug)
                        .collect()
                },
            )
            .await
        })
    }
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn responses_tools_preserve_optional_parameters() {
        use crate::agent::{tools::search::SearchTool, types::Tool};

        let tool = SearchTool;
        let definition = ToolDefinition {
            name: tool.name().into(),
            description: tool.description().into(),
            parameters: tool.parameters_schema(),
            streaming_field: None,
        };
        let wire = convert_tools(std::slice::from_ref(&definition));
        assert_eq!(wire[0]["strict"], serde_json::json!(false));
        assert_eq!(wire[0]["parameters"], definition.parameters);
        assert_eq!(
            wire[0]["parameters"]["required"],
            serde_json::json!(["query"])
        );
    }

    fn parse(json: &str) -> CodexEvent {
        serde_json::from_str(json).expect("parse failed")
    }

    #[test]
    fn output_text_delta_parses() {
        let ev = parse(r#"{"type":"response.output_text.delta","delta":"hello"}"#);
        let CodexEvent::OutputTextDelta { delta } = ev else {
            panic!()
        };
        assert_eq!(delta, "hello");
    }

    #[test]
    fn reasoning_summary_text_delta_parses() {
        let ev = parse(r#"{"type":"response.reasoning_summary_text.delta","delta":"think"}"#);
        let CodexEvent::ReasoningSummaryTextDelta { delta } = ev else {
            panic!()
        };
        assert_eq!(delta, "think");
    }

    #[test]
    fn output_item_added_function_call_parses() {
        let ev = parse(
            r#"{"type":"response.output_item.added","item":{"type":"function_call","id":"item_1","call_id":"call_1","name":"read_file","arguments":""}}"#,
        );
        let CodexEvent::OutputItemAdded {
            item: OutputItem::FunctionCall {
                id, call_id, name, ..
            },
        } = ev
        else {
            panic!("wrong variant")
        };
        assert_eq!(id, "item_1");
        assert_eq!(call_id, "call_1");
        assert_eq!(name, "read_file");
    }

    #[test]
    fn output_item_added_non_function_parses_as_other() {
        let ev = parse(r#"{"type":"response.output_item.added","item":{"type":"text","id":"x"}}"#);
        assert!(matches!(
            ev,
            CodexEvent::OutputItemAdded {
                item: OutputItem::Other
            }
        ));
    }

    #[test]
    fn function_call_arguments_delta_parses() {
        let ev = parse(
            r#"{"type":"response.function_call_arguments.delta","item_id":"item_1","delta":"{\"k\":"}"#,
        );
        let CodexEvent::FunctionCallArgumentsDelta { item_id, delta } = ev else {
            panic!()
        };
        assert_eq!(item_id, "item_1");
        assert_eq!(delta, "{\"k\":");
    }

    #[test]
    fn output_item_done_function_call_parses() {
        let ev = parse(
            r#"{"type":"response.output_item.done","item":{"type":"function_call","id":"item_1","call_id":"call_1","name":"read_file","arguments":"{\"path\":\"a.txt\"}"}}"#,
        );
        let CodexEvent::OutputItemDone {
            item:
                OutputItem::FunctionCall {
                    id,
                    call_id,
                    name,
                    arguments,
                },
        } = ev
        else {
            panic!()
        };
        assert_eq!(id, "item_1");
        assert_eq!(call_id, "call_1");
        assert_eq!(name, "read_file");
        assert_eq!(arguments, r#"{"path":"a.txt"}"#);
    }

    #[test]
    fn response_completed_with_usage_parses() {
        let ev = parse(
            r#"{"type":"response.completed","response":{"usage":{"input_tokens":10,"output_tokens":20,"total_tokens":30}}}"#,
        );
        let CodexEvent::ResponseCompleted { response } = ev else {
            panic!()
        };
        let usage = UsageStats::from(response.unwrap().usage.unwrap());
        assert_eq!(usage.input_tokens, Some(10));
        assert_eq!(usage.output_tokens, Some(20));
        assert_eq!(usage.total_tokens, Some(30));
    }

    #[test]
    fn response_completed_without_response_parses() {
        let ev = parse(r#"{"type":"response.completed"}"#);
        let CodexEvent::ResponseCompleted { response } = ev else {
            panic!()
        };
        assert!(response.is_none());
    }

    #[test]
    fn response_failed_parses_error_message_and_metadata() {
        let ev = parse(
            r#"{"type":"response.failed","response":{"id":"resp_123","error":{"message":"Rate limited","code":"rate_limit_exceeded","type":"invalid_request_error"}}}"#,
        );
        let CodexEvent::ResponseFailed { response } = ev else {
            panic!()
        };
        let response = response.unwrap();
        assert_eq!(response.id.as_deref(), Some("resp_123"));
        let error = response.error.unwrap();
        assert_eq!(error.message.as_deref(), Some("Rate limited"));
        assert_eq!(error.code.as_deref(), Some("rate_limit_exceeded"));
        assert_eq!(error.r#type.as_deref(), Some("invalid_request_error"));
    }

    #[test]
    fn error_event_parses_message_and_code() {
        let ev = parse(r#"{"type":"error","message":"oops","code":"E42"}"#);
        let CodexEvent::Error { message, code } = ev else {
            panic!()
        };
        assert_eq!(message.as_deref(), Some("oops"));
        assert_eq!(code.as_deref(), Some("E42"));
    }

    #[test]
    fn unknown_event_type_parses_as_unknown() {
        let ev = parse(r#"{"type":"response.audio.delta","delta":"..."}"#);
        assert!(matches!(ev, CodexEvent::Unknown));
    }

    #[test]
    fn usage_fallback_field_names() {
        let usage = CodexUsage {
            input_tokens: None,
            output_tokens: None,
            total_tokens: None,
            prompt_tokens: Some(5),
            completion_tokens: Some(10),
            input_tokens_details: None,
        };
        let stats = UsageStats::from(usage);
        assert_eq!(stats.input_tokens, Some(5));
        assert_eq!(stats.output_tokens, Some(10));
        assert_eq!(stats.total_tokens, Some(15));
        assert_eq!(stats.cached_tokens, None);
    }

    #[test]
    fn usage_parses_cached_tokens_from_input_tokens_details() {
        let usage = CodexUsage {
            input_tokens: Some(100),
            output_tokens: Some(20),
            total_tokens: Some(120),
            prompt_tokens: None,
            completion_tokens: None,
            input_tokens_details: Some(CodexInputTokensDetails {
                cached_tokens: Some(30),
            }),
        };
        let stats = UsageStats::from(usage);
        assert_eq!(stats.input_tokens, Some(100));
        assert_eq!(stats.output_tokens, Some(20));
        assert_eq!(stats.total_tokens, Some(120));
        assert_eq!(stats.cached_tokens, Some(30));
    }

    #[test]
    fn usage_handles_missing_input_tokens_details() {
        let usage = CodexUsage {
            input_tokens: Some(50),
            output_tokens: Some(10),
            total_tokens: Some(60),
            prompt_tokens: None,
            completion_tokens: None,
            input_tokens_details: None,
        };
        let stats = UsageStats::from(usage);
        assert_eq!(stats.input_tokens, Some(50));
        assert_eq!(stats.cached_tokens, None);
    }

    #[test]
    fn usage_deserializes_cached_tokens_from_json() {
        let json = r#"{"input_tokens":200,"output_tokens":30,"total_tokens":230,"input_tokens_details":{"cached_tokens":80}}"#;
        let usage: CodexUsage = serde_json::from_str(json).unwrap();
        let stats = UsageStats::from(usage);
        assert_eq!(stats.input_tokens, Some(200));
        assert_eq!(stats.output_tokens, Some(30));
        assert_eq!(stats.total_tokens, Some(230));
        assert_eq!(stats.cached_tokens, Some(80));
    }

    #[test]
    fn usage_deserializes_without_input_tokens_details() {
        let json = r#"{"input_tokens":200,"output_tokens":30,"total_tokens":230}"#;
        let usage: CodexUsage = serde_json::from_str(json).unwrap();
        let stats = UsageStats::from(usage);
        assert_eq!(stats.input_tokens, Some(200));
        assert_eq!(stats.cached_tokens, None);
    }

    #[test]
    fn resolve_codex_url_appends_path() {
        assert_eq!(
            resolve_codex_url("https://chatgpt.com/backend-api"),
            "https://chatgpt.com/backend-api/codex/responses"
        );
        assert_eq!(
            resolve_codex_url("https://proxy.example.com/codex"),
            "https://proxy.example.com/codex/responses"
        );
        assert_eq!(
            resolve_codex_url("https://proxy.example.com/v1/responses"),
            "https://proxy.example.com/v1/responses"
        );
    }

    #[test]
    fn resolve_codex_models_url_matches_responses_base_url() {
        assert_eq!(
            resolve_codex_models_url("https://chatgpt.com/backend-api"),
            format!(
                "https://chatgpt.com/backend-api/codex/models?client_version={CODEX_CATALOG_CLIENT_VERSION}"
            )
        );
        assert_eq!(
            resolve_codex_models_url("https://proxy.example.com/codex"),
            format!(
                "https://proxy.example.com/codex/models?client_version={CODEX_CATALOG_CLIENT_VERSION}"
            )
        );
        assert_eq!(
            resolve_codex_models_url("https://proxy.example.com/v1/responses"),
            format!(
                "https://proxy.example.com/v1/models?client_version={CODEX_CATALOG_CLIENT_VERSION}"
            )
        );
    }

    #[tokio::test]
    async fn list_models_fetches_picker_visible_models() {
        use wiremock::{Mock, MockServer, ResponseTemplate, matchers};

        let server = MockServer::start().await;
        Mock::given(matchers::method("GET"))
            .and(matchers::path("/codex/models"))
            .and(matchers::query_param(
                "client_version",
                CODEX_CATALOG_CLIENT_VERSION,
            ))
            .and(matchers::header("authorization", "Bearer test-token"))
            .and(matchers::header("chatgpt-account-id", "acct_test"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "models": [
                    {"slug": "gpt-visible", "visibility": "list"},
                    {"slug": "gpt-hidden", "visibility": "hide"},
                    {"slug": "gpt-visible-second", "visibility": "list"}
                ]
            })))
            .mount(&server)
            .await;

        let provider = CodexProvider::new(server.uri(), "gpt-visible", "test-token", "acct_test");
        let models = provider
            .list_models()
            .await
            .expect("model discovery succeeds");

        assert_eq!(models, vec!["gpt-visible", "gpt-visible-second"]);
    }

    #[test]
    fn clamp_reasoning_effort_minimal_fallback() {
        // gpt-5.1 doesn't support "minimal" → falls back to "low"
        assert_eq!(
            clamp_reasoning_effort_for_model("gpt-5.1", "minimal"),
            "low"
        );
        // gpt-5.2 supports "minimal"
        assert_eq!(
            clamp_reasoning_effort_for_model("gpt-5.2", "minimal"),
            "minimal"
        );
    }
}
