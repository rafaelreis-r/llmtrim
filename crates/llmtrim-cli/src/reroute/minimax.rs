//! MiniMax subscription reroute provider.
//!
//! Unlike Codex/Kimi/Grok, MiniMax speaks Anthropic natively: its Token Plan (coding
//! subscription) exposes an Anthropic-compatible endpoint at
//! `POST https://api.minimax.io/anthropic/v1/messages`. So this is a near-identity *passthrough*
//! rather than a translation: [`build_request_body`] keeps the intercepted Anthropic body almost
//! verbatim (retargeting the model, forcing streaming, clamping `max_tokens`, preserving
//! `thinking` and `cache_control`), and [`Reducer`] parses MiniMax's Anthropic-native SSE back
//! into the shared [`ReduceEvent`] stream — effectively the inverse of
//! [`crate::reroute::sse::AnthropicSseEncoder`]. Keeping the body Anthropic-shaped means prompt
//! caching survives the reroute, which the translating providers cannot preserve.
//!
//! Auth is a stored subscription key (`sk-cp-...`) sent as `Authorization: Bearer` — no OAuth.

use anyhow::Result;
use serde_json::Value;

use crate::reroute::sse::{ReduceEvent, SseLineParser, StopReason, Usage};

/// Global Anthropic-compatible host. (China's `api.minimaxi.com` is a deferred follow-up.)
pub const HOST: &str = "api.minimax.io";
/// Anthropic-compatible messages endpoint. The `/anthropic` prefix is part of the path.
pub const PATH: &str = "/anthropic/v1/messages";

/// Fallback `max_tokens` when the incoming body omits it. Anthropic requires the field and Claude
/// Code always sends it, so this is only a safety net. MiniMax accepts large values (a 500k probe
/// returned 200), so we never clamp a client's budget down — passthrough keeps the client's value.
const DEFAULT_MAX_TOKENS: i64 = 64_000;

/// Anthropic API version pinned on the rewritten request. The reroute layer strips the client's
/// `anthropic-*` headers, so the passthrough must re-assert one. Confirmed against a live call:
/// `2023-06-01` returns 200 with thinking blocks and prompt caching working, and no `anthropic-beta`
/// header is required.
pub(crate) const ANTHROPIC_VERSION: &str = "2023-06-01";

/// Headers to SET on the rewritten upstream request. `account_id` / `session_id` are unused:
/// MiniMax keys on the Bearer token and the body carries its own cache breakpoints.
pub fn request_headers(
    access_token: &str,
    _account_id: Option<&str>,
    _session_id: Option<&str>,
) -> Vec<(String, String)> {
    vec![
        ("content-type".to_string(), "application/json".to_string()),
        ("accept".to_string(), "application/json".to_string()),
        (
            "authorization".to_string(),
            format!("Bearer {access_token}"),
        ),
        (
            "anthropic-version".to_string(),
            ANTHROPIC_VERSION.to_string(),
        ),
        ("user-agent".to_string(), "llmtrim".to_string()),
    ]
}

/// Anthropic `/v1/messages` body -> MiniMax Anthropic-native request body (near-identity).
///
/// Retargets the model and forces `stream: true` (the reducer consumes SSE). Everything else —
/// `system`, `messages`, `tools`, `tool_choice`, `thinking`, `max_tokens`, and `cache_control`
/// breakpoints — is passed through untouched; MiniMax accepts the client's `max_tokens` as-is.
pub fn build_request_body(
    anthropic: &Value,
    model: &str,
    _session_id: Option<&str>,
) -> Result<Value> {
    let mut body = anthropic.clone();
    let obj = body
        .as_object_mut()
        .ok_or_else(|| anyhow::anyhow!("request body is not a JSON object"))?;

    obj.insert("model".to_string(), Value::String(model.to_string()));
    obj.insert("stream".to_string(), Value::Bool(true));
    // Passthrough: keep the client's max_tokens (MiniMax does not reject large values, so never
    // clamp down). Only fill a default when the field is absent.
    if !obj.contains_key("max_tokens") {
        obj.insert("max_tokens".to_string(), Value::from(DEFAULT_MAX_TOKENS));
    }

    Ok(body)
}

