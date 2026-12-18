//! `/v1/combos`: named model groups the gateway rotates across and falls back
//! through. A combo is managed here and resolved by
//! [`crate::features::gateway::targets`] when a request names it.

pub mod target;

use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::routing::{get, patch};
use axum::{Json, Router};
use serde::Serialize;
use serde_json::Value;

use crate::clock;
use crate::constants;
use crate::error::APIError;
use crate::infrastructure::database::AppDatabase;
use crate::infrastructure::database::model_combos::{
    ComboRow, create_combo, delete_combo, find_combo, find_combo_by_name, list_combos, update_combo,
};
use crate::state::AppState;

/// One combo as the dashboard reads it. `models` is the rotation order.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, specta::Type)]
pub struct Combo {
    pub id: String,
    pub name: String,
    pub models: Vec<String>,
    #[specta(type = specta_typescript::Number)]
    pub created_at: i64,
}

impl From<ComboRow> for Combo {
    fn from(row: ComboRow) -> Self {
        Self {
            id: row.id,
            name: row.name,
            models: row.models,
            created_at: row.created_at,
        }
    }
}

#[derive(Serialize, specta::Type)]
pub struct ComboListResponse {
    object: &'static str,
    data: Vec<Combo>,
}

/// Request body for create and update, as the client builds it. Derives only
/// `specta::Type` (like `AdminLoginInput`): the hand-written parser stays the
/// authority, and the derive exists so the client's body cannot drift from the
/// shape this same struct is parsed into.
#[derive(Debug, Default, specta::Type)]
pub struct ComboInput {
    #[specta(optional)]
    pub name: Option<String>,
    #[specta(optional)]
    pub models: Option<Vec<String>>,
}

/// CRUD routes. The composition root layers the admin-session guard on top:
/// a combo decides which upstreams a model id reaches, so it is operator
/// infrastructure like the provider catalog.
pub fn create_combos_router() -> Router<AppState> {
    Router::new()
        .route("/combos", get(list).post(create))
        .route("/combos/{combo_id}", patch(update).delete(remove))
}

async fn list(State(state): State<AppState>) -> Result<Json<ComboListResponse>, APIError> {
    let database = require_database(&state)?;
    let data = list_combos(database)
        .await?
        .into_iter()
        .map(Combo::from)
        .collect();

    Ok(Json(ComboListResponse {
        object: "list",
        data,
    }))
}

async fn create(
    State(state): State<AppState>,
    body: Bytes,
) -> Result<(StatusCode, Json<Combo>), APIError> {
    let database = require_database(&state)?;
    let input = parse_combo_payload(&body)?;
    let name = input
        .name
        .ok_or_else(|| APIError::new(400, constants::combos::NAME_REQUIRED))?;
    let models = input
        .models
        .ok_or_else(|| APIError::new(400, constants::combos::MODELS_REQUIRED))?;

    validate_combo(&state, &name, &models, None).await?;

    let id = new_combo_id();
    let created_at = clock::now_ms();
    create_combo(database, &id, name.trim(), &models, created_at).await?;

    Ok((
        StatusCode::CREATED,
        Json(Combo {
            id,
            name: name.trim().to_owned(),
            models,
            created_at,
        }),
    ))
}

async fn update(
    State(state): State<AppState>,
    Path(combo_id): Path<String>,
    body: Bytes,
) -> Result<Json<Combo>, APIError> {
    let database = require_database(&state)?;
    let existing = find_combo(database, &combo_id)
        .await?
        .ok_or_else(|| not_found(&combo_id))?;
    let input = parse_combo_payload(&body)?;

    let name = input.name.unwrap_or(existing.name);
    let models = input.models.unwrap_or(existing.models);
    validate_combo(&state, &name, &models, Some(&combo_id)).await?;

    update_combo(database, &combo_id, name.trim(), &models).await?;

    Ok(Json(Combo {
        id: existing.id,
        name: name.trim().to_owned(),
        models,
        created_at: existing.created_at,
    }))
}

