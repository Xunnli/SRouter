//! Model combos: named model groups the gateway rotates across and falls back
//! through. The members live as a JSON array in one column because a combo is
//! always read as a whole and their order is the rotation order.

use crate::constants;
use crate::error::APIError;
use crate::infrastructure::database::AppDatabase;
use crate::infrastructure::database::row;

/// One stored combo. `models` keeps the operator's order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ComboRow {
    pub id: String,
    pub name: String,
    pub models: Vec<String>,
    pub created_at: i64,
}

fn map_row(sql_row: &sqlx::sqlite::SqliteRow) -> Result<ComboRow, APIError> {
    let raw_models = row::text(sql_row, "models")?;
    let models: Vec<String> = serde_json::from_str(&raw_models).map_err(|error| {
        APIError::new(
            500,
            constants::database::could_not_read_combo_members(error),
        )
    })?;

    Ok(ComboRow {
        id: row::text(sql_row, "id")?,
        name: row::text(sql_row, "name")?,
        models,
        created_at: row::integer(sql_row, "created_at")?,
    })
}

fn encode_models(models: &[String]) -> String {
    // A `Vec<String>` always serializes; a failure here would be a bug in
    // serde, not data-dependent, so it must not silently store an empty list.
    serde_json::to_string(models).expect("serializing a string list cannot fail")
}

/// Every combo, oldest first so the dashboard list is stable.
pub async fn list_combos(database: &AppDatabase) -> Result<Vec<ComboRow>, APIError> {
    let Some(pool) = database.sqlite_pool() else {
        return Ok(Vec::new());
    };

    let rows = sqlx::query(
        "SELECT id, name, models, created_at FROM model_combos ORDER BY created_at, name",
    )
    .fetch_all(&pool)
    .await
    .map_err(|error| APIError::new(500, constants::database::could_not_list_combos(&error)))?;

    rows.iter().map(map_row).collect()
}

/// One combo by its opaque id.
pub async fn find_combo(database: &AppDatabase, id: &str) -> Result<Option<ComboRow>, APIError> {
    let Some(pool) = database.sqlite_pool() else {
        return Ok(None);
    };

    let row = sqlx::query("SELECT id, name, models, created_at FROM model_combos WHERE id = ?")
        .bind(id)
        .fetch_optional(&pool)
        .await
        .map_err(|error| APIError::new(500, constants::database::could_not_read_combo(&error)))?;

    row.as_ref().map(map_row).transpose()
}

/// One combo by name. The column is `COLLATE NOCASE`, so the lookup is
/// case-insensitive like the uniqueness constraint.
pub async fn find_combo_by_name(
    database: &AppDatabase,
    name: &str,
) -> Result<Option<ComboRow>, APIError> {
    let Some(pool) = database.sqlite_pool() else {
        return Ok(None);
    };

    let row = sqlx::query("SELECT id, name, models, created_at FROM model_combos WHERE name = ?")
        .bind(name)
        .fetch_optional(&pool)
        .await
        .map_err(|error| APIError::new(500, constants::database::could_not_read_combo(&error)))?;

    row.as_ref().map(map_row).transpose()
}

/// Inserts one combo. A duplicate name is the caller's to detect first; the
/// unique constraint is the last line, reported as a create failure.
pub async fn create_combo(
    database: &AppDatabase,
    id: &str,
    name: &str,
    models: &[String],
    created_at: i64,
) -> Result<(), APIError> {
    let pool = database.sqlite_required(constants::combos::DATABASE_REQUIRED)?;

    sqlx::query("INSERT INTO model_combos (id, name, models, created_at) VALUES (?, ?, ?, ?)")
        .bind(id)
        .bind(name)
        .bind(encode_models(models))
        .bind(created_at)
        .execute(&pool)
        .await
        .map_err(|error| APIError::new(500, constants::database::could_not_create_combo(&error)))?;

    Ok(())
}

/// Replaces a combo's name and members, returning whether the row existed.
pub async fn update_combo(
    database: &AppDatabase,
    id: &str,
    name: &str,
    models: &[String],
) -> Result<bool, APIError> {
    let pool = database.sqlite_required(constants::combos::DATABASE_REQUIRED)?;

    let result = sqlx::query("UPDATE model_combos SET name = ?, models = ? WHERE id = ?")
        .bind(name)
        .bind(encode_models(models))
        .bind(id)
        .execute(&pool)
        .await
        .map_err(|error| APIError::new(500, constants::database::could_not_update_combo(&error)))?;

    Ok(result.rows_affected() > 0)
}

/// Deletes a combo, returning whether the row existed.
pub async fn delete_combo(database: &AppDatabase, id: &str) -> Result<bool, APIError> {
    let pool = database.sqlite_required(constants::combos::DATABASE_REQUIRED)?;

    let result = sqlx::query("DELETE FROM model_combos WHERE id = ?")
        .bind(id)
        .execute(&pool)
        .await
        .map_err(|error| APIError::new(500, constants::database::could_not_delete_combo(&error)))?;

    Ok(result.rows_affected() > 0)
}
