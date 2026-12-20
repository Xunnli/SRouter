//! The generic driver for a user-registered provider. One `CustomProvider`
//! serves one `providers` row: the row carries its UUID, model prefix, base URL, and
//! protocol, so nothing is compiled in.
//!
//! Two protocol families, matching the two Node executors the provider dialog
//! offers: `openai` forwards the OpenAI chat-completions request as-is, and
//! `anthropic` translates through the shared [`crate::features::providers::anthropic`]
//! helpers. Credentials are read from the row at request time, so a key rotated
//! elsewhere is picked up without a re-registration.

use std::sync::Arc;

use serde_json::Value;

use crate::clock::now_ms;
use crate::constants;
use crate::error::APIError;
use crate::features::providers::adapter::{
    ProviderAdapter, ProviderStream, encode_stream, upstream_error, upstream_status_error,
    upstream_stream_status_error,
};
use crate::features::providers::anthropic::{
    anthropic_body, anthropic_response_to_openai, stream_response,
};
use crate::features::providers::custom::CustomProviderRow;
use crate::features::providers::custom::catalog::{
    CATALOG_RETRY_MS, CATALOG_TTL_MS, SharedCatalog, read_catalog, write_catalog,
};
use crate::features::providers::executor::{BoxFuture, ProviderExecutor};
use crate::features::providers::rotation::{AccountRotator, is_rate_limited, round_robin_enabled};
use crate::infrastructure::database::AppDatabase;
use crate::infrastructure::database::providers::{CustomCredentials, load_all_custom_credentials};
use crate::infrastructure::upstream::UpstreamClient;
use crate::protocol::image::ImageGenerationRequest;
use crate::protocol::model::ChatCompletionRequest;

/// The protocol a custom provider speaks. Only the two the provider dialog
/// offers; anything else falls back to `OpenAI`, matching Node's
/// `ProviderDefinitionFromConfig` default.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProviderShape {
    OpenAI,
    Anthropic,
}

impl ProviderShape {
    pub fn parse(protocol: &str) -> Self {
        match protocol.trim().to_lowercase().as_str() {
            "anthropic" => Self::Anthropic,
            _ => Self::OpenAI,
        }
    }
}

/// The client a custom provider dresses its requests as. Only the headers and
/// the body shaping change: the transport follows the caller's route, so a
/// fingerprint never decides whether a turn goes to chat or Responses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClientSpoof {
    None,
    Codex,
    OpenCode,
}

impl ClientSpoof {
    pub fn parse(spoof: Option<&str>) -> Self {
        match spoof.map(str::trim).map(str::to_lowercase).as_deref() {
            Some("codex") => Self::Codex,
            Some("opencode") => Self::OpenCode,
            _ => Self::None,
        }
    }
}

/// A user-registered provider, built from one `providers` row.
#[derive(Clone)]
pub struct CustomProvider {
    row: CustomProviderRow,
    shape: ProviderShape,
    spoof: ClientSpoof,
    database: Option<AppDatabase>,
    client: UpstreamClient,
    catalog: SharedCatalog,
    refresh_lock: Arc<tokio::sync::Mutex<()>>,
    rotator: Arc<AccountRotator>,
}

impl CustomProvider {
    pub fn new(row: CustomProviderRow, database: Option<AppDatabase>) -> Result<Self, APIError> {
        let shape = ProviderShape::parse(&row.protocol);
        let spoof = ClientSpoof::parse(row.spoof.as_deref());

        Ok(Self {
            row,
            shape,
            spoof,
            database,
            client: UpstreamClient::new()?,
            catalog: crate::features::providers::custom::catalog::CustomCatalog::shared_empty(),
            refresh_lock: Arc::new(tokio::sync::Mutex::new(())),
            rotator: AccountRotator::shared(),
        })
    }

