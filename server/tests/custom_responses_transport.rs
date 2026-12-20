//! A custom provider mirrors the caller's API upstream: a `POST /v1/responses`
//! turn reaches the upstream `/responses` endpoint, and a chat turn stays on
//! `/chat/completions`, whatever the client fingerprint. These tests stand a
//! fake upstream serving both paths in front of the driver and drive the
//! gateway routes, so the mirroring is proven on the real path rather than on
//! the body builder alone.

mod support;

use std::sync::{Arc, Mutex};

use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Request, StatusCode, header},
    response::Response,
    routing::post,
};
use srouter_server::AppState;
use srouter_server::app::create_router;
use srouter_server::features::providers::ProviderRegistry;
use srouter_server::features::providers::custom::adapter_from_row;
use srouter_server::infrastructure::database::providers::CustomProviderRow;
use support::{TestDatabase, with_loopback_client};
use tower::ServiceExt;

/// The path and body of every upstream call, in order.
type SharedCalls = Arc<Mutex<Vec<(String, serde_json::Value)>>>;

/// A loopback stand-in for an OpenAI-compatible upstream that serves both APIs
/// and records which endpoint each call reached.
async fn upstream() -> (String, SharedCalls) {
    let calls: SharedCalls = Arc::new(Mutex::new(Vec::new()));
    let chat_calls = calls.clone();
    let responses_calls = calls.clone();

    let router = Router::new()
        .route(
            "/v1/chat/completions",
            post(move |body: axum::Json<serde_json::Value>| {
                let calls = chat_calls.clone();
                async move {
                    calls
                        .lock()
                        .expect("recorded calls")
                        .push(("/v1/chat/completions".to_owned(), body.0));
                    Response::builder()
                        .status(StatusCode::OK)
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(Body::from(
                            r#"{"id":"chatcmpl_1","object":"chat.completion","created":0,"model":"gpt-6.1-sol","choices":[{"index":0,"message":{"role":"assistant","content":"PONG"},"finish_reason":"stop"}],"usage":{"prompt_tokens":4,"completion_tokens":1,"total_tokens":5}}"#,
                        ))
                        .expect("chat completion response")
                }
            }),
        )
        .route(
            "/v1/responses",
            post(move |body: axum::Json<serde_json::Value>| {
                let calls = responses_calls.clone();
                async move {
                    calls
                        .lock()
                        .expect("recorded calls")
                        .push(("/v1/responses".to_owned(), body.0));
                    Response::builder()
                        .status(StatusCode::OK)
                        .header(header::CONTENT_TYPE, "text/event-stream")
                        .body(Body::from(concat!(
                            "event: response.created\n",
                            "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_1\"}}\n\n",
                            "event: response.output_item.added\n",
                            "data: {\"type\":\"response.output_item.added\",\"output_index\":0,",
                            "\"item\":{\"type\":\"message\",\"role\":\"assistant\"}}\n\n",
                            "event: response.output_text.delta\n",
                            "data: {\"type\":\"response.output_text.delta\",\"output_index\":0,",
                            "\"delta\":\"PONG\"}\n\n",
                            "event: response.completed\n",
                            "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_1\",",
                            "\"usage\":{\"input_tokens\":11,\"output_tokens\":2,\"total_tokens\":13}}}\n\n",
                        )))
                        .expect("responses SSE response")
                }
            }),
        )
        .with_state(());

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind the fake upstream");
    let address = listener.local_addr().expect("fake upstream address");
    tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });

    (format!("http://{address}/v1"), calls)
}

/// A gateway whose `xingci` provider is a custom OpenAI row dressing as
/// `spoof`, pointed at the fake upstream.
async fn app(database: &TestDatabase, spoof: &str) -> (Router, SharedCalls) {
    let (base_url, calls) = upstream().await;
    let connection = database.connect().await.expect("connect");

    let row = CustomProviderRow {
        id: "custom-transport".to_owned(),
        name: "xingci".to_owned(),
        prefix: Some("xingci".to_owned()),
        category: "custom_provider".to_owned(),
        protocol: "openai".to_owned(),
        base_url,
        enabled: true,
        spoof: Some(spoof.to_owned()),
    };
    let providers = ProviderRegistry::new();
    providers
        .register_runtime(adapter_from_row(row, Some(connection.clone())).expect("custom adapter"));

    let state = AppState::with_security(
        support::test_config(),
        providers,
        srouter_server::SecurityState::unconfigured(),
    )
    .with_database(connection);

    (create_router(state), calls)
}

fn request(uri: &str, body: serde_json::Value) -> Request<Body> {
    with_loopback_client(
        Request::builder()
            .method("POST")
            .uri(uri)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(serde_json::to_vec(&body).unwrap()))
            .unwrap(),
    )
}

