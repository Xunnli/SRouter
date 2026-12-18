-- Named model groups: one client-facing id fans a request across several
-- provider models, rotating round-robin and falling back to the next member
-- when the chosen one fails. `models` is a JSON array of model ids in rotation
-- order; the gateway validates every member against the live registry.
CREATE TABLE IF NOT EXISTS model_combos (
    id         TEXT    PRIMARY KEY,
    name       TEXT    NOT NULL UNIQUE COLLATE NOCASE,
    models     TEXT    NOT NULL,
    created_at INTEGER NOT NULL
);