    /// The upstream base URL with any trailing slash trimmed, the way Node
    /// normalizes it in the executor constructors.
    fn base_url(&self) -> &str {
        self.row.base_url.trim_end_matches('/')
    }

    /// The user-facing model prefix: the row's prefix, or its id when none was
    /// given, mirroring Node's `providerAlias(providerBaseId(uuid))`.
    fn model_prefix(&self) -> &str {
        self.row.prefix.as_deref().unwrap_or(&self.row.id)
    }

    /// Reads all enabled candidate credentials for this custom provider.
    async fn candidates(&self) -> Result<Vec<CustomCredentials>, APIError> {
        let database = self
            .database
            .as_ref()
            .ok_or_else(|| APIError::new(500, constants::providers::DATABASE_REQUIRED))?;

        let list = load_all_custom_credentials(database, &self.row.id).await?;
        if list.is_empty() {
            Ok(vec![CustomCredentials {
                id: self.row.id.clone(),
                ..Default::default()
            }])
        } else {
            Ok(list)
        }
    }

    /// Rotates across candidates, newest first, respecting cooldowns and
    /// the round-robin toggle.
    async fn pick_account(
        &self,
        candidates: &[CustomCredentials],
    ) -> Result<CustomCredentials, APIError> {
        let database = self
            .database
            .as_ref()
            .ok_or_else(|| APIError::new(500, constants::providers::DATABASE_REQUIRED))?;
        let enabled = round_robin_enabled(database, &self.row.id).await;
        let ids: Vec<String> = candidates.iter().map(|c| c.id.clone()).collect();

        Ok(candidates[self.rotator.choose(enabled, &ids)].clone())
    }

    /// Reads credentials at request time, picking an account via rotation.
    async fn credentials(&self) -> Result<CustomCredentials, APIError> {
        let candidates = self.candidates().await?;
        self.pick_account(&candidates).await
    }

    /// Whether this turn carries over the OpenAI Responses API instead of chat
    /// completions. The caller's route decides: a `POST /v1/responses` turn is
    /// mirrored upstream, and a chat turn stays chat, whatever the fingerprint.
    /// Only the OpenAI shape has a Responses form; the Anthropic shape has its
    /// own protocol.
    fn uses_responses_transport(&self, request: &ChatCompletionRequest) -> bool {
        self.shape == ProviderShape::OpenAI && request.responses_api
    }

    /// The upstream chat endpoint for this protocol family.
    fn chat_url(&self, request: &ChatCompletionRequest) -> String {
        if self.uses_responses_transport(request) {
            return format!("{}/responses", self.base_url());
        }

        match self.shape {
            ProviderShape::OpenAI => format!("{}/chat/completions", self.base_url()),
            ProviderShape::Anthropic => format!("{}/messages", self.base_url()),
        }
    }

    /// Folds a Responses API event stream into one OpenAI chat completion. The
    /// buffered path has no chunks to forward, so the translator runs with
    /// `emit = false` and only its accumulated state is rendered.
    async fn fold_responses_stream<S>(
        upstream: S,
        model: &str,
        request: &ChatCompletionRequest,
    ) -> Result<Value, APIError>
    where
        S: futures_util::Stream<Item = Result<axum::body::Bytes, reqwest::Error>>,
    {
        use futures_util::StreamExt;

        let mut upstream = std::pin::pin!(upstream);
        let mut decoder = crate::features::providers::codex::translate::EventDecoder::default();
        let mut translator = crate::features::providers::codex::translate::Translator::new(model);
        translator.emit = false;

        while let Some(item) = upstream.next().await {
            let bytes = item.map_err(upstream_error)?;
            for frame in decoder.push(&bytes) {
                translator.accept(frame)?;
            }
        }
        for frame in decoder.finish() {
            translator.accept(frame)?;
        }

        translator.finish_buffered(request)
    }

    /// The upstream model-list endpoint.
    fn models_url(&self) -> String {
        format!("{}/models", self.base_url())
    }

