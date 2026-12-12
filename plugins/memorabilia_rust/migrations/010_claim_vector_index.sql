-- Recall counts and lists the live space's claim vectors on every turn
-- (claim mean freshness, nearest claims). With only `embedding_model`
-- indexed, each count read every row's 3 KB vector page; this index answers
-- the space filter and the join to propositions without touching them.
CREATE INDEX IF NOT EXISTS idx_claim_vectors_model_node ON claim_vectors(embedding_model, node_id);
