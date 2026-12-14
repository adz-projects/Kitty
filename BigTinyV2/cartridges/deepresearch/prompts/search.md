Stage {{wave}} of {{max_waves}}: STRUCTURED RETRIEVAL & LOSSLESS FACT PACK (do NOT write final report prose yet).

Research brief:
{{task}}

Execute focused, high-breadth retrieval (budget: **10–12 tool calls** in Wave 1, **6–8 tool calls** in Wave 2; hard cap: 12; never call `request_more_steps`):
- **If Wave 1 (Wide Sector Sweep):**
  - Fire **5–6 distinct `lean_web_search` queries in parallel** covering *distinct* regions/entities, functional sectors/program or tool categories (e.g., health, food, pensions, microcredit; distinct tool paradigms matching exact target population; primary texts + theoretical debates), and independent research teams.
  - Follow with 4–6 full-text reads (`lean_web_scrape`; for PDFs `lean_web_scrape` → `lean_pdf_read_text(cached_path)`).
- **If Wave 2 (Targeted Gap-Fill):**
  - Execute **only** the Empty-Cell Gap Queries identified at the end of Wave 1 to cover missing countries/entities, under-explored sectors/categories, primary empirical statistics, and foundational theoretical scholarship. Do not re-search already covered items.
- **Retrieval-time cutoff filter:** Check publication dates and URL year paths (`/2024/`, `/2025/`, `/2026/`) immediately; reject any post-cutoff or prohibited source before logging it.

Output ONLY a compact, **lossless Fact & Source Pack**:
1. **Hard Constraints (Wave 1 only):** Exact required sections, word-for-word table column headers, temporal cutoff, and excluded sources.
2. **Evidence Entries (`[E1]`, `[E2]`, ...):** Every concrete verified detail—exact program/tool names, categories/types, payment/delivery cadences, exact statistics/percentages, sample sizes, dates, named empirical studies, foundational theorists + their exact causal mechanisms, short verbatim primary quotes, and exact URLs. Never compress away numbers, proper nouns, or quotes.
3. **Empty / Thin Cells for Next Wave (Wave 1 only):** List 4–5 concrete gap-fill queries targeting uncovered sectors, entities, primary studies, or theoretical frameworks.
