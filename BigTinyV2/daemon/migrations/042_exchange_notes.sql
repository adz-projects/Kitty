-- Notes on one exchange each, written by the summarizer (or by code when it
-- fails) and folded into a chat's memory at compaction
-- (`agent::exchange_notes`). Keyed by the exchange's first message.
CREATE TABLE IF NOT EXISTS exchange_notes (
    session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
    user_rowid INTEGER NOT NULL,
    end_rowid INTEGER NOT NULL,
    note TEXT NOT NULL,
    source TEXT NOT NULL DEFAULT 'model',
    created_at TIMESTAMP DEFAULT CURRENT_TIMESTAMP,
    PRIMARY KEY (session_id, user_rowid)
);
