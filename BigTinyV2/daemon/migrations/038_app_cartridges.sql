-- An app's own cartridges (`cartridges::registry`, `docs/CARTRIDGES.md` §7).
--
-- Built-in cartridges are compiled into the engine and never stored, so an
-- engine always offers its own version of them. These rows are the ones an
-- app registers over the API, visible to that app alone. One that shares a
-- command name with a built-in replaces it for that app.
--
-- `source` is the cartridge as registered (its `cartridge.toml` and the text
-- files it names, as JSON), validated before it is stored and parsed again
-- when used. `command` is copied out of it so a second cartridge cannot claim
-- a command the app already has.

CREATE TABLE IF NOT EXISTS app_cartridges (
    app_id     TEXT NOT NULL,
    id         TEXT NOT NULL,
    version    TEXT NOT NULL,
    command    TEXT NOT NULL,
    source     TEXT NOT NULL,
    created_at TEXT NOT NULL DEFAULT (datetime('now')),
    updated_at TEXT NOT NULL DEFAULT (datetime('now')),
    PRIMARY KEY (app_id, id)
);

CREATE UNIQUE INDEX IF NOT EXISTS idx_app_cartridges_command
    ON app_cartridges (app_id, command);