    /// Builds the upstream payload for an OpenAI-shaped provider: the caller's
    /// request with the resolved bare model id and this driver's stream flag.
    fn openai_body(
        &self,
        model: &str,
        request: &ChatCompletionRequest,
        stream: bool,
    ) -> Result<Value, APIError> {
        let mut body = serde_json::to_value(request).map_err(|error| {
            APIError::new(500, constants::providers::could_not_build_request(&error))
        })?;
        body["model"] = Value::String(model.to_owned());
        body["stream"] = Value::Bool(stream);

        Ok(body)
    }

    /// The request body for either protocol family, dressed as the spoofed
    /// client when one was chosen.
    fn request_body(
        &self,
        model: &str,
        request: &ChatCompletionRequest,
        stream: bool,
    ) -> Result<Value, APIError> {
        // The OpenCode harness edits the chat body, so it runs on the request
        // before either transport encodes it. That keeps one implementation of
        // the preamble and gate tools instead of a second, drift-prone copy in
        // the Responses shape.
        let shaped = if self.spoof == ClientSpoof::OpenCode && self.shape == ProviderShape::OpenAI {
            Self::harnessed_request(model, request)?
        } else {
            request.clone()
        };

        // The Responses transport has its own body shape, built by the same
        // encoder the Codex driver uses; the chat transcript becomes `input`
        // items and the stream flag belongs to that API, not the caller's.
        if self.uses_responses_transport(request) {
            return crate::features::providers::codex::request::upstream_body(model, &shaped);
        }

        match self.shape {
            ProviderShape::OpenAI => self.openai_body(model, &shaped, stream),
            ProviderShape::Anthropic => Ok(anthropic_body(&shaped, model, stream)),
        }
    }

    /// Applies the OpenCode harness to a chat request and returns it in the
    /// shape the Responses encoder reads. The harness is written against the
    /// JSON chat body, so the request round-trips through it rather than
    /// growing a second Responses-shaped copy of the same rules.
    fn harnessed_request(
        model: &str,
        request: &ChatCompletionRequest,
    ) -> Result<ChatCompletionRequest, APIError> {
        let mut body = serde_json::to_value(request).map_err(|error| {
            APIError::new(500, constants::providers::could_not_build_request(&error))
        })?;
        crate::features::providers::opencode::executor::apply_harness(&mut body, model)?;
        serde_json::from_value(body).map_err(|error| {
            APIError::new(500, constants::providers::could_not_build_request(&error))
        })
    }

    /// Signs one upstream request builder: `Authorization: Bearer` for OpenAI
    /// and the Anthropic header set (plus the CLI fingerprint) for Anthropic,
    /// then the spoofed client's headers, then any operator-supplied custom
    /// headers on top. `accepts_event_stream` asks for SSE, which the Responses
    /// transport answers whether or not the caller streamed.
    fn sign(
        &self,
        builder: reqwest::RequestBuilder,
        credentials: &CustomCredentials,
        accepts_event_stream: bool,
    ) -> reqwest::RequestBuilder {
        let mut builder = builder.header("content-type", "application/json");
        if accepts_event_stream {
            // The Responses transport answers with SSE whether or not the
            // caller asked to stream, so the header is part of the handshake.
            builder = builder.header("accept", "text/event-stream");
        }
        if let Some(token) = credentials.token() {
            match self.shape {
                ProviderShape::OpenAI => {
                    builder = builder.header("authorization", format!("Bearer {token}"));
                }
                ProviderShape::Anthropic => {
                    builder = builder
                        .header("authorization", format!("Bearer {token}"))
                        .header("x-api-key", token)
                        .header(
                            "anthropic-version",
                            crate::features::providers::claude::types::CLAUDE_ANTHROPIC_VERSION,
                        );
                    for (name, value) in
                        crate::features::providers::claude::types::CLAUDE_CLI_HEADERS
                    {
                        builder = builder.header(*name, *value);
                    }
                }
            }
        }

        builder = match self.spoof {
            ClientSpoof::None => builder,
            ClientSpoof::Codex => builder
                .header(
                    "originator",
                    crate::features::providers::codex::types::CODEX_ORIGINATOR,
                )
                .header(
                    "user-agent",
                    crate::features::providers::codex::types::CODEX_USER_AGENT,
                ),
            ClientSpoof::OpenCode => {
                let mut builder = builder;
                for (name, value) in crate::features::providers::opencode::executor::spoof_headers()
                {
                    builder = builder.header(name, value);
                }
                builder
            }
        };

        for (name, value) in &credentials.custom_headers {
            builder = builder.header(name, value);
        }

        builder
    }

