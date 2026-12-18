//! OpenAI Responses API route (`POST /v1/responses`).
//!
//! The protocol has no upstream counterpart here — every provider driver speaks
//! chat completions — so the route is a facade: [`request`] flattens a Responses
//! payload onto the internal chat contract, and either [`response`] rewrites the
//! buffered body back or [`stream`] rebuilds the typed event sequence from chat
//! deltas. The handler mirrors the chat route's ordering so the allowlist,
//! context guard, quota reservation, interception, and logging behave the same.

pub mod request;
pub mod response;
pub mod stream;
pub mod types;

#[cfg(test)]
mod tests;

use std::convert::Infallible;

use axum::{
    Json,
    body::Bytes,
    extract::{Extension, Request, State},
    http::{StatusCode, Version},
    response::{IntoResponse, Response},
};
use futures_util::StreamExt;
use serde_json::Value;

use crate::constants;
use crate::error::APIError;
use crate::features::api_keys::{APIPrincipal, ensure_model_allowed_any};
use crate::features::combos::target::{
    is_fallback_eligible, is_fallback_eligible_status, resolve_target,
};
use crate::features::gateway::interception::{
    LogError, MAX_INTERCEPT_DEPTH, StreamTurn, add_usage, body_error_to_api_error, log_request,
    observe_usage, read_json_body, run_buffered_interception, stream_error_payload,
    stream_log_status, try_intercept, unresolved_provider_id,
};
use crate::features::gateway::limits::{ensure_within_context_limit, reserve_api_key_quota};
use crate::features::gateway::token_saver::apply_to_request;
use crate::features::gateway::translation::generate_id;
use crate::features::gateway::{ReceiverStream, RequestLogContext};
use crate::protocol::model::{ChatCompletionRequest, ChatRole};
use crate::protocol::sse;
use crate::protocol::usage::UsageBreakdown;
use crate::state::AppState;

use self::request::responses_to_chat_request;
use self::response::{chat_to_responses_response, now_seconds};
use self::stream::ResponsesStreamTranslator;
use self::types::{ResponsesRequest, parse_responses_request};

/// Handles `POST /v1/responses`.
pub async fn create_response(
    State(state): State<AppState>,
    principal: Option<Extension<APIPrincipal>>,
    request: Request,
) -> Response {
    let version = request.version();
    let mut log_context = match RequestLogContext::from_request(
        &request,
        principal.as_ref(),
        state.config.trust_cf_connecting_ip,
    ) {
        Ok(context) => context,
        Err(error) => return error.into_response(),
    };

    let body = match read_json_body(request).await {
        Ok(body) => body,
        Err(error) => return body_error_to_api_error(error).into_response(),
    };
    let responses_request = match parse_responses_request(body) {
        Ok(request) => request,
        Err(error) => return error.into_response(),
    };

    // Same ordering as the chat route: the allowlist gate runs before any
    // provider is resolved and before a stream opens.
    let api_key = principal.as_ref().and_then(|ext| ext.0.api_key.as_ref());
    if let Err(error) = ensure_model_allowed_any(
        api_key,
        &state.providers.model_id_variants(&responses_request.model),
    ) {
        return error.into_response();
    }

    let mut chat_request = match responses_to_chat_request(&responses_request) {
        Ok(request) => request,
        Err(error) => return error.into_response(),
    };

    if let Err(error) = ensure_within_context_limit(&chat_request) {
        return error.into_response();
    }

    // The chat route folds `developer` into `system`; a translated transcript
    // can carry the same role, so it takes the same normalization.
    for message in &mut chat_request.messages {
        if message.role == ChatRole::Developer {
            message.role = ChatRole::System;
        }
    }
    apply_to_request(&mut chat_request);

    let _permit = match state.upstream_semaphore.clone().try_acquire_owned() {
        Ok(permit) => permit,
        Err(_) => {
            return APIError::new(
                429,
                constants::middleware::rate_limit_exceeded(
                    state.config.upstream_concurrency as u32,
                ),
            )
            .with_code(constants::ErrorCode::RateLimitExceeded)
            .into_response();
        }
    };

    if chat_request.stream {
        log_context.reserved_tokens =
            match reserve_api_key_quota(&state, principal.as_ref(), &chat_request).await {
                Ok(reserved) => reserved,
                Err(error) => return error.into_response(),
            };

        return stream_response(state, responses_request, chat_request, version, log_context);
    }

    // Resolve before reserving: an unregistered model returns without logging,
    // and a reservation that is never settled would stay charged.
    let mut target = match resolve_target(&state, &chat_request.model).await {
        Ok(Some(target)) => target,
        Ok(None) => {
            state.providers.maybe_refresh_catalogs(false).await;
            match resolve_target(&state, &chat_request.model).await {
                Ok(Some(target)) => target,
                Ok(None) => {
                    return APIError::new(
                        404,
                        constants::gateway::model_not_registered(&responses_request.model),
                    )
                    .into_response();
                }
                Err(error) => return error.into_response(),
            }
        }
        Err(error) => return error.into_response(),
    };

    log_context.reserved_tokens =
        match reserve_api_key_quota(&state, principal.as_ref(), &chat_request).await {
            Ok(reserved) => reserved,
            Err(error) => return error.into_response(),
        };

    let chat =
        match run_buffered_interception(&state, &mut target, chat_request, &log_context).await {
            Ok(chat) => chat,
            Err(error) => return error.into_response(),
        };

    let response = chat_to_responses_response(
        &chat,
        &responses_request,
        &generate_id("resp"),
        now_seconds(),
    );
    (StatusCode::OK, Json(response)).into_response()
}