async fn remove(
    State(state): State<AppState>,
    Path(combo_id): Path<String>,
) -> Result<Json<Value>, APIError> {
    let database = require_database(&state)?;
    if !delete_combo(database, &combo_id).await? {
        return Err(not_found(&combo_id));
    }

    Ok(Json(serde_json::json!({ "deleted": true })))
}

fn require_database(state: &AppState) -> Result<&AppDatabase, APIError> {
    state
        .database
        .as_ref()
        .ok_or_else(|| APIError::new(500, constants::combos::DATABASE_REQUIRED))
}

fn not_found(id: &str) -> APIError {
    APIError::new(404, constants::combos::not_found(id))
}

fn parse_combo_payload(body: &[u8]) -> Result<ComboInput, APIError> {
    if body.is_empty() {
        return Err(APIError::new(400, constants::combos::INVALID_PAYLOAD));
    }

    let value: Value = serde_json::from_slice(body)
        .map_err(|_| APIError::new(400, constants::combos::INVALID_PAYLOAD))?;
    let object = value
        .as_object()
        .ok_or_else(|| APIError::new(400, constants::combos::INVALID_PAYLOAD))?;
    let invalid = || APIError::new(400, constants::combos::INVALID_PAYLOAD);

    let mut input = ComboInput::default();
    if let Some(name) = object.get("name") {
        input.name = Some(name.as_str().ok_or_else(invalid)?.to_owned());
    }
    if let Some(models) = object.get("models") {
        let entries = models.as_array().ok_or_else(invalid)?;
        let mut parsed = Vec::with_capacity(entries.len());
        for entry in entries {
            parsed.push(entry.as_str().ok_or_else(invalid)?.to_owned());
        }
        input.models = Some(parsed);
    }

    Ok(input)
}

/// Refuses a combo that would shadow a model, duplicate another combo, or name
/// a member the gateway cannot resolve. `exclude_id` is the combo being
/// updated, so renaming to its own name is not a conflict.
async fn validate_combo(
    state: &AppState,
    name: &str,
    models: &[String],
    exclude_id: Option<&str>,
) -> Result<(), APIError> {
    let name = name.trim();
    if name.is_empty() {
        return Err(APIError::new(400, constants::combos::NAME_REQUIRED));
    }
    if name.contains('/') {
        return Err(APIError::new(400, constants::combos::NAME_HAS_SEPARATOR));
    }
    // A combo that shadows a provider prefix or a real model would make the
    // same id mean two things; the catalog owner wins and the combo is refused.
    if state.providers.is_registered(name) || state.providers.base_id_of_prefix(name).is_some() {
        return Err(APIError::new(
            409,
            constants::combos::name_taken_by_model(name),
        ));
    }

    let database = require_database(state)?;
    if let Some(existing) = find_combo_by_name(database, name).await?
        && Some(existing.id.as_str()) != exclude_id
    {
        return Err(APIError::new(409, constants::combos::name_taken(name)));
    }

    if models.is_empty() {
        return Err(APIError::new(400, constants::combos::MODELS_REQUIRED));
    }

    let mut seen = std::collections::HashSet::new();
    for model in models {
        let model = model.trim();
        if model.is_empty() {
            return Err(APIError::new(400, constants::combos::MEMBER_EMPTY));
        }
        if !seen.insert(model.to_owned()) {
            return Err(APIError::new(
                400,
                constants::combos::duplicate_member(model),
            ));
        }
        // Nested combos would need cycle detection and make the rotation order
        // ambiguous, so a member is always a provider model.
        if find_combo_by_name(database, model).await?.is_some() {
            return Err(APIError::new(400, constants::combos::nested_combo(model)));
        }
        if !state.providers.is_registered(model) {
            return Err(APIError::new(400, constants::combos::unknown_member(model)));
        }
    }

    Ok(())
}

/// `combo_<24 hex>`, minted like the Anthropic ids the gateway hands out.
fn new_combo_id() -> String {
    let mut bytes = [0u8; 12];
    let _ = getrandom::fill(&mut bytes);
    format!("combo_{}", hex::encode(bytes))
}
