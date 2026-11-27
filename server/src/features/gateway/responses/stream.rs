//! Internal chat SSE → Responses SSE events.
//!
//! The upstream speaks chat chunks (`choices[0].delta`); the Responses API
//! publishes a typed event stream where every item announces itself, streams
//! its deltas, and closes. This translator accumulates the per-delta pieces
//! back into items so each of those boundaries can be emitted exactly once, and
//! closes with a single terminal `response.completed` carrying the same body the
//! buffered route would have returned.

use std::collections::BTreeMap;

use axum::body::Bytes;
use serde::Deserialize;
use serde_json::Value;

use crate::features::gateway::translation::generate_id;
use crate::protocol::usage::UsageBreakdown;

use super::response::{message_item, now_seconds, reasoning_item, response_body};
use super::types::ResponsesRequest;

/// A chat chunk's tool-call delta, accumulated across chunks: the upstream
/// sends the id and name once and the arguments a fragment at a time.
#[derive(Debug, Default, Deserialize)]
struct ToolCallDelta {
    #[serde(default)]
    index: u64,
    #[serde(default)]
    id: String,
    #[serde(default)]
    function: ToolCallFunctionDelta,
}

#[derive(Debug, Default, Deserialize)]
struct ToolCallFunctionDelta {
    #[serde(default)]
    name: String,
    #[serde(default)]
    arguments: String,
}

struct OpenText {
    id: String,
    index: usize,
    buffer: String,
}

struct OpenReasoning {
    id: String,
    index: usize,
    buffer: String,
}

pub struct ResponsesStreamTranslator {
    request: ResponsesRequest,
    response_id: String,
    created_at: i64,
    sequence: u64,
    started: bool,
    next_index: usize,
    text: Option<OpenText>,
    reasoning: Option<OpenReasoning>,
    tool_calls: BTreeMap<u64, (String, String, String)>,
    output: Vec<Value>,
    usage: UsageBreakdown,
    finish_reason: Option<String>,
    finished: bool,
}

impl ResponsesStreamTranslator {
    pub fn new(request: ResponsesRequest) -> Self {
        Self {
            request,
            response_id: generate_id("resp"),
            created_at: now_seconds(),
            sequence: 0,
            started: false,
            next_index: 0,
            text: None,
            reasoning: None,
            tool_calls: BTreeMap::new(),
            output: Vec::new(),
            usage: UsageBreakdown::default(),
            finish_reason: None,
            finished: false,
        }
    }

    fn event(&mut self, event_name: &str, mut data: Value) -> Bytes {
        if let Some(object) = data.as_object_mut() {
            object.insert("type".to_owned(), Value::String(event_name.to_owned()));
            object.insert("sequence_number".to_owned(), Value::from(self.sequence));
        }
        self.sequence += 1;

        let payload = serde_json::to_string(&data).unwrap_or_default();
        Bytes::from(format!("event: {event_name}\ndata: {payload}\n\n"))
    }

    pub fn feed_chunk(&mut self, chunk: &Value) -> Vec<Bytes> {
        let mut events = Vec::new();

        if let Some(usage) = chunk.get("usage").filter(|usage| usage.is_object()) {
            self.usage = UsageBreakdown::from_value(usage);
        }

        if !self.started && !self.finished {
            self.started = true;
            events.push(self.created_event());
            let skeleton = self.skeleton("in_progress");
            events.push(self.event(
                "response.in_progress",
                serde_json::json!({ "response": skeleton }),
            ));
        }

        let choice = chunk.get("choices").and_then(|choices| choices.get(0));
        let Some(choice) = choice else {
            return events;
        };

        if let Some(finish_reason) = choice.get("finish_reason").and_then(Value::as_str) {
            self.finish_reason = Some(finish_reason.to_owned());
        }

        let Some(delta) = choice.get("delta") else {
            return events;
        };

        if let Some(reasoning) = delta_text(delta, &["reasoning_content", "reasoning", "thought"]) {
            events.extend(self.push_reasoning(&reasoning));
        }
        if let Some(text) = delta_text(delta, &["content"]) {
            events.extend(self.push_text(&text));
        }
        if let Some(tool_calls) = delta.get("tool_calls").and_then(Value::as_array) {
            for call in tool_calls {
                if let Ok(call) = serde_json::from_value::<ToolCallDelta>(call.clone()) {
                    let entry = self.tool_calls.entry(call.index).or_default();
                    if !call.id.is_empty() {
                        entry.0 = call.id;
                    }
                    if !call.function.name.is_empty() {
                        entry.1.push_str(&call.function.name);
                    }
                    entry.2.push_str(&call.function.arguments);
                }
            }
        }

        events
    }