    pub async fn chat_completion(
        &self,
        model: &str,
        request: &ChatCompletionRequest,
    ) -> Result<Value, APIError> {
        let candidates = self.candidates().await?;
        let body = self.request_body(model, request, false)?;
        let responses_transport = self.uses_responses_transport(request);
        let mut last_error: Option<APIError> = None;

        for _ in 0..candidates.len() {
            let credentials = self.pick_account(&candidates).await?;
            let response = self
                .sign(
                    self.client
                        .raw()
                        .post(self.chat_url(request))
                        .timeout(self.client.request_timeout()),
                    &credentials,
                    responses_transport,
                )
                .json(&body)
                .send()
                .await
                .map_err(upstream_error);

            let response = match response {
                Ok(resp) => resp,
                Err(err) => {
                    if is_rate_limited(&err) {
                        self.rotator.cool(&credentials.id);
                        last_error = Some(err);
                        continue;
                    }
                    return Err(err);
                }
            };

            let status = response.status();
            if !status.is_success() {
                let detail = response.text().await.unwrap_or_default();
                let err = upstream_status_error(status, &detail);
                if is_rate_limited(&err) {
                    self.rotator.cool(&credentials.id);
                    last_error = Some(err);
                    continue;
                }
                return Err(err);
            }

            // The Responses API answers with an SSE stream even for a buffered
            // turn, so the same frames are folded into one completion.
            if responses_transport {
                return Self::fold_responses_stream(response.bytes_stream(), model, request).await;
            }

            let payload: Value = response.json().await.map_err(|error| {
                APIError::new(500, constants::providers::could_not_decode_response(&error))
            })?;

            return Ok(match self.shape {
                ProviderShape::OpenAI => payload,
                ProviderShape::Anthropic => {
                    anthropic_response_to_openai(&payload, &request.model, now_ms() / 1000)
                }
            });
        }

        Err(last_error.unwrap_or_else(|| {
            APIError::new(
                500,
                constants::providers::request_failed("All custom accounts rate limited"),
            )
        }))
    }

    pub async fn chat_completion_stream(
        &self,
        model: &str,
        request: &ChatCompletionRequest,
    ) -> Result<ProviderStream, APIError> {
        let candidates = self.candidates().await?;
        let body = self.request_body(model, request, true)?;
        let responses_transport = self.uses_responses_transport(request);
        let mut last_error: Option<APIError> = None;

        for _ in 0..candidates.len() {
            let credentials = self.pick_account(&candidates).await?;
            let response = self
                .sign(
                    self.client.raw().post(self.chat_url(request)),
                    &credentials,
                    responses_transport,
                )
                .json(&body)
                .send()
                .await
                .map_err(upstream_error);

            let response = match response {
                Ok(resp) => resp,
                Err(err) => {
                    if is_rate_limited(&err) {
                        self.rotator.cool(&credentials.id);
                        last_error = Some(err);
                        continue;
                    }
                    return Err(err);
                }
            };

            let status = response.status();
            if !status.is_success() {
                let detail = response.text().await.unwrap_or_default();
                let err = upstream_stream_status_error(status, &detail);
                if is_rate_limited(&err) {
                    self.rotator.cool(&credentials.id);
                    last_error = Some(err);
                    continue;
                }
                return Err(err);
            }

            // The Responses API streams its own event vocabulary; the Codex
            // translator folds it back into chat-completion chunks.
            if responses_transport {
                return Ok(
                    crate::features::providers::codex::translate::translate_stream(
                        response.bytes_stream(),
                        model,
                    ),
                );
            }

            return Ok(match self.shape {
                ProviderShape::OpenAI => encode_stream(response.bytes_stream()),
                ProviderShape::Anthropic => {
                    stream_response(response.bytes_stream(), request.model.clone())
                }
            });
        }

        Err(last_error.unwrap_or_else(|| {
            APIError::new(
                500,
                constants::providers::request_failed("All custom accounts rate limited"),
            )
        }))
    }