/// Which content block is currently open. Anthropic blocks do not interleave, so a single slot is
/// enough to map each `content_block_stop` back to the matching `*Stop` event.
#[derive(Clone, Copy, PartialEq, Eq)]
enum OpenBlock {
    None,
    Text,
    Thinking,
    Tool,
}

/// Stateful reducer: MiniMax Anthropic-native SSE -> shared [`ReduceEvent`] stream.
///
/// MiniMax's own `message_start` / `message_stop` framing and block indices are discarded; the
/// [`crate::reroute::sse::AnthropicSseEncoder`] re-derives all of that. We only surface ordered
/// `*Start`/`*Delta`/`*Stop` events plus a terminal `Finish` carrying merged usage.
pub struct Reducer {
    parser: SseLineParser,
    open: OpenBlock,
    pending_stop: Option<StopReason>,
    usage: Usage,
    terminal: bool,
}

impl Reducer {
    pub fn new(_model: &str) -> Self {
        Self {
            parser: SseLineParser::new(),
            open: OpenBlock::None,
            pending_stop: None,
            usage: Usage::default(),
            terminal: false,
        }
    }

    pub fn push(&mut self, chunk: &[u8]) -> Vec<ReduceEvent> {
        let mut events = Vec::new();
        for value in self.parser.push(chunk) {
            self.handle(&value, &mut events);
        }
        events
    }

    /// Flush any open block and emit a terminal `Finish` if the stream ended without a
    /// `message_stop` (truncation).
    pub fn finish(&mut self) -> Vec<ReduceEvent> {
        let mut events = Vec::new();
        if !self.terminal {
            self.emit_finish(&mut events);
        }
        events
    }

    fn handle(&mut self, value: &Value, events: &mut Vec<ReduceEvent>) {
        match value.get("type").and_then(Value::as_str).unwrap_or("") {
            "message_start" => {
                if let Some(u) = value.get("message").and_then(|m| m.get("usage")) {
                    self.merge_usage(u);
                }
            }
            "content_block_start" => self.on_block_start(value, events),
            "content_block_delta" => self.on_block_delta(value, events),
            "content_block_stop" => self.close_open(events),
            "message_delta" => {
                if let Some(reason) = value
                    .get("delta")
                    .and_then(|d| d.get("stop_reason"))
                    .and_then(Value::as_str)
                {
                    self.pending_stop = Some(map_stop_reason(reason));
                }
                if let Some(u) = value.get("usage") {
                    self.merge_usage(u);
                }
            }
            "message_stop" => self.emit_finish(events),
            "error" => {
                let err = value.get("error");
                let message = err
                    .and_then(|e| e.get("message"))
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .unwrap_or_else(|| {
                        err.map(|e| e.to_string())
                            .unwrap_or_else(|| "upstream error".to_string())
                    });
                events.push(ReduceEvent::Error { message });
                self.terminal = true;
            }
            // `ping` and any unknown frame carry nothing the encoder needs.
            _ => {}
        }
    }

    fn on_block_start(&mut self, value: &Value, events: &mut Vec<ReduceEvent>) {
        // Well-formed streams close the previous block first; guard defensively anyway.
        self.close_open(events);
        let block = value.get("content_block");
        match block.and_then(|b| b.get("type")).and_then(Value::as_str) {
            Some("text") => {
                events.push(ReduceEvent::TextStart);
                self.open = OpenBlock::Text;
            }
            Some("thinking") => {
                events.push(ReduceEvent::ThinkingStart);
                self.open = OpenBlock::Thinking;
            }
            Some("tool_use") => {
                let id = block
                    .and_then(|b| b.get("id"))
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let name = block
                    .and_then(|b| b.get("name"))
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                events.push(ReduceEvent::ToolStart {
                    id: id.to_string(),
                    name: name.to_string(),
                });
                self.open = OpenBlock::Tool;
            }
            // redacted_thinking / server-tool blocks carry no client-visible deltas here; ignore.
            _ => self.open = OpenBlock::None,
        }
    }

