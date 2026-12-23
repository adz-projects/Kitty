-- `[In tension]` now waits between showings of the same pair in a chat, and
-- needs a view or preference on at least one side. Two facts about a person's
-- situation ("is writing a thesis", "is moving house") are both simply true.

CREATE TABLE IF NOT EXISTS tension_shown (
    session_id TEXT NOT NULL,
    contradiction_id TEXT NOT NULL,
    message_hash TEXT NOT NULL,
    exchange INTEGER NOT NULL,
    PRIMARY KEY (session_id, contradiction_id)
);

-- Pairs recorded before the rule carry no reason why both sides cannot hold,
-- and most were two beliefs that merely differ. Only one between two views or
-- preferences stays open; the rest are closed, not deleted.
UPDATE contradictions
SET status = 'resolved',
    reason = COALESCE(reason, '') || '; resolved: not a conflict',
    resolved_at = strftime('%Y-%m-%dT%H:%M:%S+00:00', 'now')
WHERE status = 'open'
  AND 2 > (
      SELECT COUNT(*) FROM beliefs b
      WHERE b.id IN (contradictions.belief_a, contradictions.belief_b)
        AND b.kind IN ('preference', 'stance')
  );