    /// The live model ids. A fetch is due when the snapshot is empty past the
    /// retry window, or filled past the TTL.
    pub async fn maybe_refresh(&self, force: bool) {
        let now = now_ms();
        let due = {
            let catalog = read_catalog(&self.catalog);
            force
                || (catalog.models.is_empty() && now - catalog.attempted_at_ms >= CATALOG_RETRY_MS)
                || (!catalog.models.is_empty() && now - catalog.fetched_at_ms >= CATALOG_TTL_MS)
        };
        if !due {
            return;
        }

        // One fetch at a time per provider: a burst of catalog reads would
        // otherwise each start their own upstream call.
        let _guard = self.refresh_lock.lock().await;

        let now = now_ms();
        {
            let mut catalog = write_catalog(&self.catalog);
            catalog.attempted_at_ms = now;
        }

        let Ok(credentials) = self.credentials().await else {
            return;
        };
        if let Ok(models) = self.fetch_models(&credentials).await {
            let mut catalog = write_catalog(&self.catalog);
            catalog.models = models;
            catalog.fetched_at_ms = now;
        }
    }

    /// Reads the live model list from `GET {base}/models`.
    async fn fetch_models(&self, credentials: &CustomCredentials) -> Result<Vec<String>, APIError> {
        let response = self
            .sign(
                self.client
                    .raw()
                    .get(self.models_url())
                    .timeout(self.client.request_timeout()),
                credentials,
                false,
            )
            .send()
            .await
            .map_err(|error| APIError::new(500, constants::providers::request_failed(&error)))?;
        if !response.status().is_success() {
            return Err(APIError::new(
                500,
                constants::providers::request_failed("model list rejected"),
            ));
        }
        let payload: Value = response.json().await.map_err(|error| {
            APIError::new(500, constants::providers::could_not_decode_response(&error))
        })?;

        Ok(
            crate::features::providers::custom::catalog::CustomCatalog::parse_model_list(&payload)
                .unwrap_or_default(),
        )
    }

    /// An OpenAI-compatible image request. The Anthropic shape does not serve
    /// image generation, so it falls through to the trait default.
    pub async fn generate_image(
        &self,
        model: &str,
        request: &ImageGenerationRequest,
    ) -> Result<Value, APIError> {
        if self.shape != ProviderShape::OpenAI {
            return Err(
                APIError::new(400, constants::gateway::model_not_supported_image(model))
                    .with_code(constants::ErrorCode::ModelNotSupported)
                    .with_param("model"),
            );
        }

        let credentials = self.credentials().await?;
        let url = format!("{}/images/generations", self.base_url());
        let mut body = serde_json::to_value(request).map_err(|error| {
            APIError::new(500, constants::providers::could_not_build_request(&error))
        })?;
        body["model"] = Value::String(model.to_owned());

        let response = self
            .sign(
                self.client
                    .raw()
                    .post(&url)
                    .timeout(self.client.request_timeout()),
                &credentials,
                false,
            )
            .json(&body)
            .send()
            .await
            .map_err(upstream_error)?;

        let status = response.status();
        if !status.is_success() {
            let detail = response.text().await.unwrap_or_default();
            return Err(upstream_status_error(status, &detail));
        }

        response.json::<Value>().await.map_err(|error| {
            APIError::new(500, constants::providers::could_not_decode_response(&error))
        })
    }
}

