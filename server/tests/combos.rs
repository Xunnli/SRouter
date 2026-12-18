//! Model combos: CRUD under `/v1/combos`, catalog listing, and the gateway's
//! round-robin rotation with fallback, driven through the real router against
//! the fake upstream and a temporary SQLite database.

mod support;

use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Request, StatusCode, Version, header},
};
use serde_json::{Value, json};
use srouter_server::app::create_router;
use srouter_server::features::admin_auth::hash_session_token;
use support::{
    FakeUpstream, TestDatabase, app_state_with_fake_upstream_and_security, sqlx_security_state,
    with_loopback_client,
};
use tower::ServiceExt;

const SESSION_TOKEN: &str = "test-session-token";

/// A router over the fake upstream and a real temporary database, with a valid
/// admin session cookie available to the helpers below.
async fn combo_app() -> (FakeUpstream, TestDatabase, Router) {
    let database = TestDatabase::new().expect("temporary database");
    let security = sqlx_security_state(&database, vec![hash_session_token(SESSION_TOKEN)]).await;
    let (upstream, state) = app_state_with_fake_upstream_and_security(security).await;
    let state = state.with_database(database.connect().await.expect("database"));

    (upstream, database, create_router(state))
}

fn request(method: &str, uri: &str, body: Option<Value>, admin: bool) -> Request<Body> {
    let mut builder = Request::builder()
        .method(method)
        .uri(uri)
        .version(Version::HTTP_11);
    if body.is_some() {
        builder = builder.header(header::CONTENT_TYPE, "application/json");
    }
    if admin {
        builder = builder.header(
            header::COOKIE,
            format!("srouter_admin_session={SESSION_TOKEN}"),
        );
    }

    with_loopback_client(
        builder
            .body(body.map_or_else(Body::empty, |value| Body::from(value.to_string())))
            .unwrap(),
    )
}

