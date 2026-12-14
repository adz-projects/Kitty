Research brief:
{{task}}

Execute this as a focused, high-breadth **single-turn** scholarly research report:
1. **Silent Coverage Matrix:** Internally map every required entity/region/case, distinct functional sector or program/tool category, empirical evaluation dimension, theoretical pillar, exact section/table-column schema, and any temporal cutoff or excluded source in the brief.
2. **Sector-Forced Breadth-then-Depth Retrieval (target: 12–14 tool calls; hard cap: 16 tool calls; never call `request_more_steps`):**
   - **Step 1 (Wide parallel sweep):** Fire **5–6 distinct `lean_web_search` queries in parallel** spanning *different* functional sectors/categories and independent research teams—explicitly matching the brief's exact population/scope (e.g., K-12 EFL rather than university-only; health/food/pensions/microcredit rather than only flagship cash schemes; primary texts + core theoretical debates rather than only general reviews).
   - **Steps 2–3 (Targeted gap-fill + full-text reads):** Use the remaining 6–8 tool calls to fill uncovered sectors/entities and read the highest-yield full texts (`lean_web_scrape`; for PDFs, `lean_web_scrape` → `lean_pdf_read_text(cached_path)`), extracting exact figures, named tools/schemes, cadences, dates, and verbatim primary quotes.
   - **Retrieval-time cutoff filter:** Inspect publication dates and URL year paths (`/2024/`, `/2025/`, `/2026/`) as results arrive; discard any post-cutoff or prohibited source immediately.
3. **Clean Finished Deliverable:**
   - Start immediately with the report's title or first required section; match every required section layout and exact word-for-word table column header verbatim.
   - Anchor empirical findings in foundational disciplinary theories with **both** named theorists/frameworks **and** their exact causal/functional mechanisms.
   - Write strictly in the brief's language with zero stray non-target characters, zero drafting caveats, and zero process/budget/session narration. Verify every directional comparison matches its cited figures. Cite inline with exact retrieved URLs and close with a References section listing only sources retrieved in this turn.