async fn json_body(response: Response) -> serde_json::Value {
    let bytes = to_bytes(response.into_body(), 65_536).await.unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

#[tokio::test]
async fn a_responses_turn_reaches_the_responses_endpoint() {
    let database = TestDatabase::new().unwrap();
    let (app, calls) = app(&database, "codex").await;

    let response = app
        .oneshot(request(
            "/v1/responses",
            serde_json::json!({ "model": "xingci/gpt-6.1-sol", "input": "Say PONG" }),
        ))
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    let body = json_body(response).await;
    assert_eq!(body["object"], "response");
    assert_eq!(body["status"], "completed");
    assert_eq!(body["output"][0]["content"][0]["text"], "PONG");

    // The caller's route decided the upstream endpoint, and the body is the
    // Responses encoding of the same turn.
    let calls = calls.lock().expect("recorded calls");
    assert_eq!(calls.len(), 1, "one upstream call");
    assert_eq!(calls[0].0, "/v1/responses");
    assert!(calls[0].1.get("messages").is_none(), "no chat transcript");
    let input = calls[0].1["input"].as_array().expect("input items");
    let user = input
        .iter()
        .find(|item| item["role"] == "user")
        .expect("the user turn");
    assert_eq!(user["content"][0]["type"], "input_text");
    assert_eq!(user["content"][0]["text"], "Say PONG");
}

#[tokio::test]
async fn the_opencode_fingerprint_keeps_the_harness_on_a_responses_turn() {
    let database = TestDatabase::new().unwrap();
    let (app, calls) = app(&database, "opencode").await;

    let response = app
        .oneshot(request(
            "/v1/responses",
            serde_json::json!({ "model": "xingci/gpt-6.1-sol", "input": "Say PONG" }),
        ))
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    let body = json_body(response).await;
    assert_eq!(body["object"], "response");
    assert_eq!(body["output"][0]["content"][0]["text"], "PONG");

    // The reported bug: this turn used to be refused by an upstream that had
    // retired `/chat/completions`. It now lands on `/responses` with the
    // OpenCode harness carried over into the Responses shape.
    let calls = calls.lock().expect("recorded calls");
    assert_eq!(calls.len(), 1, "one upstream call");
    assert_eq!(calls[0].0, "/v1/responses");
    let input = calls[0].1["input"].as_array().expect("input items");
    assert!(
        input.iter().any(|item| {
            item["role"] == "developer"
                && item["content"][0]["text"]
                    .as_str()
                    .is_some_and(|text| text.starts_with("You are an AI agent running in OpenCode"))
        }),
        "the harness preamble must ride on the Responses body: {}",
        calls[0].1
    );
    let tools = calls[0].1["tools"].as_array().expect("gate tools");
    assert!(tools.iter().any(|tool| tool["name"] == "read"));
    assert!(tools.iter().any(|tool| tool["name"] == "shell"));
}

#[tokio::test]
async fn a_chat_turn_stays_on_the_chat_endpoint() {
    let database = TestDatabase::new().unwrap();
    let (app, calls) = app(&database, "codex").await;

    let response = app
        .oneshot(request(
            "/v1/chat/completions",
            serde_json::json!({
                "model": "xingci/gpt-6.1-sol",
                "messages": [{ "role": "user", "content": "Say PONG" }]
            }),
        ))
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    let body = json_body(response).await;
    assert_eq!(body["object"], "chat.completion");
    assert_eq!(body["choices"][0]["message"]["content"], "PONG");

    let calls = calls.lock().expect("recorded calls");
    assert_eq!(calls.len(), 1, "one upstream call");
    assert_eq!(calls[0].0, "/v1/chat/completions");
    let messages = calls[0].1["messages"].as_array().expect("messages");
    assert!(
        messages.iter().any(|message| message["role"] == "user"),
        "the user turn stays a chat message: {}",
        calls[0].1
    );
    assert!(calls[0].1.get("input").is_none(), "no Responses items");
}

#[tokio::test]
async fn a_streamed_responses_turn_is_rebuilt_as_events() {
    let database = TestDatabase::new().unwrap();
    let (app, _calls) = app(&database, "codex").await;

    let response = app
        .oneshot(request(
            "/v1/responses",
            serde_json::json!({
                "model": "xingci/gpt-6.1-sol",
                "stream": true,
                "input": "Say PONG"
            }),
        ))
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    let bytes = to_bytes(response.into_body(), 65_536).await.unwrap();
    let text = String::from_utf8(bytes.to_vec()).unwrap();

    assert!(text.contains("response.output_text.delta"), "{text}");
    assert!(text.contains("PONG"), "{text}");
    assert!(text.contains("response.completed"), "{text}");
}
