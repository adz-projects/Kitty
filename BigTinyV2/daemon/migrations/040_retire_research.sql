-- API 3 retires the ledger research system: `/deepresearch` is now a
-- cartridge (`crate::cartridges`). `034_research.sql` stays in history.

-- A run that was still going stops here. Say so in its chat, once.
INSERT INTO messages (id, session_id, role, content)
SELECT lower(hex(randomblob(16))), session_id, 'assistant',
       'This deep research run was stopped when the engine was updated. Deep research now runs in a new way: send /deepresearch with your question to start again.'
FROM research_runs
WHERE session_id IS NOT NULL
  AND status IN ('planning', 'researching', 'critiquing', 'writing');

-- Children first; each table's triggers go with it.
DROP TABLE IF EXISTS research_steps;
DROP TABLE IF EXISTS research_tags;
DROP TABLE IF EXISTS research_links;
DROP TABLE IF EXISTS research_entries;
DROP TABLE IF EXISTS research_runs;

-- The ledger's in-process MCP server is gone too.
DELETE FROM mcp_servers WHERE transport = 'in_process' AND command = 'research';
