use serde_json::json;

use super::request::responses_to_chat_request;
use super::response::chat_to_responses_response;
use super::stream::ResponsesStreamTranslator;
use super::types::parse_responses_request;

fn parse(body: serde_json::Value) -> super::types::ResponsesRequest {
    parse_responses_request(body).expect("body should parse")
}

fn chat(content: &str) -> serde_json::Value {
    json!({
        "id": "chatcmpl-1",
        "choices": [{
            "message": { "role": "assistant", "content": content },
            "finish_reason": "stop"
        }],
        "usage": { "prompt_tokens": 7, "completion_tokens": 3, "total_tokens": 10 }
    })
}

fn sse_payload(event: &axum::body::Bytes) -> serde_json::Value {
    let text = std::str::from_utf8(event).expect("utf-8");
    let data = text
        .lines()
        .find_map(|line| line.strip_prefix("data: "))
        .expect("data line");
    serde_json::from_str(data).expect("event payload is json")
}

#[test]
fn input_string_becomes_one_user_message() {
    let request = parse(json!({ "model": "m", "input": "hello" }));
    let chat = responses_to_chat_request(&request).expect("translation");

    assert_eq!(chat.messages.len(), 1);
    assert_eq!(
        chat.messages[0].role,
        crate::protocol::model::ChatRole::User
    );
    assert!(!chat.stream);
}

#[test]
fn instructions_become_a_leading_system_message() {
    let request = parse(json!({
        "model": "m",
        "instructions": "be terse",
        "input": "hello"
    }));
    let chat = responses_to_chat_request(&request).expect("translation");

    assert_eq!(chat.messages.len(), 2);
    assert_eq!(
        chat.messages[0].role,
        crate::protocol::model::ChatRole::System
    );
}

#[test]
fn empty_instructions_are_not_sent_upstream() {
    let request = parse(json!({ "model": "m", "instructions": "", "input": "hello" }));
    let chat = responses_to_chat_request(&request).expect("translation");

    assert_eq!(chat.messages.len(), 1);
}

#[test]
fn a_replay_without_forwardable_items_is_rejected() {
    let request = parse(json!({
        "model": "m",
        "input": [{ "type": "reasoning", "summary": [] }]
    }));
    let error = responses_to_chat_request(&request).expect_err("nothing to forward");

    assert_eq!(error.status(), 400);
}

#[test]
fn function_call_output_becomes_a_tool_message() {
    let request = parse(json!({
        "model": "m",
        "input": [
            { "type": "function_call", "call_id": "call_1", "name": "search", "arguments": "{}" },
            { "type": "function_call_output", "call_id": "call_1", "output": "42" }
        ]
    }));
    let chat = responses_to_chat_request(&request).expect("translation");

    assert_eq!(chat.messages.len(), 2);
    assert!(chat.messages[0].tool_calls.is_some());
    assert_eq!(chat.messages[1].tool_call_id.as_deref(), Some("call_1"));
    assert_eq!(
        chat.messages[1].role,
        crate::protocol::model::ChatRole::Tool
    );
}

#[test]
fn function_tools_are_flattened_and_hosted_tools_dropped() {
    let request = parse(json!({
        "model": "m",
        "input": "hello",
        "tools": [
            { "type": "function", "name": "lookup", "parameters": { "type": "object" } },
            { "type": "web_search_preview" }
        ]
    }));
    let chat = responses_to_chat_request(&request).expect("translation");
    let tools = chat.tools.expect("one tool survives");

    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0].function.name, "lookup");
}

#[test]
fn max_output_tokens_maps_onto_max_tokens() {
    let request = parse(json!({ "model": "m", "input": "hi", "max_output_tokens": 64 }));
    let chat = responses_to_chat_request(&request).expect("translation");

    assert_eq!(chat.max_tokens, Some(64));
}

#[test]
fn json_schema_text_format_maps_onto_response_format() {
    let request = parse(json!({
        "model": "m",
        "input": "hi",
        "text": { "format": { "type": "json_schema", "name": "out", "schema": { "type": "object" } } }
    }));
    let chat = responses_to_chat_request(&request).expect("translation");
    let format = chat.response_format.expect("format survives");

    assert_eq!(format.kind, "json_schema");
}

#[test]
fn chat_response_renders_a_responses_object() {
    let request = parse(json!({ "model": "m", "input": "hi" }));
    let body = chat_to_responses_response(&chat("hello there"), &request, "resp_1", 1_700_000_000);

    assert_eq!(body["object"], "response");
    assert_eq!(body["status"], "completed");
    assert_eq!(body["model"], "m");
    assert_eq!(body["output"][0]["type"], "message");
    assert_eq!(body["output"][0]["content"][0]["type"], "output_text");
    assert_eq!(body["output"][0]["content"][0]["text"], "hello there");
    assert_eq!(body["usage"]["input_tokens"], 7);
    assert_eq!(body["usage"]["output_tokens"], 3);
    assert_eq!(body["usage"]["total_tokens"], 10);
}

#[test]
fn a_truncated_completion_reports_incomplete() {
    let request = parse(json!({ "model": "m", "input": "hi" }));
    let mut body = chat("partial");
    body["choices"][0]["finish_reason"] = json!("length");

    let rendered = chat_to_responses_response(&body, &request, "resp_1", 1);

    assert_eq!(rendered["status"], "incomplete");
    assert_eq!(
        rendered["incomplete_details"]["reason"],
        "max_output_tokens"
    );
}

