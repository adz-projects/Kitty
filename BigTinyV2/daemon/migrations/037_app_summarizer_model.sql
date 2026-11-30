-- Per-app choice of the model chat compaction and titles run on:
-- `agent::summarizer_model`. No row means `local` (the local model, else the
-- chat's own provider).

CREATE TABLE IF NOT EXISTS app_summarizer_model (
    app_id     TEXT PRIMARY KEY,
    config     TEXT NOT NULL,
    updated_at TEXT NOT NULL DEFAULT (datetime('now'))
);