    fn on_block_delta(&mut self, value: &Value, events: &mut Vec<ReduceEvent>) {
        let Some(delta) = value.get("delta") else {
            return;
        };
        match delta.get("type").and_then(Value::as_str) {
            Some("text_delta") => {
                if let Some(t) = nonempty(delta.get("text")) {
                    events.push(ReduceEvent::TextDelta(t));
                }
            }
            Some("thinking_delta") => {
                if let Some(t) = nonempty(delta.get("thinking")) {
                    events.push(ReduceEvent::ThinkingDelta(t));
                }
            }
            Some("signature_delta") => {
                if let Some(s) = nonempty(delta.get("signature")) {
                    events.push(ReduceEvent::ThinkingSignatureDelta(s));
                }
            }
            Some("input_json_delta") => {
                if let Some(p) = nonempty(delta.get("partial_json")) {
                    events.push(ReduceEvent::ToolDelta(p));
                }
            }
            _ => {}
        }
    }

    fn close_open(&mut self, events: &mut Vec<ReduceEvent>) {
        match self.open {
            OpenBlock::Text => events.push(ReduceEvent::TextStop),
            OpenBlock::Thinking => events.push(ReduceEvent::ThinkingStop),
            OpenBlock::Tool => events.push(ReduceEvent::ToolStop),
            OpenBlock::None => {}
        }
        self.open = OpenBlock::None;
    }

    fn emit_finish(&mut self, events: &mut Vec<ReduceEvent>) {
        if self.terminal {
            return;
        }
        self.close_open(events);
        events.push(ReduceEvent::Finish {
            stop_reason: self.pending_stop.unwrap_or(StopReason::EndTurn),
            usage: self.usage,
            response_id: None,
            continuation_eligible: false,
        });
        self.terminal = true;
    }

    /// Merge an Anthropic `usage` object into the running total, taking the max of each field seen.
    /// Input + cache counts arrive on `message_start`; the true `output_tokens` on `message_delta`.
    /// Anthropic's `input_tokens` is already the fresh (non-cached) count, so no subtraction.
    fn merge_usage(&mut self, u: &Value) {
        if u.is_null() {
            return;
        }
        let get = |k: &str| u.get(k).and_then(Value::as_i64);
        if let Some(v) = get("input_tokens") {
            self.usage.input = self.usage.input.max(v);
        }
        if let Some(v) = get("output_tokens") {
            self.usage.output = self.usage.output.max(v);
        }
        if let Some(v) = get("cache_read_input_tokens") {
            self.usage.cache_read = self.usage.cache_read.max(v);
        }
        if let Some(v) = get("cache_creation_input_tokens") {
            self.usage.cache_write = self.usage.cache_write.max(v);
        }
    }
}