fn stream_response(
    state: AppState,
    responses_request: ResponsesRequest,
    chat_request: ChatCompletionRequest,
    version: Version,
    context: RequestLogContext,
) -> Response {
    let (tx, rx) = tokio::sync::mpsc::channel::<Result<Bytes, Infallible>>(64);

    tokio::spawn(async move {
        run_streaming_loop(state, responses_request, chat_request, context, tx).await;
    });

    let events = ReceiverStream(rx);
    sse::sse_response(events, version).unwrap_or_else(|error| {
        APIError::new(500, constants::gateway::could_not_build_stream(&error)).into_response()
    })
}

/// Streams a translated turn, buffering until the model proves it is answering
/// rather than calling a server-side tool the client never declared. Mirrors
/// `run_streaming_interception_loop` in the chat route: once the first event
/// reaches the client the loop has committed, because a typed event sequence
/// cannot be retracted the way a buffered chat chunk can.
async fn run_streaming_loop(
    state: AppState,
    responses_request: ResponsesRequest,
    mut chat_request: ChatCompletionRequest,
    context: RequestLogContext,
    tx: tokio::sync::mpsc::Sender<Result<Bytes, Infallible>>,
) {
    let original_model = responses_request.model.clone();
    let mut current_depth = 0;
    let mut stream_usage = UsageBreakdown::default();
    let mut heartbeat = tokio::time::interval(sse::HEARTBEAT_INTERVAL);
    heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // The response already opens with one heartbeat; skip the interval's
    // immediate first tick so the next one lands one period later.
    heartbeat.tick().await;

    // The rotation is fixed for the whole request: re-resolving after an
    // interception turn would advance the combo cursor again and skip members.
    let mut target = match resolve_target(&state, &chat_request.model).await {
        Ok(Some(target)) => target,
        Ok(None) => {
            state.providers.maybe_refresh_catalogs(false).await;
            match resolve_target(&state, &chat_request.model).await {
                Ok(Some(target)) => target,
                Ok(None) => {
                    fail_unresolved(&state, &context, &chat_request.model, &original_model, &tx)
                        .await;
                    return;
                }
                Err(error) => {
                    let _ = tx.send(Ok(sse::error_event_bytes(&error))).await;
                    let provider_id = unresolved_provider_id(&chat_request.model).to_owned();
                    log_request(
                        &state,
                        &context,
                        &provider_id,
                        &chat_request.model,
                        None,
                        error.status(),
                        &UsageBreakdown::default(),
                        Some(&LogError::Gateway(&error)),
                    )
                    .await;
                    return;
                }
            }
        }
        Err(error) => {
            let _ = tx.send(Ok(sse::error_event_bytes(&error))).await;
            let provider_id = unresolved_provider_id(&chat_request.model).to_owned();
            log_request(
                &state,
                &context,
                &provider_id,
                &chat_request.model,
                None,
                error.status(),
                &UsageBreakdown::default(),
                Some(&LogError::Gateway(&error)),
            )
            .await;
            return;
        }
    };

    while current_depth <= MAX_INTERCEPT_DEPTH {
        let resolved = target.current().clone();
        // Usage of this attempt alone: a failed attempt is discarded instead of
        // being billed to the request when a later member succeeds.
        let mut attempt_usage = UsageBreakdown::default();

        let mut stream = match resolved
            .adapter
            .chat_completion_stream(&resolved.model, &chat_request)
            .await
        {
            Ok(stream) => stream,
            Err(error) => {
                if is_fallback_eligible(&error) && target.advance() {
                    continue;
                }
                let _ = tx.send(Ok(sse::error_event_bytes(&error))).await;
                log_request(
                    &state,
                    &context,
                    resolved.adapter.id(),
                    &chat_request.model,
                    Some(&resolved.model),
                    stream_log_status(error.message(), error.status()),
                    &UsageBreakdown::default(),
                    Some(&LogError::Gateway(&error)),
                )
                .await;
                return;
            }
        };

        let mut translator = ResponsesStreamTranslator::new(responses_request.clone());
        let mut buffered_chunks: Vec<Value> = Vec::new();
        let mut decoder = sse::SseDataDecoder::new();
        let mut turn = StreamTurn::default();
        let mut streamed_directly = false;
        let mut failure: Option<(u16, String, Option<String>)> = None;

        'read: loop {
            let bytes = tokio::select! {
                biased;
                _ = tx.closed() => {
                    add_usage(&mut stream_usage, &attempt_usage);
                    log_request(
                        &state,
                        &context,
                        resolved.adapter.id(),
                        &chat_request.model,
                        Some(&resolved.model),
                        200,
                        &stream_usage,
                        None,
                    )
                    .await;
                    return;
                }
                _ = heartbeat.tick() => {
                    if tx.send(Ok(sse::heartbeat_bytes())).await.is_err() {
                        add_usage(&mut stream_usage, &attempt_usage);
                        log_request(
                            &state,
                            &context,
                            resolved.adapter.id(),
                            &chat_request.model,
                            Some(&resolved.model),
                            200,
                            &stream_usage,
                            None,
                        )
                        .await;
                        return;
                    }
                    continue;
                }
                next = stream.next() => match next {
                    Some(bytes) => bytes,
                    None => break 'read,
                },
            };

            for json in decoder.push(&bytes) {
                observe_usage(&json, &mut attempt_usage);

                // The failure event is sent once the fallback decision below
                // is known, so a retried attempt never reaches the client.
                if let Some(payload) = stream_error_payload(&json) {
                    failure = Some(payload);
                    break 'read;
                }

                if streamed_directly {
                    for event in translator.feed_chunk(&json) {
                        if tx.send(Ok(event)).await.is_err() {
                            add_usage(&mut stream_usage, &attempt_usage);
                            log_request(
                                &state,
                                &context,
                                resolved.adapter.id(),
                                &chat_request.model,
                                Some(&resolved.model),
                                200,
                                &stream_usage,
                                None,
                            )
                            .await;
                            return;
                        }
                    }
                    continue;
                }

                buffered_chunks.push(json.clone());

                if turn.observe_delta(&json) {
                    streamed_directly = true;
                    for chunk in buffered_chunks.drain(..) {
                        for event in translator.feed_chunk(&chunk) {
                            if tx.send(Ok(event)).await.is_err() {
                                add_usage(&mut stream_usage, &attempt_usage);
                                log_request(
                                    &state,
                                    &context,
                                    resolved.adapter.id(),
                                    &chat_request.model,
                                    Some(&resolved.model),
                                    200,
                                    &stream_usage,
                                    None,
                                )
                                .await;
                                return;
                            }
                        }
                    }
                }
            }
        }

        // A stream that fails after partial output bills nothing, matching the
        // chat route: the log row carries the failure status with zero usage and
        // `log_request` releases the reservation instead of settling it.
        if let Some((status, message, stream_code)) = failure.take() {
            // Nothing reached the client yet and the failure is the kind a
            // combo falls back on, so the turn is retried on the next member.
            if !streamed_directly && is_fallback_eligible_status(status) && target.advance() {
                continue;
            }
            let error = APIError::new(status, message.clone());
            let _ = tx.send(Ok(sse::error_event_bytes(&error))).await;
            log_request(
                &state,
                &context,
                resolved.adapter.id(),
                &chat_request.model,
                Some(&resolved.model),
                status,
                &UsageBreakdown::default(),
                Some(&LogError::Stream {
                    message: &message,
                    code: stream_code.as_deref(),
                }),
            )
            .await;
            return;
        }

        // The attempt is kept from here on, so its usage joins the request total.
        add_usage(&mut stream_usage, &attempt_usage);

        if streamed_directly {
            for event in translator.finish() {
                if tx.send(Ok(event)).await.is_err() {
                    log_request(
                        &state,
                        &context,
                        resolved.adapter.id(),
                        &chat_request.model,
                        Some(&resolved.model),
                        200,
                        &stream_usage,
                        None,
                    )
                    .await;
                    return;
                }
            }
            log_request(
                &state,
                &context,
                resolved.adapter.id(),
                &chat_request.model,
                Some(&resolved.model),
                200,
                &stream_usage,
                None,
            )
            .await;
            return;
        }

        if try_intercept(&state, &mut chat_request, &turn, &mut current_depth).await {
            continue;
        }

        for chunk in buffered_chunks {
            for event in translator.feed_chunk(&chunk) {
                if tx.send(Ok(event)).await.is_err() {
                    log_request(
                        &state,
                        &context,
                        resolved.adapter.id(),
                        &chat_request.model,
                        Some(&resolved.model),
                        200,
                        &stream_usage,
                        None,
                    )
                    .await;
                    return;
                }
            }
        }
        for event in translator.finish() {
            if tx.send(Ok(event)).await.is_err() {
                log_request(
                    &state,
                    &context,
                    resolved.adapter.id(),
                    &chat_request.model,
                    Some(&resolved.model),
                    200,
                    &stream_usage,
                    None,
                )
                .await;
                return;
            }
        }
        log_request(
            &state,
            &context,
            resolved.adapter.id(),
            &chat_request.model,
            Some(&resolved.model),
            200,
            &stream_usage,
            None,
        )
        .await;
        return;
    }
}

async fn fail_unresolved(
    state: &AppState,
    context: &RequestLogContext,
    model: &str,
    original_model: &str,
    tx: &tokio::sync::mpsc::Sender<Result<Bytes, Infallible>>,
) {
    let error = APIError::new(
        404,
        constants::gateway::model_not_registered(original_model),
    );
    let _ = tx.send(Ok(sse::error_event_bytes(&error))).await;
    let provider_id = unresolved_provider_id(model).to_owned();
    log_request(
        state,
        context,
        &provider_id,
        model,
        None,
        404,
        &UsageBreakdown::default(),
        Some(&LogError::Gateway(&error)),
    )
    .await;
}
