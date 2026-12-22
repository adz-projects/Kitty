-- One row per model call. It used to be an array in the session's metadata,
-- so every call rewrote the whole metadata and every read of a session parsed
-- up to 100 of these.
CREATE TABLE llm_usage (
    id INTEGER PRIMARY KEY,
    session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
    provider_id TEXT NOT NULL,
    model TEXT NOT NULL,
    prompt_tokens INTEGER NOT NULL,
    completion_tokens INTEGER NOT NULL,
    -- NULL: the provider did not say, which is not a cache miss (0).
    cache_read_tokens INTEGER,
    cache_creation_tokens INTEGER,
    cost_usd REAL,
    -- 'provider' (its own figure) or 'catalog' (tokens times list price).
    cost_source TEXT,
    -- Our own count of the same prompt, for correcting later ones.
    estimated_prompt_tokens INTEGER,
    created_at DATETIME DEFAULT CURRENT_TIMESTAMP
);
CREATE INDEX idx_llm_usage_session ON llm_usage(session_id, id);
CREATE INDEX idx_llm_usage_model ON llm_usage(provider_id, model, id);

INSERT INTO llm_usage (session_id, provider_id, model, prompt_tokens, completion_tokens,
                       cache_read_tokens, cache_creation_tokens, created_at)
SELECT s.id,
       COALESCE(json_extract(u.value, '$.provider'), ''),
       COALESCE(json_extract(u.value, '$.model'), ''),
       COALESCE(json_extract(u.value, '$.prompt_tokens'), 0),
       COALESCE(json_extract(u.value, '$.completion_tokens'), 0),
       json_extract(u.value, '$.cache_read_tokens'),
       json_extract(u.value, '$.cache_creation_tokens'),
       s.updated_at
FROM sessions s,
     json_each(CASE WHEN json_valid(s.metadata) THEN s.metadata ELSE '{}' END, '$.usage') u
WHERE u.type = 'object'
ORDER BY s.rowid, u.key;

UPDATE sessions SET metadata = json_remove(metadata, '$.usage')
WHERE CASE WHEN json_valid(metadata) THEN json_type(metadata, '$.usage') END IS NOT NULL;