#[test]
fn tool_calls_render_function_call_items() {
    let request = parse(json!({ "model": "m", "input": "hi" }));
    let body = json!({
        "choices": [{
            "message": {
                "role": "assistant",
                "content": null,
                "tool_calls": [{
                    "id": "call_1",
                    "type": "function",
                    "function": { "name": "search", "arguments": "{\"q\":\"x\"}" }
                }]
            },
            "finish_reason": "tool_calls"
        }]
    });

    let rendered = chat_to_responses_response(&body, &request, "resp_1", 1);

    assert_eq!(rendered["output"][0]["type"], "function_call");
    assert_eq!(rendered["output"][0]["call_id"], "call_1");
    assert_eq!(rendered["output"][0]["arguments"], "{\"q\":\"x\"}");
}

#[test]
fn the_stream_translator_emits_the_item_lifecycle() {
    let request = parse(json!({ "model": "m", "input": "hi", "stream": true }));
    let mut translator = ResponsesStreamTranslator::new(request);

    let first = translator.feed_chunk(&json!({
        "choices": [{ "delta": { "content": "he" } }]
    }));
    let names: Vec<String> = first
        .iter()
        .map(|event| {
            let payload = sse_payload(event);
            payload["type"].as_str().unwrap_or_default().to_owned()
        })
        .collect();
    assert!(names.contains(&"response.created".to_owned()));
    assert!(names.contains(&"response.output_text.delta".to_owned()));

    let second = translator.feed_chunk(&json!({
        "choices": [{ "delta": { "content": "llo" }, "finish_reason": "stop" }],
        "usage": { "prompt_tokens": 4, "completion_tokens": 2, "total_tokens": 6 }
    }));
    let second_names: Vec<String> = second
        .iter()
        .map(|event| {
            let payload = sse_payload(event);
            payload["type"].as_str().unwrap_or_default().to_owned()
        })
        .collect();
    assert!(second_names.contains(&"response.output_text.delta".to_owned()));

    let final_events = translator.finish();
    let terminal = final_events.last().expect("one terminal event");
    let payload = sse_payload(terminal);
    assert_eq!(payload["type"], "response.completed");
    assert_eq!(
        payload["response"]["output"][0]["content"][0]["text"],
        "hello"
    );
    assert_eq!(payload["response"]["usage"]["total_tokens"], 6);
}

#[test]
fn the_stream_translator_closes_only_once() {
    let request = parse(json!({ "model": "m", "input": "hi", "stream": true }));
    let mut translator = ResponsesStreamTranslator::new(request);

    translator.feed_chunk(&json!({ "choices": [{ "delta": { "content": "x" } }] }));
    assert!(!translator.finish().is_empty());
    assert!(translator.finish().is_empty());
}

#[test]
fn a_stream_with_no_delta_still_terminates() {
    let request = parse(json!({ "model": "m", "input": "hi", "stream": true }));
    let mut translator = ResponsesStreamTranslator::new(request);

    let events = translator.finish();
    let payload = sse_payload(events.last().expect("terminal event"));

    assert_eq!(payload["type"], "response.completed");
    assert_eq!(payload["response"]["status"], "completed");
}

#[test]
fn a_truncated_stream_terminates_with_incomplete() {
    let request = parse(json!({ "model": "m", "input": "hi", "stream": true }));
    let mut translator = ResponsesStreamTranslator::new(request);

    translator.feed_chunk(&json!({
        "choices": [{ "delta": { "content": "x" }, "finish_reason": "length" }]
    }));
    let payload = sse_payload(translator.finish().last().expect("terminal event"));

    assert_eq!(payload["type"], "response.incomplete");
    assert_eq!(
        payload["response"]["incomplete_details"]["reason"],
        "max_output_tokens"
    );
}

#[test]
fn streamed_tool_calls_are_flushed_as_function_call_items() {
    let request = parse(json!({ "model": "m", "input": "hi", "stream": true }));
    let mut translator = ResponsesStreamTranslator::new(request);

    translator.feed_chunk(&json!({
        "choices": [{
            "delta": {
                "tool_calls": [{
                    "index": 0,
                    "id": "call_9",
                    "function": { "name": "search", "arguments": "" }
                }]
            }
        }]
    }));
    translator.feed_chunk(&json!({
        "choices": [{
            "delta": { "tool_calls": [{ "index": 0, "function": { "arguments": "{\"q\":" } }] }
        }]
    }));
    translator.feed_chunk(&json!({
        "choices": [{
            "delta": { "tool_calls": [{ "index": 0, "function": { "arguments": "\"x\"}" } }] }
        }]
    }));

    let payload = sse_payload(translator.finish().last().expect("terminal event"));
    let item = &payload["response"]["output"][0];

    assert_eq!(item["type"], "function_call");
    assert_eq!(item["call_id"], "call_9");
    assert_eq!(item["arguments"], "{\"q\":\"x\"}");
}

#[test]
fn a_body_without_input_is_rejected() {
    let error = parse_responses_request(json!({ "model": "m" })).expect_err("input required");
    let envelope = serde_json::to_value(error.to_envelope()).expect("envelope is json");

    assert_eq!(error.status(), 400);
    assert_eq!(envelope["error"]["param"], "input");
}

#[test]
fn a_body_without_model_is_rejected() {
    let error = parse_responses_request(json!({ "input": "hi" })).expect_err("model required");
    let envelope = serde_json::to_value(error.to_envelope()).expect("envelope is json");

    assert_eq!(error.status(), 400);
    assert_eq!(envelope["error"]["param"], "model");
}
