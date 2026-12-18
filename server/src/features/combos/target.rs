//! Resolving a requested model id into the ordered attempt list a request
//! runs through. A plain model yields one candidate; a combo yields its
//! members rotated round-robin, and an eligible member failure advances to the
//! next member.

use std::collections::HashMap;
use std::sync::Mutex;

use crate::error::APIError;
use crate::features::providers::ResolvedModel;
use crate::infrastructure::database::model_combos::find_combo_by_name;
use crate::state::AppState;

/// Round-robin cursors, keyed by combo id so a rename keeps its place.
///
/// In-memory on purpose: a rotation position is a balancing hint, not durable
/// state, and the registry's bare-model selection resets on restart the same
/// way.
#[derive(Default)]
pub struct ComboRotation {
    cursors: Mutex<HashMap<String, usize>>,
}

impl ComboRotation {
    /// The member index this request starts at, advancing the cursor.
    pub fn next(&self, combo_id: &str, members: usize) -> usize {
        if members == 0 {
            return 0;
        }

        let mut cursors = self
            .cursors
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let cursor = cursors.entry(combo_id.to_owned()).or_default();
        let start = *cursor % members;
        *cursor = cursor.wrapping_add(1);

        start
    }
}

/// One request's attempt list: the id the client sent plus the resolved
/// members to try, in order. A plain model has exactly one candidate.
pub struct ModelTarget {
    /// The id the client sent; request logs record it as `model`.
    pub requested: String,
    /// The combo name when the request fanned out, so a caller can tell it from
    /// a direct model.
    pub combo: Option<String>,
    candidates: Vec<ResolvedModel>,
    index: usize,
}

impl ModelTarget {
    fn direct(requested: &str, resolved: ResolvedModel) -> Self {
        Self {
            requested: requested.to_owned(),
            combo: None,
            candidates: vec![resolved],
            index: 0,
        }
    }

    /// The member the next attempt uses.
    pub fn current(&self) -> &ResolvedModel {
        &self.candidates[self.index]
    }

    /// Moves to the next member when one is left, reporting whether it did.
    pub fn advance(&mut self) -> bool {
        if self.index + 1 < self.candidates.len() {
            self.index += 1;
            true
        } else {
            false
        }
    }
}

/// Resolves `model` into its attempt list.
///
/// `Ok(None)` means nothing serves the id, so the caller answers `404`. `Err`
/// is a database failure while looking a combo up: that is not the same as "no
/// such model" and must not be reported as one.
pub async fn resolve_target(
    state: &AppState,
    model: &str,
) -> Result<Option<ModelTarget>, APIError> {
    let model = model.trim();
    if model.is_empty() {
        return Ok(None);
    }

    // Combo names are single-segment, so a prefixed id always names a provider.
    if !model.contains('/')
        && let Some(database) = state.database.as_ref()
        && let Some(combo) = find_combo_by_name(database, model).await?
    {
        // A member whose provider disappeared is skipped rather than failing
        // the whole combo; only an empty list means the id cannot be served.
        let mut candidates: Vec<ResolvedModel> = combo
            .models
            .iter()
            .filter_map(|member| state.providers.resolve(member))
            .collect();
        if candidates.is_empty() {
            return Ok(None);
        }

        let start = state.combo_rotation.next(&combo.id, candidates.len());
        candidates.rotate_left(start);

        return Ok(Some(ModelTarget {
            requested: model.to_owned(),
            combo: Some(combo.name),
            candidates,
            index: 0,
        }));
    }

    Ok(state
        .providers
        .resolve(model)
        .map(|resolved| ModelTarget::direct(model, resolved)))
}

/// Whether `name` is a configured combo, for a route that must decide before
/// resolving (the image capability check cannot judge an operator-chosen name).
pub async fn is_combo_name(state: &AppState, name: &str) -> Result<bool, APIError> {
    let Some(database) = state.database.as_ref() else {
        return Ok(false);
    };

    Ok(find_combo_by_name(database, name).await?.is_some())
}

/// The failures a combo falls back on: the member is unreachable, out of
/// quota, or does not serve the model. A `400` is the client's request, and a
/// fallback would fail the same way, so it stops the chain.
///
/// The upstream status counts too: a driver maps an upstream rejection onto a
/// local `500` and carries the real status on the error, so checking only the
/// local one would never fall back on a `429` or a `503`.
pub fn is_fallback_eligible(error: &APIError) -> bool {
    eligible_status(error.status()) || error.upstream_status().is_some_and(eligible_status)
}

/// The same check for a status recovered from an in-stream error event, where
/// there is no [`APIError`] to carry the upstream status.
pub fn is_fallback_eligible_status(status: u16) -> bool {
    eligible_status(status)
}

fn eligible_status(status: u16) -> bool {
    matches!(status, 401 | 403 | 404 | 408 | 429) || (500..=599).contains(&status)
}

#[cfg(test)]
mod tests {
    use super::{ComboRotation, is_fallback_eligible, is_fallback_eligible_status};
    use crate::error::APIError;

    #[test]
    fn rotation_advances_and_wraps_per_combo() {
        let rotation = ComboRotation::default();

        assert_eq!(rotation.next("a", 2), 0);
        assert_eq!(rotation.next("a", 2), 1);
        assert_eq!(rotation.next("a", 2), 0);
        // Another combo keeps its own cursor.
        assert_eq!(rotation.next("b", 3), 0);
        // An empty member list cannot advance.
        assert_eq!(rotation.next("empty", 0), 0);
    }

    #[test]
    fn fallback_covers_unreachable_quota_and_missing_members() {
        for status in [401, 403, 404, 408, 429, 500, 502, 503] {
            assert!(
                is_fallback_eligible_status(status),
                "{status} must fall back"
            );
        }
        for status in [200, 400, 413, 422] {
            assert!(
                !is_fallback_eligible_status(status),
                "{status} must not fall back"
            );
        }
    }

    #[test]
    fn an_upstream_status_on_a_local_error_still_triggers_fallback() {
        // Drivers map an upstream rejection onto a local 500 and carry the
        // real status alongside it.
        let mapped = APIError::new(500, "upstream rejected").with_upstream_status(429);
        assert!(is_fallback_eligible(&mapped));

        // A malformed request would fail on every member, so it stops the chain.
        let client_error = APIError::new(400, "bad body");
        assert!(!is_fallback_eligible(&client_error));
    }
}