impl ProviderExecutor for CustomProvider {
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    fn id(&self) -> &str {
        &self.row.id
    }

    /// A runtime provider holds no `'static` key slice; the registry reads
    /// [`ProviderExecutor::keys_owned`] instead.
    fn keys(&self) -> &'static [&'static str] {
        &[]
    }

    fn keys_owned(&self) -> Vec<String> {
        let mut keys = vec![self.row.id.to_lowercase()];
        if let Some(prefix) = self.row.prefix.as_deref() {
            let prefix = prefix.to_lowercase();
            if prefix != keys[0] {
                keys.push(prefix);
            }
        }

        keys
    }

    fn alias(&self) -> &str {
        self.model_prefix()
    }

    fn supports_rotation(&self) -> bool {
        true
    }

    fn models(&self) -> Vec<String> {
        read_catalog(&self.catalog).models.clone()
    }

    fn maybe_refresh(&self, force: bool) -> BoxFuture<'_, ()> {
        Box::pin(async move { CustomProvider::maybe_refresh(self, force).await })
    }

    fn chat_completion<'a>(
        &'a self,
        model: &'a str,
        request: &'a ChatCompletionRequest,
    ) -> BoxFuture<'a, Result<Value, APIError>> {
        Box::pin(async move { CustomProvider::chat_completion(self, model, request).await })
    }

    fn chat_completion_stream<'a>(
        &'a self,
        model: &'a str,
        request: &'a ChatCompletionRequest,
    ) -> BoxFuture<'a, Result<ProviderStream, APIError>> {
        Box::pin(async move { CustomProvider::chat_completion_stream(self, model, request).await })
    }

    fn generate_image<'a>(
        &'a self,
        model: &'a str,
        request: &'a ImageGenerationRequest,
    ) -> BoxFuture<'a, Result<Value, APIError>> {
        Box::pin(async move { CustomProvider::generate_image(self, model, request).await })
    }
}

/// Wraps a stored row as a registry adapter.
pub fn adapter_from_row(
    row: CustomProviderRow,
    database: Option<AppDatabase>,
) -> Result<ProviderAdapter, APIError> {
    Ok(ProviderAdapter::new(CustomProvider::new(row, database)?))
}

/// Alias kept for symmetry with the built-in drivers' `adapter` constructors.
pub fn adapter(
    row: CustomProviderRow,
    database: Option<AppDatabase>,
) -> Result<ProviderAdapter, APIError> {
    adapter_from_row(row, database)
}

#[cfg(test)]
mod tests {
    use super::{ClientSpoof, CustomProvider, CustomProviderRow, ProviderShape};
    use crate::infrastructure::database::providers::CustomCredentials;
    use crate::protocol::model::ChatCompletionRequest;
    use serde_json::json;

    fn row(protocol: &str, spoof: Option<&str>) -> CustomProviderRow {
        CustomProviderRow {
            id: "custom-uuid".to_owned(),
            name: "Spoofed".to_owned(),
            prefix: Some("sp".to_owned()),
            category: "custom_provider".to_owned(),
            protocol: protocol.to_owned(),
            base_url: "https://example.test/v1".to_owned(),
            enabled: true,
            spoof: spoof.map(str::to_owned),
        }
    }

    fn request() -> ChatCompletionRequest {
        serde_json::from_value(json!({
            "model": "sp-model",
            "messages": [{ "role": "user", "content": "Say ok" }]
        }))
        .expect("request must deserialize")
    }

    /// The same turn as it arrives through `POST /v1/responses`, which the
    /// facade marks on the translated chat request.
    fn responses_request() -> ChatCompletionRequest {
        let mut request = request();
        request.responses_api = true;
        request
    }

