mod support;

use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Request, StatusCode, Version, header},
};
use srouter_server::app::create_router;
use support::{FakeUpstream, app_state_with_fake_upstream, with_loopback_client};
use tower::ServiceExt;

async fn test_app() -> (FakeUpstream, Router) {
    let (upstream, state) = app_state_with_fake_upstream().await;

    (upstream, create_router(state))
}

fn post(uri: &str, body: serde_json::Value) -> Request<Body> {
    with_loopback_client(
        Request::builder()
            .method("POST")
            .uri(uri)
            .version(Version::HTTP_11)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(serde_json::to_vec(&body).unwrap()))
            .unwrap(),
    )
}

fn raw_post(uri: &str, body: &str) -> Request<Body> {
    with_loopback_client(
        Request::builder()
            .method("POST")
            .uri(uri)
            .version(Version::HTTP_11)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(body.to_owned()))
            .unwrap(),
    )
}

async fn json_body(response: axum::response::Response) -> serde_json::Value {
    let bytes = to_bytes(response.into_body(), 65_536).await.unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

async fn text_body(response: axum::response::Response) -> String {
    let bytes = to_bytes(response.into_body(), 65_536).await.unwrap();
    String::from_utf8(bytes.to_vec()).unwrap()
}

fn sse_event_payloads(text: &str) -> Vec<serde_json::Value> {
    text.lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .filter(|data| *data != "[DONE]")
        .filter_map(|data| serde_json::from_str(data).ok())
        .collect()
}

#[tokio::test]
async fn post_v1_responses_returns_a_responses_object() {
    let (_upstream, app) = test_app().await;
    let body = serde_json::json!({
        "model": "opencode_zen/space-bunny-free",
        "input": "Hello SRouter"
    });

    let response = app.oneshot(post("/v1/responses", body)).await.unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    let json = json_body(response).await;

    assert_eq!(json["object"], "response");
    assert_eq!(json["status"], "completed");
    assert_eq!(json["model"], "opencode_zen/space-bunny-free");
    assert!(json["id"].as_str().unwrap_or_default().starts_with("resp_"));
    // The fake upstream only answers a streaming body, so the buffered route
    // folds its SSE into one message item.
    assert_eq!(json["output"][0]["type"], "message");
    assert_eq!(json["output"][0]["content"][0]["type"], "output_text");
    assert_eq!(json["output"][0]["content"][0]["text"], "fake stream");
    assert!(json["usage"]["total_tokens"].is_number());
}

#[tokio::test]
async fn post_v1_v1_responses_is_the_compatibility_alias() {
    let (_upstream, app) = test_app().await;
    let body = serde_json::json!({
        "model": "opencode/space-bunny-free",
        "input": [{ "role": "user", "content": "Hello alias" }]
    });

    let response = app.oneshot(post("/v1/v1/responses", body)).await.unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    let json = json_body(response).await;
    assert_eq!(json["output"][0]["content"][0]["text"], "fake stream");
}

#[tokio::test]
async fn the_instructions_field_reaches_upstream_as_a_system_turn() {
    let (upstream, app) = test_app().await;
    let body = serde_json::json!({
        "model": "opencode_zen/space-bunny-free",
        "instructions": "Answer in one word",
        "input": "Hello SRouter"
    });

    let response = app.oneshot(post("/v1/responses", body)).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);

    let echo = upstream.last_chat_body();
    assert_eq!(echo["messages"][0]["role"], "system");
    // The token saver rewrites the directive, so only the role and position are
    // asserted here.
    assert!(echo["messages"].as_array().map(Vec::len).unwrap_or(0) >= 2);
}