async fn json_body(response: axum::response::Response) -> Value {
    let bytes = to_bytes(response.into_body(), 65_536).await.unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

async fn create_combo(app: &Router, name: &str, models: &[&str]) -> (StatusCode, Value) {
    let response = app
        .clone()
        .oneshot(request(
            "POST",
            "/v1/combos",
            Some(json!({ "name": name, "models": models })),
            true,
        ))
        .await
        .unwrap();
    let status = response.status();

    (status, json_body(response).await)
}

async fn chat(app: &Router, model: &str, stream: bool) -> (StatusCode, Value) {
    let response = app
        .clone()
        .oneshot(request(
            "POST",
            "/v1/chat/completions",
            Some(json!({
                "model": model,
                "messages": [{ "role": "user", "content": "hello" }],
                "stream": stream
            })),
            false,
        ))
        .await
        .unwrap();
    let status = response.status();

    (status, json_body(response).await)
}

async fn chat_stream_text(app: &Router, model: &str) -> String {
    let response = app
        .clone()
        .oneshot(request(
            "POST",
            "/v1/chat/completions",
            Some(json!({
                "model": model,
                "messages": [{ "role": "user", "content": "hello" }],
                "stream": true
            })),
            false,
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = to_bytes(response.into_body(), 65_536).await.unwrap();

    String::from_utf8(bytes.to_vec()).unwrap()
}

#[tokio::test]
async fn combo_crud_round_trips_under_v1_combos() {
    let (_upstream, _database, app) = combo_app().await;

    let (status, created) = create_combo(&app, "fast-combo", &["zen/space-bunny-free"]).await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(created["name"], "fast-combo");
    assert_eq!(created["models"][0], "zen/space-bunny-free");
    let id = created["id"].as_str().unwrap().to_owned();

    let response = app
        .clone()
        .oneshot(request("GET", "/v1/combos", None, true))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let listed = json_body(response).await;
    assert_eq!(listed["object"], "list");
    assert_eq!(listed["data"][0]["id"], id);

    let response = app
        .clone()
        .oneshot(request(
            "PATCH",
            &format!("/v1/combos/{id}"),
            Some(json!({ "name": "renamed-combo" })),
            true,
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(json_body(response).await["name"], "renamed-combo");

    let response = app
        .clone()
        .oneshot(request("DELETE", &format!("/v1/combos/{id}"), None, true))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);

    let response = app
        .oneshot(request("DELETE", &format!("/v1/combos/{id}"), None, true))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn combo_writes_require_an_admin_session() {
    let (_upstream, _database, app) = combo_app().await;

    let response = app
        .oneshot(request(
            "POST",
            "/v1/combos",
            Some(json!({ "name": "no-session", "models": ["zen/space-bunny-free"] })),
            false,
        ))
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn a_combo_name_cannot_shadow_a_model_or_a_provider_prefix() {
    let (_upstream, _database, app) = combo_app().await;

    // `big-pickle` is advertised by the zen catalog seed.
    let (status, body) = create_combo(&app, "big-pickle", &["zen/space-bunny-free"]).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert!(
        body["error"]["message"]
            .as_str()
            .unwrap()
            .contains("already exists")
    );

    let (status, _) = create_combo(&app, "zen", &["zen/space-bunny-free"]).await;
    assert_eq!(status, StatusCode::CONFLICT);

    let (status, _) = create_combo(&app, "fast-combo", &["zen/space-bunny-free"]).await;
    assert_eq!(status, StatusCode::CREATED);
    let (status, _) = create_combo(&app, "fast-combo", &["zen/space-bunny-free"]).await;
    assert_eq!(status, StatusCode::CONFLICT);
}

#[tokio::test]
async fn combo_members_must_resolve_and_never_nest() {
    let (_upstream, _database, app) = combo_app().await;

    let (status, body) = create_combo(&app, "broken", &["nowhere/no-such-model"]).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(
        body["error"]["message"]
            .as_str()
            .unwrap()
            .contains("not registered")
    );

    let (status, _) = create_combo(&app, "empty", &[]).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    let (status, _) = create_combo(&app, "dupes", &["zen/a", "zen/a"]).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    let (status, _) = create_combo(&app, "inner", &["zen/space-bunny-free"]).await;
    assert_eq!(status, StatusCode::CREATED);
    let (status, body) = create_combo(&app, "outer", &["inner"]).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(
        body["error"]["message"]
            .as_str()
            .unwrap()
            .contains("cannot be a member")
    );
}

#[tokio::test]
async fn a_combo_is_listed_as_a_model() {
    let (_upstream, _database, app) = combo_app().await;
    create_combo(&app, "listed-combo", &["zen/space-bunny-free"]).await;

    let response = app
        .oneshot(request("GET", "/v1/models", None, false))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = json_body(response).await;
    let ids: Vec<&str> = body["data"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|entry| entry["id"].as_str())
        .collect();

    assert!(ids.contains(&"listed-combo"), "combo missing from {ids:?}");
}

#[tokio::test]
async fn a_combo_rotates_round_robin_across_its_members() {
    let (upstream, _database, app) = combo_app().await;
    create_combo(
        &app,
        "rotate-combo",
        &["zen/space-bunny-free", "zen/space-bunny-second"],
    )
    .await;

    let mut served = Vec::new();
    for _ in 0..3 {
        let (status, _) = chat(&app, "rotate-combo", false).await;
        assert_eq!(status, StatusCode::OK);
        served.push(
            upstream.last_chat_body()["model"]
                .as_str()
                .unwrap()
                .to_owned(),
        );
    }

    assert_eq!(
        served,
        ["space-bunny-free", "space-bunny-second", "space-bunny-free"]
    );
}

#[tokio::test]
async fn a_failing_member_falls_back_and_logs_one_row_per_request() {
    let (upstream, _database, app) = combo_app().await;
    create_combo(
        &app,
        "flaky-combo",
        &["zen/upstream-fail", "zen/space-bunny-free"],
    )
    .await;

    // First request starts on the failing member and falls back.
    let (status, body) = chat(&app, "flaky-combo", false).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["choices"][0]["message"]["content"], "fake stream");
    assert_eq!(upstream.chat_requests(), 2);

    // The cursor moved on, so the second request starts on the healthy member.
    let (status, _) = chat(&app, "flaky-combo", false).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(upstream.chat_requests(), 3);

    // One request log row per request: the failed attempt never settles quota.
    let response = app
        .clone()
        .oneshot(request("GET", "/v1/logs", None, true))
        .await
        .unwrap();
    let logs = json_body(response).await;
    assert_eq!(logs["data"].as_array().unwrap().len(), 2);
}

#[tokio::test]
async fn streaming_falls_back_before_the_first_client_byte() {
    let (upstream, _database, app) = combo_app().await;
    create_combo(
        &app,
        "stream-combo",
        &["zen/upstream-fail", "zen/space-bunny-free"],
    )
    .await;

    let text = chat_stream_text(&app, "stream-combo").await;

    assert!(text.contains("fake stream"), "unexpected stream: {text:?}");
    assert!(!text.contains("\"error\""), "error leaked: {text:?}");
    assert_eq!(upstream.chat_requests(), 2);
}

#[tokio::test]
async fn a_request_log_records_the_member_that_served_the_combo() {
    let (_upstream, _database, app) = combo_app().await;
    create_combo(&app, "logged-combo", &["zen/space-bunny-free"]).await;
    chat(&app, "logged-combo", false).await;

    let response = app
        .oneshot(request("GET", "/v1/logs", None, true))
        .await
        .unwrap();
    let logs = json_body(response).await;
    let entry = &logs["data"][0];

    assert_eq!(entry["model"], "logged-combo");
    assert_eq!(entry["resolved_model"], "space-bunny-free");
    assert_eq!(entry["provider"], "opencode_zen");
}