    fn created_event(&mut self) -> Bytes {
        let skeleton = self.skeleton("in_progress");
        self.event(
            "response.created",
            serde_json::json!({ "response": skeleton }),
        )
    }

    /// The response object as it stands right now: the items completed so far,
    /// plus a placeholder state. `response.completed` replaces it with the full
    /// body built by the buffered renderer.
    fn skeleton(&self, status: &str) -> Value {
        response_body(
            &self.request,
            &self.response_id,
            self.created_at,
            status,
            self.output.clone(),
            &self.usage,
        )
    }

    fn push_reasoning(&mut self, delta: &str) -> Vec<Bytes> {
        let mut events = Vec::new();

        if self.reasoning.is_none() {
            // A reasoning block always precedes the answer, so any text still
            // open belongs to a previous turn and has to close first.
            events.extend(self.close_text());

            let id = generate_id("rs");
            let index = self.next_index;
            self.next_index += 1;
            self.reasoning = Some(OpenReasoning {
                id: id.clone(),
                index,
                buffer: String::new(),
            });
            events.push(self.event(
                "response.output_item.added",
                serde_json::json!({
                    "output_index": index,
                    "item": { "type": "reasoning", "id": id, "summary": [] }
                }),
            ));
            events.push(self.event(
                "response.reasoning_summary_part.added",
                serde_json::json!({
                    "item_id": id,
                    "output_index": index,
                    "summary_index": 0,
                    "part": { "type": "summary_text", "text": "" }
                }),
            ));
        }

        if let Some(open) = self.reasoning.as_mut() {
            open.buffer.push_str(delta);
            let (id, index) = (open.id.clone(), open.index);
            events.push(self.event(
                "response.reasoning_summary_text.delta",
                serde_json::json!({
                    "item_id": id,
                    "output_index": index,
                    "summary_index": 0,
                    "delta": delta
                }),
            ));
        }

        events
    }

    fn push_text(&mut self, delta: &str) -> Vec<Bytes> {
        let mut events = Vec::new();

        if self.text.is_none() {
            events.extend(self.close_reasoning());

            let id = generate_id("msg");
            let index = self.next_index;
            self.next_index += 1;
            self.text = Some(OpenText {
                id: id.clone(),
                index,
                buffer: String::new(),
            });
            events.push(self.event(
                "response.output_item.added",
                serde_json::json!({
                    "output_index": index,
                    "item": message_item(&id, "", "in_progress")
                }),
            ));
            events.push(self.event(
                "response.content_part.added",
                serde_json::json!({
                    "item_id": id,
                    "output_index": index,
                    "content_index": 0,
                    "part": { "type": "output_text", "text": "", "annotations": [] }
                }),
            ));
        }

        if let Some(open) = self.text.as_mut() {
            open.buffer.push_str(delta);
            let (id, index) = (open.id.clone(), open.index);
            events.push(self.event(
                "response.output_text.delta",
                serde_json::json!({
                    "item_id": id,
                    "output_index": index,
                    "content_index": 0,
                    "delta": delta
                }),
            ));
        }

        events
    }

    fn close_reasoning(&mut self) -> Vec<Bytes> {
        let Some(open) = self.reasoning.take() else {
            return Vec::new();
        };
        let OpenReasoning { id, index, buffer } = open;
        let mut events = vec![
            self.event(
                "response.reasoning_summary_text.done",
                serde_json::json!({
                    "item_id": id,
                    "output_index": index,
                    "summary_index": 0,
                    "text": buffer
                }),
            ),
            self.event(
                "response.reasoning_summary_part.done",
                serde_json::json!({
                    "item_id": id,
                    "output_index": index,
                    "summary_index": 0,
                    "part": { "type": "summary_text", "text": buffer }
                }),
            ),
        ];
        let item = reasoning_item(&id, &buffer);
        self.output.push(item.clone());
        events.push(self.event(
            "response.output_item.done",
            serde_json::json!({ "output_index": index, "item": item }),
        ));
        events
    }