#[tokio::test]
async fn post_v1_responses_streams_responses_events() {
    let (_upstream, app) = test_app().await;
    let body = serde_json::json!({
        "model": "opencode_zen/space-bunny-free",
        "input": "Hello SRouter stream",
        "stream": true
    });

    let response = app.oneshot(post("/v1/responses", body)).await.unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.headers()[header::CONTENT_TYPE],
        "text/event-stream"
    );

    let text = text_body(response).await;
    assert!(
        text.starts_with(": keep-alive\n\n"),
        "the body must open with a gateway heartbeat: {text:?}"
    );

    let events = sse_event_payloads(&text);
    let names: Vec<&str> = events
        .iter()
        .filter_map(|event| event["type"].as_str())
        .collect();

    assert!(names.contains(&"response.created"), "events: {names:?}");
    assert!(
        names.contains(&"response.output_text.delta"),
        "events: {names:?}"
    );
    assert_eq!(
        names.last().copied(),
        Some("response.completed"),
        "the terminal event must close the stream: {names:?}"
    );

    let terminal = events.last().expect("terminal payload");
    assert_eq!(
        terminal["response"]["output"][0]["content"][0]["text"],
        "fake stream"
    );
}

#[tokio::test]
async fn a_missing_input_is_rejected() {
    let (_upstream, app) = test_app().await;
    let body = serde_json::json!({ "model": "opencode_zen/space-bunny-free" });

    let response = app.oneshot(post("/v1/responses", body)).await.unwrap();

    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let json = json_body(response).await;
    assert_eq!(json["error"]["type"], "invalid_request_error");
    assert_eq!(json["error"]["param"], "input");
    assert_eq!(
        json["error"]["message"],
        "Missing required parameter 'input'"
    );
}

#[tokio::test]
async fn a_missing_model_is_rejected() {
    let (_upstream, app) = test_app().await;
    let body = serde_json::json!({ "input": "hello" });

    let response = app.oneshot(post("/v1/responses", body)).await.unwrap();

    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let json = json_body(response).await;
    assert_eq!(json["error"]["param"], "model");
}

#[tokio::test]
async fn a_malformed_body_uses_the_shared_envelope() {
    let (_upstream, app) = test_app().await;

    let response = app
        .oneshot(raw_post("/v1/responses", "{ not json"))
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let json = json_body(response).await;
    assert_eq!(json["error"]["code"], "invalid_json");
}

#[tokio::test]
async fn an_unknown_model_answers_404() {
    let (_upstream, app) = test_app().await;
    let body = serde_json::json!({
        "model": "missing/model",
        "input": "hello"
    });

    let response = app.oneshot(post("/v1/responses", body)).await.unwrap();

    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    let json = json_body(response).await;
    assert_eq!(json["error"]["type"], "invalid_request_error");
}

#[tokio::test]
async fn a_streamed_unknown_model_answers_an_error_event() {
    let (_upstream, app) = test_app().await;
    let body = serde_json::json!({
        "model": "missing/model",
        "input": "hello",
        "stream": true
    });

    let response = app.oneshot(post("/v1/responses", body)).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);

    let text = text_body(response).await;
    assert!(text.contains("\"error\""), "body: {text:?}");
    assert_eq!(text.matches(": keep-alive").count(), 1);
    let error = text.find("\"error\"").expect("error payload");
    assert!(
        !text[error..].contains(": keep-alive"),
        "no heartbeat may follow the terminal error: {text:?}"
    );
}

#[tokio::test]
async fn a_tool_round_trip_is_forwarded_upstream() {
    let (upstream, app) = test_app().await;
    let body = serde_json::json!({
        "model": "opencode_zen/space-bunny-free",
        "input": [
            { "role": "user", "content": "what is the weather" },
            {
                "type": "function_call",
                "call_id": "call_1",
                "name": "lookup",
                "arguments": "{\"query\":\"weather\"}"
            },
            {
                "type": "function_call_output",
                "call_id": "call_1",
                "output": "sunny"
            }
        ]
    });

    let response = app.oneshot(post("/v1/responses", body)).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);

    let echo = upstream.last_chat_body();
    let messages = echo["messages"].as_array().expect("messages array");
    // The reply reads the tool result back out of the transcript, so the
    // assistant call and the tool answer must both survive the translation.
    assert!(
        messages
            .iter()
            .any(|message| message["role"] == "tool" && message["content"] == "sunny"),
        "messages: {messages:?}"
    );
    assert!(
        messages
            .iter()
            .any(|message| message["tool_calls"][0]["function"]["name"] == "lookup"),
        "messages: {messages:?}"
    );
}
