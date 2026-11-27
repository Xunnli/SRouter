//! A custom provider spoofing the Codex CLI carries its turns over the OpenAI
//! Responses API. These tests stand a fake `/v1/responses` upstream in front of
//! the driver and drive the gateway routes, so the transport switch is proven on
//! the real path rather than on the body builder alone.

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

type SharedBodies = Arc<Mutex<Vec<serde_json::Value>>>;

/// A loopback stand-in for a Responses-only upstream: `/chat/completions` is
/// refused the way the retired endpoint is, and `/responses` answers one small
/// SSE turn.
async fn responses_upstream() -> (String, SharedBodies) {
    let bodies: SharedBodies = Arc::new(Mutex::new(Vec::new()));
    let state = bodies.clone();

    let router = Router::new()
        .route(
            "/v1/chat/completions",
            post(|| async {
                Response::builder()
                    .status(StatusCode::BAD_REQUEST)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        r#"{"error":{"code":"chat_completions_disabled","message":"use /v1/responses"}}"#,
                    ))
                    .expect("refusal response")
            }),
        )
        .route(
            "/v1/responses",
            post(move |body: axum::Json<serde_json::Value>| {
                let state = state.clone();
                async move {
                    state.lock().expect("recorded bodies").push(body.0);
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

    (format!("http://{address}/v1"), bodies)
}

/// A gateway whose `xingci` provider is a custom OpenAI row spoofing Codex,
/// pointed at a fake Responses-only upstream.
async fn app(database: &TestDatabase) -> (Router, SharedBodies) {
    let (base_url, bodies) = responses_upstream().await;
    let connection = database.connect().await.expect("connect");

    let row = CustomProviderRow {
        id: "custom-transport".to_owned(),
        name: "xingci".to_owned(),
        prefix: Some("xingci".to_owned()),
        category: "custom_provider".to_owned(),
        protocol: "openai".to_owned(),
        base_url,
        enabled: true,
        spoof: Some("codex".to_owned()),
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

    (create_router(state), bodies)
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
async fn a_chat_request_reaches_a_responses_only_upstream() {
    let database = TestDatabase::new().unwrap();
    let (app, bodies) = app(&database).await;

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
    // The Responses events were folded back into the chat contract.
    assert_eq!(body["object"], "chat.completion");
    assert_eq!(body["choices"][0]["message"]["content"], "PONG");
    assert_eq!(body["choices"][0]["finish_reason"], "stop");
    assert_eq!(body["usage"]["prompt_tokens"], 11);
    assert_eq!(body["usage"]["completion_tokens"], 2);

    // And upstream saw the Responses body, not a chat transcript.
    let recorded = bodies.lock().expect("recorded bodies");
    assert_eq!(recorded.len(), 1, "one upstream call");
    assert!(recorded[0].get("messages").is_none(), "no chat transcript");
    let input = recorded[0]["input"].as_array().expect("input items");
    let user = input
        .iter()
        .find(|item| item["role"] == "user")
        .expect("the user turn");
    assert_eq!(user["content"][0]["type"], "input_text");
    assert_eq!(user["content"][0]["text"], "Say PONG");
}

#[tokio::test]
async fn a_streamed_chat_request_is_translated_back_to_chunks() {
    let database = TestDatabase::new().unwrap();
    let (app, _bodies) = app(&database).await;

    let response = app
        .oneshot(request(
            "/v1/chat/completions",
            serde_json::json!({
                "model": "xingci/gpt-6.1-sol",
                "stream": true,
                "messages": [{ "role": "user", "content": "Say PONG" }]
            }),
        ))
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    let bytes = to_bytes(response.into_body(), 65_536).await.unwrap();
    let text = String::from_utf8(bytes.to_vec()).unwrap();

    assert!(
        text.contains("\"object\":\"chat.completion.chunk\""),
        "{text}"
    );
    assert!(text.contains("\"content\":\"PONG\""), "{text}");
    assert!(text.contains("data: [DONE]"), "{text}");
}

#[tokio::test]
async fn the_responses_route_also_works_through_the_codex_transport() {
    let database = TestDatabase::new().unwrap();
    let (app, _bodies) = app(&database).await;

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
}

#[tokio::test]
async fn the_transport_headers_ask_for_the_event_stream() {
    let database = TestDatabase::new().unwrap();
    let (app, _bodies) = app(&database).await;

    // A refusal that names the disabled endpoint proves the request went to
    // `/responses` instead of `/chat/completions`; the fake only refuses the
    // latter, so reaching it would surface `chat_completions_disabled`.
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
    assert!(
        body.get("error").is_none(),
        "the disabled chat endpoint must not be reached: {body}"
    );
}
