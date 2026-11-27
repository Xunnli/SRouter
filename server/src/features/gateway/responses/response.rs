//! Internal chat response → Responses response object.
//!
//! The chat body arrives already normalized by the interception layer (usage
//! folded and settled), so this is a pure rewrite: one `choices[0].message`
//! becomes a list of output items, and `usage` is re-spelled with the
//! `*_tokens` names the Responses API publishes.

use serde_json::Value;

use crate::clock;
use crate::features::gateway::translation::generate_id;
use crate::protocol::usage::UsageBreakdown;

use super::types::ResponsesRequest;

/// Turns a chat completion body into a Responses object. `request` supplies the
/// echo fields (`instructions`, `temperature`, …) that the protocol expects to
/// see reflected back; anything it left unset is reported as `null`.
pub fn chat_to_responses_response(
    chat: &Value,
    request: &ResponsesRequest,
    response_id: &str,
    created_at: i64,
) -> Value {
    let choice = chat.get("choices").and_then(|choices| choices.get(0));
    let message = choice.and_then(|choice| choice.get("message"));
    let finish_reason = choice
        .and_then(|choice| choice.get("finish_reason"))
        .and_then(Value::as_str);

    let mut output: Vec<Value> = Vec::new();

    if let Some(reasoning) = message
        .and_then(|message| {
            message
                .get("reasoning_content")
                .or_else(|| message.get("reasoning"))
                .or_else(|| message.get("thought"))
        })
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
    {
        output.push(reasoning_item(&generate_id("rs"), reasoning));
    }

    if let Some(content) = message.and_then(|message| message.get("content")) {
        let text = content
            .as_str()
            .map(str::to_owned)
            .unwrap_or_else(|| text_from_parts(content));
        if !text.is_empty() {
            output.push(message_item(&generate_id("msg"), &text, "completed"));
        }
    }

    if let Some(tool_calls) = message
        .and_then(|message| message.get("tool_calls"))
        .and_then(Value::as_array)
    {
        for call in tool_calls {
            output.push(function_call_item(call, "completed"));
        }
    }

    let usage = chat
        .get("usage")
        .map(UsageBreakdown::from_value)
        .unwrap_or_default();

    let status = if finish_reason == Some("length") {
        "incomplete"
    } else {
        "completed"
    };

    response_body(request, response_id, created_at, status, output, &usage)
}

/// The `response` object itself. Shared with the stream translator so the
/// `response.created` skeleton and the terminal `response.completed` payload
/// cannot drift apart.
pub(super) fn response_body(
    request: &ResponsesRequest,
    response_id: &str,
    created_at: i64,
    status: &str,
    output: Vec<Value>,
    usage: &UsageBreakdown,
) -> Value {
    let mut body = serde_json::json!({
        "id": response_id,
        "object": "response",
        "created_at": created_at,
        "status": status,
        "model": request.model,
        "output": output,
        "parallel_tool_calls": true,
        "tool_choice": request.tool_choice,
        "tools": request.tools,
        "usage": usage_json(usage),
        "error": Value::Null,
    });

    // The echo fields are only meaningful when the caller sent them; emitting
    // `null` for every unset knob would claim the request carried them.
    if let Some(instructions) = &request.instructions {
        body["instructions"] = Value::String(instructions.clone());
    }
    if let Some(max_output_tokens) = request.max_output_tokens {
        body["max_output_tokens"] = Value::from(max_output_tokens);
    }
    if let Some(temperature) = request.temperature {
        body["temperature"] = Value::from(temperature);
    }
    if let Some(top_p) = request.top_p {
        body["top_p"] = Value::from(top_p);
    }
    if let Some(reasoning) = &request.reasoning {
        body["reasoning"] = serde_json::to_value(reasoning).unwrap_or(Value::Null);
    }
    if let Some(text) = &request.text {
        body["text"] = serde_json::to_value(text).unwrap_or(Value::Null);
    }
    if status == "incomplete" {
        body["incomplete_details"] = serde_json::json!({ "reason": "max_output_tokens" });
    } else {
        body["incomplete_details"] = Value::Null;
    }

    body
}

/// A `message` output item. The Responses protocol wraps model text in
/// `output_text` parts, not the `text` parts a request uses.
pub(super) fn message_item(id: &str, text: &str, status: &str) -> Value {
    serde_json::json!({
        "type": "message",
        "id": id,
        "status": status,
        "role": "assistant",
        "content": [{
            "type": "output_text",
            "text": text,
            "annotations": []
        }]
    })
}

/// A `reasoning` output item. Providers report reasoning as one opaque block, so
/// it lands in a single summary part rather than the encrypted-content form
/// OpenAI uses internally.
pub(super) fn reasoning_item(id: &str, text: &str) -> Value {
    serde_json::json!({
        "type": "reasoning",
        "id": id,
        "summary": [{ "type": "summary_text", "text": text }]
    })
}

/// A `function_call` output item, mirroring the chat tool call verbatim: the
/// protocol forwards `arguments` as the raw JSON string the model produced.
pub(super) fn function_call_item(call: &Value, status: &str) -> Value {
    let call_id = call.get("id").and_then(Value::as_str).unwrap_or_default();
    let function = call.get("function");
    serde_json::json!({
        "type": "function_call",
        "id": generate_id("fc"),
        "call_id": call_id,
        "name": function
            .and_then(|function| function.get("name"))
            .and_then(Value::as_str)
            .unwrap_or_default(),
        "arguments": function
            .and_then(|function| function.get("arguments"))
            .and_then(Value::as_str)
            .unwrap_or("{}"),
        "status": status,
    })
}

pub(super) fn usage_json(usage: &UsageBreakdown) -> Value {
    serde_json::json!({
        "input_tokens": usage.prompt_tokens,
        "input_tokens_details": { "cached_tokens": usage.cached_tokens },
        "output_tokens": usage.completion_tokens,
        "output_tokens_details": { "reasoning_tokens": usage.reasoning_tokens },
        "total_tokens": usage.total_tokens,
    })
}

/// Joins a content-part array the way the Anthropic translator does: parts that
/// carry no text contribute nothing, and an all-image answer leaves it empty.
fn text_from_parts(content: &Value) -> String {
    let Some(parts) = content.as_array() else {
        return String::new();
    };
    parts
        .iter()
        .filter_map(|part| part.get("text").and_then(Value::as_str))
        .collect::<Vec<_>>()
        .join("\n")
}

pub(super) fn now_seconds() -> i64 {
    clock::now_ms() / 1000
}