    /// The signed headers, read off the built request so nothing is sent.
    fn signed_headers(spoof: Option<&str>) -> reqwest::header::HeaderMap {
        let provider = CustomProvider::new(row("openai", spoof), None).expect("custom provider");
        provider
            .sign(
                provider.client.raw().get("https://example.test/v1/models"),
                &CustomCredentials::default(),
                false,
            )
            .build()
            .expect("request must build")
            .headers()
            .clone()
    }

    fn header<'a>(headers: &'a reqwest::header::HeaderMap, name: &str) -> Option<&'a str> {
        headers.get(name).and_then(|value| value.to_str().ok())
    }

    #[test]
    fn an_absent_spoof_signs_no_client_fingerprint() {
        let headers = signed_headers(None);

        assert!(header(&headers, "originator").is_none());
        assert!(header(&headers, "x-opencode-client").is_none());
        assert!(header(&headers, "user-agent").is_none());
    }

    #[test]
    fn the_codex_spoof_signs_as_the_codex_cli() {
        let headers = signed_headers(Some("codex"));

        assert_eq!(
            header(&headers, "originator"),
            Some(crate::features::providers::codex::types::CODEX_ORIGINATOR)
        );
        assert_eq!(
            header(&headers, "user-agent"),
            Some(crate::features::providers::codex::types::CODEX_USER_AGENT)
        );
        assert!(header(&headers, "x-opencode-client").is_none());
    }

    #[test]
    fn the_opencode_spoof_signs_as_the_opencode_cli() {
        let headers = signed_headers(Some("opencode"));

        assert_eq!(
            header(&headers, "user-agent"),
            Some("opencode/latest/2.5.1/cli")
        );
        assert_eq!(header(&headers, "x-opencode-client"), Some("cli"));
        assert!(header(&headers, "originator").is_none());
        // The CLI sends the same per-request session id under every name.
        let session = header(&headers, "x-opencode-session").expect("a session id");
        assert!(session.starts_with("ses_"));
        assert_eq!(header(&headers, "x-session-affinity"), Some(session));
        assert_eq!(header(&headers, "x-session-id"), Some(session));
        assert_eq!(header(&headers, "X-Session-Id"), Some(session));
    }

    #[test]
    fn a_chat_request_keeps_the_chat_transport_for_every_fingerprint() {
        for spoof in [None, Some("codex"), Some("opencode")] {
            let provider = CustomProvider::new(row("openai", spoof), None).expect("provider");

            assert_eq!(
                provider.chat_url(&request()),
                "https://example.test/v1/chat/completions",
                "spoof {spoof:?}"
            );
        }
    }

    #[test]
    fn a_responses_request_uses_the_responses_transport_for_every_fingerprint() {
        for spoof in [None, Some("codex"), Some("opencode")] {
            let provider = CustomProvider::new(row("openai", spoof), None).expect("provider");

            // The caller chose the Responses API, so the upstream endpoint
            // mirrors it and an upstream that retired `/chat/completions`
            // stays reachable.
            assert_eq!(
                provider.chat_url(&responses_request()),
                "https://example.test/v1/responses",
                "spoof {spoof:?}"
            );
        }
    }

    #[test]
    fn the_anthropic_shape_ignores_the_responses_route() {
        let provider = CustomProvider::new(row("anthropic", None), None).expect("provider");

        assert_eq!(
            provider.chat_url(&responses_request()),
            "https://example.test/v1/messages"
        );
    }

    #[test]
    fn a_responses_request_is_encoded_for_the_responses_api() {
        let provider = CustomProvider::new(row("openai", None), None).expect("provider");
        let body = provider
            .request_body("sp-model", &responses_request(), false)
            .expect("body");

        assert!(body.get("messages").is_none(), "no chat transcript");
        let input = body["input"].as_array().expect("input items");
        assert_eq!(input[0]["type"], "message");
        assert_eq!(input[0]["role"], "user");
        assert_eq!(input[0]["content"][0]["type"], "input_text");
        assert_eq!(input[0]["content"][0]["text"], "Say ok");
        // The Responses transport always streams and stores nothing; the
        // buffered path folds the same stream.
        assert_eq!(body["stream"], json!(true));
        assert_eq!(body["store"], json!(false));
    }

    #[test]
    fn a_chat_request_keeps_the_chat_body() {
        let provider = CustomProvider::new(row("openai", Some("codex")), None).expect("provider");
        let body = provider
            .request_body("sp-model", &request(), false)
            .expect("body");

        assert_eq!(body["messages"][0]["role"], "user");
        assert_eq!(body["messages"][0]["content"], "Say ok");
        assert!(body.get("input").is_none());
    }

    #[test]
    fn the_opencode_spoof_wraps_a_chat_body_in_the_harness() {
        let provider =
            CustomProvider::new(row("openai", Some("opencode")), None).expect("provider");
        let body = provider
            .request_body("sp-model", &request(), false)
            .expect("body");

        let messages = body["messages"].as_array().expect("messages");
        assert_eq!(messages[0]["role"], "system");
        assert!(
            messages[0]["content"]
                .as_str()
                .expect("a system preamble")
                .starts_with("You are an AI agent running in OpenCode")
        );
        let tools = body["tools"].as_array().expect("the gate tool set");
        assert!(
            tools.iter().any(|tool| tool["function"]["name"] == "read")
                && tools.iter().any(|tool| tool["function"]["name"] == "shell"),
            "the gate tools the free tier inspects must be present"
        );
    }

    #[test]
    fn the_opencode_spoof_wraps_a_responses_body_in_the_harness() {
        let provider =
            CustomProvider::new(row("openai", Some("opencode")), None).expect("provider");
        let body = provider
            .request_body("sp-model", &responses_request(), false)
            .expect("body");

        // The harness is applied to the chat body before it is encoded, so the
        // Responses body carries the same preamble and gate tools.
        let input = body["input"].as_array().expect("input items");
        assert_eq!(input[0]["role"], "developer");
        assert!(
            input[0]["content"][0]["text"]
                .as_str()
                .expect("a system preamble")
                .starts_with("You are an AI agent running in OpenCode")
        );
        let tools = body["tools"].as_array().expect("the gate tool set");
        assert!(
            tools.iter().any(|tool| tool["name"] == "read")
                && tools.iter().any(|tool| tool["name"] == "shell"),
            "the gate tools the free tier inspects must be present"
        );
    }

    #[test]
    fn the_codex_spoof_leaves_an_anthropic_body_alone() {
        let provider =
            CustomProvider::new(row("anthropic", Some("codex")), None).expect("provider");

        // The Responses transport belongs to the OpenAI shape, so an Anthropic
        // provider keeps its own endpoint and layout even on that route.
        assert_eq!(
            provider.chat_url(&responses_request()),
            "https://example.test/v1/messages"
        );
        let body = provider
            .request_body("sp-model", &responses_request(), false)
            .expect("body");

        assert!(body.get("input").is_none());
        assert_eq!(body["messages"][0]["role"], "user");
    }

    #[test]
    fn the_opencode_spoof_leaves_an_anthropic_body_alone() {
        let provider =
            CustomProvider::new(row("anthropic", Some("opencode")), None).expect("provider");
        assert_eq!(provider.shape, ProviderShape::Anthropic);
        let body = provider
            .request_body("sp-model", &responses_request(), false)
            .expect("body");

        // The harness is an OpenAI chat-completions shape, so the Anthropic
        // body keeps its own `system`/`messages` layout untouched.
        assert_eq!(body["messages"][0]["role"], "user");
        assert!(body.get("tools").is_none());
        assert!(provider.spoof == ClientSpoof::OpenCode);
    }
}
