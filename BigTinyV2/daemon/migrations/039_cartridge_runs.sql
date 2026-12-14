-- Cartridge runs (`cartridges::runner`, `docs/CARTRIDGES.md` §5).
--
-- One row per run, tied to the chat it was started from. `stages` is the
-- JSON list of the variant's stages with the session each ran in and how it
-- ended, so a card can be rebuilt after the fact and each stage opened.
-- What a stage is doing right now (its step, tool activity, live text) is
-- held in memory and is not stored.
--
-- A run is never resumed: one still `running` when the engine starts lost
-- its turn with the old process and is marked `interrupted`.

CREATE TABLE IF NOT EXISTS cartridge_runs (
    id                TEXT PRIMARY KEY,
    app_id            TEXT NOT NULL,
    session_id        TEXT NOT NULL,
    cartridge_id      TEXT NOT NULL,
    cartridge_version TEXT NOT NULL,
    command           TEXT NOT NULL,
    variant           TEXT NOT NULL,
    -- `cartridges::resolve::Choice` as JSON: the variant and why.
    choice            TEXT NOT NULL,
    request           TEXT NOT NULL,
    status            TEXT NOT NULL,
    stages            TEXT NOT NULL,
    deliverable       TEXT,
    output_path       TEXT,
    error             TEXT,
    created_at        TEXT NOT NULL DEFAULT (datetime('now')),
    updated_at        TEXT NOT NULL DEFAULT (datetime('now'))
);

CREATE INDEX IF NOT EXISTS idx_cartridge_runs_session
    ON cartridge_runs (app_id, session_id);
