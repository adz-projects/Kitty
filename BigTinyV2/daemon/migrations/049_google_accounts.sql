-- Google accounts an app's user signed in (`crate::google`). The client secret
-- and the refresh token are sealed like provider keys (`crate::crypto`).
CREATE TABLE google_accounts (
    app_id        TEXT NOT NULL,
    id            TEXT NOT NULL,
    name          TEXT NOT NULL,
    email         TEXT NOT NULL,
    client_id     TEXT NOT NULL,
    client_secret TEXT,
    -- 'desktop' or 'web'.
    client_kind   TEXT NOT NULL,
    refresh_token TEXT NOT NULL,
    -- JSON list of service ids the user switched on.
    services      TEXT NOT NULL,
    can_write     BOOLEAN NOT NULL DEFAULT 0,
    -- Change Drive files the app did not make, too.
    all_files     BOOLEAN NOT NULL DEFAULT 0,
    -- JSON list of the permissions Google granted.
    scopes        TEXT NOT NULL,
    -- Google no longer takes the refresh token.
    needs_sign_in BOOLEAN NOT NULL DEFAULT 0,
    -- JSON: Google's tools that were seen to ask the user themselves (true) or
    -- to run without asking (false), for calls that reach other people.
    asks          TEXT NOT NULL DEFAULT '{}',
    created_at    TEXT NOT NULL DEFAULT (datetime('now')),
    PRIMARY KEY (app_id, id)
);