    fn close_text(&mut self) -> Vec<Bytes> {
        let Some(open) = self.text.take() else {
            return Vec::new();
        };
        let OpenText { id, index, buffer } = open;
        let mut events = vec![
            self.event(
                "response.output_text.done",
                serde_json::json!({
                    "item_id": id,
                    "output_index": index,
                    "content_index": 0,
                    "text": buffer
                }),
            ),
            self.event(
                "response.content_part.done",
                serde_json::json!({
                    "item_id": id,
                    "output_index": index,
                    "content_index": 0,
                    "part": { "type": "output_text", "text": buffer, "annotations": [] }
                }),
            ),
        ];
        let item = message_item(&id, &buffer, "completed");
        self.output.push(item.clone());
        events.push(self.event(
            "response.output_item.done",
            serde_json::json!({ "output_index": index, "item": item }),
        ));
        events
    }

    /// Emits the accumulated tool calls. They are published only once upstream
    /// has finished the turn: the chat delta form interleaves fragments by
    /// index, so a `function_call` item is only truthful after the last one.
    fn flush_tool_calls(&mut self) -> Vec<Bytes> {
        let mut events = Vec::new();
        for (_, (call_id, name, arguments)) in std::mem::take(&mut self.tool_calls) {
            let id = generate_id("fc");
            let index = self.next_index;
            self.next_index += 1;
            let arguments = if arguments.is_empty() {
                "{}".to_owned()
            } else {
                arguments
            };

            events.push(self.event(
                "response.output_item.added",
                serde_json::json!({
                    "output_index": index,
                    "item": {
                        "type": "function_call",
                        "id": id,
                        "call_id": call_id,
                        "name": name,
                        "arguments": "",
                        "status": "in_progress"
                    }
                }),
            ));
            events.push(self.event(
                "response.function_call_arguments.delta",
                serde_json::json!({
                    "item_id": id,
                    "output_index": index,
                    "delta": arguments
                }),
            ));
            events.push(self.event(
                "response.function_call_arguments.done",
                serde_json::json!({
                    "item_id": id,
                    "output_index": index,
                    "arguments": arguments
                }),
            ));

            let item = serde_json::json!({
                "type": "function_call",
                "id": id,
                "call_id": call_id,
                "name": name,
                "arguments": arguments,
                "status": "completed"
            });
            self.output.push(item.clone());
            events.push(self.event(
                "response.output_item.done",
                serde_json::json!({ "output_index": index, "item": item }),
            ));
        }
        events
    }

    /// Closes every open item and emits the terminal event. Idempotent: a second
    /// call yields nothing, so a handler that both drains the stream and calls
    /// this on the failure path cannot emit two terminals.
    pub fn finish(&mut self) -> Vec<Bytes> {
        if self.finished {
            return Vec::new();
        }
        self.finished = true;

        let mut events = Vec::new();
        if !self.started {
            self.started = true;
            events.push(self.created_event());
        }
        events.extend(self.close_reasoning());
        events.extend(self.close_text());
        events.extend(self.flush_tool_calls());

        let status = if self.finish_reason.as_deref() == Some("length") {
            "incomplete"
        } else {
            "completed"
        };
        let body = response_body(
            &self.request,
            &self.response_id,
            self.created_at,
            status,
            std::mem::take(&mut self.output),
            &self.usage,
        );

        let event_name = if status == "incomplete" {
            "response.incomplete"
        } else {
            "response.completed"
        };
        events.push(self.event(event_name, serde_json::json!({ "response": body })));
        events
    }
}

/// Reads the first non-empty text delta under one of the provider spellings.
fn delta_text(delta: &Value, keys: &[&str]) -> Option<String> {
    keys.iter().find_map(|key| {
        delta
            .get(*key)
            .and_then(Value::as_str)
            .filter(|text| !text.is_empty())
            .map(str::to_owned)
    })
}