/// A non-empty string field, or `None`.
fn nonempty(v: Option<&Value>) -> Option<String> {
    v.and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// Anthropic `stop_reason` -> [`StopReason`]. `stop_sequence`, `pause_turn`, and null fold to
/// `end_turn` since the shared enum only models the three Claude Code cares about.
fn map_stop_reason(reason: &str) -> StopReason {
    match reason {
        "tool_use" => StopReason::ToolUse,
        "max_tokens" => StopReason::MaxTokens,
        _ => StopReason::EndTurn,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn body(v: Value) -> Value {
        build_request_body(&v, "MiniMax-M3", None).expect("build_request_body")
    }

    #[test]
    fn passthrough_retargets_model_forces_stream_and_keeps_max_tokens() {
        let out = body(json!({
            "model": "claude-opus-4-8",
            "max_tokens": 200000,
            "stream": false,
            "messages": [{"role": "user", "content": "hi"}],
        }));
        assert_eq!(out["model"], "MiniMax-M3");
        assert_eq!(out["stream"], true);
        // Client's max_tokens is preserved, never clamped down (MiniMax accepts large values).
        assert_eq!(out["max_tokens"], 200000);
        // messages pass through untouched
        assert_eq!(out["messages"][0]["content"], "hi");
    }

    #[test]
    fn passthrough_preserves_thinking_cache_control_and_tools() {
        let out = body(json!({
            "model": "claude-opus-4-8",
            "max_tokens": 1000,
            "thinking": {"type": "enabled", "budget_tokens": 2048},
            "system": [{"type": "text", "text": "sys", "cache_control": {"type": "ephemeral"}}],
            "tools": [{"name": "Read", "input_schema": {"type": "object"}}],
            "messages": [],
        }));
        // max_tokens is kept as-is.
        assert_eq!(out["max_tokens"], 1000);
        assert_eq!(out["thinking"]["type"], "enabled");
        assert_eq!(out["thinking"]["budget_tokens"], 2048);
        assert_eq!(out["system"][0]["cache_control"]["type"], "ephemeral");
        assert_eq!(out["tools"][0]["name"], "Read");
    }

    #[test]
    fn max_tokens_defaults_when_absent() {
        let out = body(json!({"messages": []}));
        assert_eq!(out["max_tokens"], DEFAULT_MAX_TOKENS);
    }

    #[test]
    fn headers_carry_bearer_and_anthropic_version() {
        let headers = request_headers("sk-cp-abc", None, None);
        let get = |k: &str| headers.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone());
        assert_eq!(get("authorization"), Some("Bearer sk-cp-abc".to_string()));
        assert_eq!(
            get("anthropic-version"),
            Some(ANTHROPIC_VERSION.to_string())
        );
        assert_eq!(get("content-type"), Some("application/json".to_string()));
    }

    // ---- Reducer ----

    fn frame(v: Value) -> Vec<u8> {
        // Anthropic SSE carries an `event:` line the parser ignores plus the `data:` JSON.
        format!(
            "event: {}\ndata: {}\n\n",
            v["type"].as_str().unwrap_or(""),
            v
        )
        .into_bytes()
    }

    #[test]
    fn text_turn_emits_start_delta_stop_and_finish_with_usage() {
        let mut r = Reducer::new("MiniMax-M3");
        let mut events = Vec::new();
        events.extend(r.push(&frame(json!({
            "type": "message_start",
            "message": {"usage": {"input_tokens": 70, "cache_read_input_tokens": 30}}
        }))));
        events.extend(r.push(&frame(json!({
            "type": "content_block_start", "index": 0,
            "content_block": {"type": "text", "text": ""}
        }))));
        events.extend(r.push(&frame(json!({
            "type": "content_block_delta", "index": 0,
            "delta": {"type": "text_delta", "text": "Hello"}
        }))));
        events.extend(r.push(&frame(json!({"type": "content_block_stop", "index": 0}))));
        events.extend(r.push(&frame(json!({
            "type": "message_delta",
            "delta": {"stop_reason": "end_turn"},
            "usage": {"output_tokens": 12}
        }))));
        events.extend(r.push(&frame(json!({"type": "message_stop"}))));

        assert_eq!(events[0], ReduceEvent::TextStart);
        assert_eq!(events[1], ReduceEvent::TextDelta("Hello".into()));
        assert_eq!(events[2], ReduceEvent::TextStop);
        assert_eq!(
            events.last().unwrap(),
            &ReduceEvent::Finish {
                stop_reason: StopReason::EndTurn,
                usage: Usage {
                    input: 70,
                    output: 12,
                    cache_read: 30,
                    cache_write: 0,
                },
                response_id: None,
                continuation_eligible: false,
            }
        );
        // No double finish.
        assert!(r.finish().is_empty());
    }

    #[test]
    fn thinking_with_signature_maps_to_thinking_and_signature_deltas() {
        let mut r = Reducer::new("m");
        let mut events = Vec::new();
        events.extend(r.push(&frame(json!({
            "type": "content_block_start", "index": 0,
            "content_block": {"type": "thinking", "thinking": ""}
        }))));
        events.extend(r.push(&frame(json!({
            "type": "content_block_delta", "index": 0,
            "delta": {"type": "thinking_delta", "thinking": "hmm"}
        }))));
        events.extend(r.push(&frame(json!({
            "type": "content_block_delta", "index": 0,
            "delta": {"type": "signature_delta", "signature": "sig=="}
        }))));
        events.extend(r.push(&frame(json!({"type": "content_block_stop", "index": 0}))));
        assert_eq!(events[0], ReduceEvent::ThinkingStart);
        assert_eq!(events[1], ReduceEvent::ThinkingDelta("hmm".into()));
        assert_eq!(
            events[2],
            ReduceEvent::ThinkingSignatureDelta("sig==".into())
        );
        assert_eq!(events[3], ReduceEvent::ThinkingStop);
    }

    #[test]
    fn tool_use_block_maps_to_tool_events_and_tool_use_stop_reason() {
        let mut r = Reducer::new("m");
        let mut events = Vec::new();
        events.extend(r.push(&frame(json!({
            "type": "content_block_start", "index": 0,
            "content_block": {"type": "tool_use", "id": "toolu_1", "name": "Read", "input": {}}
        }))));
        events.extend(r.push(&frame(json!({
            "type": "content_block_delta", "index": 0,
            "delta": {"type": "input_json_delta", "partial_json": "{\"path\":\"a.rs\"}"}
        }))));
        events.extend(r.push(&frame(json!({"type": "content_block_stop", "index": 0}))));
        events.extend(r.push(&frame(json!({
            "type": "message_delta",
            "delta": {"stop_reason": "tool_use"},
            "usage": {"output_tokens": 5}
        }))));
        events.extend(r.push(&frame(json!({"type": "message_stop"}))));
        assert_eq!(
            events[0],
            ReduceEvent::ToolStart {
                id: "toolu_1".into(),
                name: "Read".into()
            }
        );
        assert_eq!(
            events[1],
            ReduceEvent::ToolDelta("{\"path\":\"a.rs\"}".into())
        );
        assert_eq!(events[2], ReduceEvent::ToolStop);
        let finish = events.last().unwrap();
        assert!(matches!(
            finish,
            ReduceEvent::Finish {
                stop_reason: StopReason::ToolUse,
                ..
            }
        ));
    }

    #[test]
    fn error_frame_becomes_error_event() {
        let mut r = Reducer::new("m");
        let events = r.push(&frame(json!({
            "type": "error",
            "error": {"type": "overloaded_error", "message": "rate limited"}
        })));
        assert_eq!(
            events[0],
            ReduceEvent::Error {
                message: "rate limited".into()
            }
        );
        // Terminal: a later finish() emits nothing.
        assert!(r.finish().is_empty());
    }

    #[test]
    fn stop_sequence_folds_to_end_turn() {
        assert_eq!(map_stop_reason("stop_sequence"), StopReason::EndTurn);
        assert_eq!(map_stop_reason("pause_turn"), StopReason::EndTurn);
        assert_eq!(map_stop_reason("max_tokens"), StopReason::MaxTokens);
        assert_eq!(map_stop_reason("tool_use"), StopReason::ToolUse);
    }

    #[test]
    fn truncated_stream_finish_closes_block_and_emits_finish() {
        let mut r = Reducer::new("m");
        let mut events = Vec::new();
        events.extend(r.push(&frame(json!({
            "type": "content_block_start", "index": 0,
            "content_block": {"type": "text"}
        }))));
        events.extend(r.push(&frame(json!({
            "type": "content_block_delta", "index": 0,
            "delta": {"type": "text_delta", "text": "partial"}
        }))));
        events.extend(r.finish());
        assert!(events.contains(&ReduceEvent::TextStart));
        assert!(events.contains(&ReduceEvent::TextStop));
        assert_eq!(
            events.last().unwrap(),
            &ReduceEvent::Finish {
                stop_reason: StopReason::EndTurn,
                usage: Usage::default(),
                response_id: None,
                continuation_eligible: false,
            }
        );
    }
}
