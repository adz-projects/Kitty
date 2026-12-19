Stage 1 of 2 (Wave 1 — Wide Sector Sweep): STRUCTURED RETRIEVAL & LOSSLESS FACT PACK (do NOT write final report prose yet).

Research brief:
{{task}}

Execute focused, high-breadth retrieval (budget: **10–12 tool calls**, hard cap: 12; never call `request_more_steps`):
- Fire **5–6 distinct `lean_web_search` queries in parallel** covering *distinct* regions/entities, functional sectors/program or tool categories, primary texts, theoretical debates, and independent research teams.
- Follow with 4–6 full-text reads:
  - Web pages: `lean_web_scrape` (and `lean_web_search_read_chunk` to page through long search results).
  - Long PDFs/docs: `lean_web_find_document` or `lean_web_scrape` → `lean_pdf_read_text(cached_path)` (use `lean_doc_search` / `lean_doc_read_chunk` to jump to exact sections/numbers instead of reading everything sequentially).
- **Retrieval-time cutoff filter:** Check publication dates and URL year paths (`/2024/`, `/2025/`, `/2026/`) immediately; reject any post-cutoff or prohibited source before logging it.

Output ONLY a compact, **lossless Fact & Source Pack**:
1. **Hard Constraints:** Exact required sections, word-for-word table column headers, temporal cutoff, and excluded sources.
2. **Evidence Entries (`[E1]`, `[E2]`, ...):** Every concrete verified detail—exact program/tool names, categories/types, payment/delivery cadences, exact statistics/percentages, sample sizes, dates, named empirical studies, foundational theorists + their exact causal mechanisms, short verbatim primary quotes, and exact URLs. Never compress away numbers, proper nouns, or quotes.
3. **Empty / Thin Cells for Wave 2:** List 4–5 concrete gap-fill queries targeting uncovered sectors, entities, primary studies, or theoretical frameworks.
